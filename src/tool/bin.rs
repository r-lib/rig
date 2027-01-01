//! The `bin:` backend: external tools from the tool registry,
//! `src/data/tools.json`.
//!
//! The registry says, for each tool, where its releases are, which file to
//! download on each platform, and where its commands are in the unpacked
//! archive. A tool comes from its GitHub releases, or from the builds of
//! r-hub/r-tools (see [`super::rtools`]). A tool with GitHub releases may
//! also have r-tools builds as a fallback, for systems where the upstream
//! builds do not run, e.g. Linux with musl or an old glibc.

use std::collections::BTreeMap;
use std::error::Error;
use std::path::{Path, PathBuf};

use log::debug;
use serde::Deserialize;

use super::rtools;
use super::spec::{Backend, ToolSpec, VersionReq, GROUP_PREFIX};
use super::store::{
    cache_entry_dir, cache_receipt_path, cache_tool_dir, read_cache_entry, temp_sibling,
    CacheEntry, Entrypoint, Receipt, ReceiptSource, ReceiptTool,
};
use crate::dcf::RPackageVersion;

const REGISTRY_JSON: &str = include_str!("../data/tools.json");

/// The registry format this rig understands.
const REGISTRY_FORMAT: u32 = 1;

/// How many versions to try, newest first, for a version requirement,
/// before giving up. A version is skipped if it has no build for the
/// platform.
const MAX_CANDIDATES: usize = 10;

#[derive(Debug, Clone, Deserialize)]
pub struct Registry {
    pub format: u32,
    pub tools: BTreeMap<String, Recipe>,
    /// Groups of tools, e.g. `@check`, by name, without the `@`.
    #[serde(default)]
    pub groups: BTreeMap<String, Group>,
}

/// A group of tools, installed, upgraded and uninstalled together.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    #[serde(default)]
    pub description: String,
    /// The tools of the group, without versions, e.g. `bin:qpdf`.
    pub tools: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Recipe {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub homepage: String,
    pub source: Source,
    /// Platform (`macos-aarch64`, ...) to asset name template, for GitHub
    /// releases, or to r-tools build variant (`musl`, `native`, ...).
    pub platforms: BTreeMap<String, String>,
    pub entrypoints: Vec<EntrypointRecipe>,
    /// What the system needs to run the upstream builds, beyond a build
    /// for the platform.
    #[serde(default)]
    pub requires: Requires,
    /// r-tools builds to use where the upstream builds do not run.
    #[serde(default)]
    pub fallback: Option<RToolsBuilds>,
    /// An interpreter that rig installs with the tool, e.g. perl for a perl
    /// script, on the platforms the interpreter has builds for. Elsewhere
    /// the tool uses the interpreter of the system.
    #[serde(default)]
    pub runtime: Option<Runtime>,
}

/// The r-tools builds of a tool.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RToolsBuilds {
    /// The tool's name in r-tools.
    pub tool: String,
    /// Platform to build variant.
    pub platforms: BTreeMap<String, String>,
}

/// An interpreter, from r-tools, that runs the tool's entry points.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Runtime {
    /// The interpreter's name in r-tools.
    pub tool: String,
    /// Platform to build variant.
    pub platforms: BTreeMap<String, String>,
    /// Where to put the interpreter, in the tool's directory.
    pub dir: String,
    /// The interpreter's executable, relative to `dir`. `.exe` is added
    /// on Windows.
    pub command: String,
}

/// Where to get a tool for a platform.
#[derive(Debug, Clone, PartialEq)]
pub enum Chosen<'a> {
    /// The upstream GitHub releases, with the asset name template.
    Github { template: &'a str },
    /// The r-tools builds of `tool`, of `variant`.
    RTools { tool: &'a str, variant: &'a str },
}

/// System requirements of a tool.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Requires {
    /// The oldest glibc that the Linux builds run on. A Linux system with
    /// an older glibc, or with musl, cannot run the tool. Ignored on other
    /// systems.
    #[serde(default)]
    pub glibc: Option<String>,
}

/// The C library of the system, for checking [`Requires::glibc`].
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
enum SystemLibc {
    Glibc(String),
    Musl,
    /// `ldd --version` did not tell.
    Unknown,
}

/// The C library of this system, detected once.
#[cfg(target_os = "linux")]
fn system_libc() -> &'static SystemLibc {
    static LIBC: std::sync::OnceLock<SystemLibc> = std::sync::OnceLock::new();
    LIBC.get_or_init(|| match crate::linux::detect_libc() {
        Ok(libc) => match libc.kind {
            crate::linux::LibcType::Glibc => SystemLibc::Glibc(libc.version),
            crate::linux::LibcType::Musl => SystemLibc::Musl,
        },
        Err(err) => {
            debug!("Cannot detect the C library: {}", err);
            SystemLibc::Unknown
        }
    })
}

#[cfg(not(target_os = "linux"))]
fn system_libc() -> &'static SystemLibc {
    &SystemLibc::Unknown
}

/// Check that `libc` is glibc `min` or newer. An unknown C library passes,
/// so that a quirk of `ldd` does not block an install that would work.
fn check_glibc(min: &str, libc: &SystemLibc) -> Result<(), String> {
    match libc {
        SystemLibc::Glibc(version) => {
            let ok = match (
                RPackageVersion::from_str(version),
                RPackageVersion::from_str(min),
            ) {
                (Ok(v), Ok(m)) => v >= m,
                _ => true,
            };
            if ok {
                Ok(())
            } else {
                Err(format!(
                    "needs glibc {} or newer, this system has glibc {}",
                    min, version
                ))
            }
        }
        SystemLibc::Musl => Err(format!(
            "needs glibc {} or newer, this system uses musl",
            min
        )),
        SystemLibc::Unknown => {
            debug!("Unknown C library, assuming glibc {} or newer", min);
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Source {
    GithubRelease {
        /// `owner/repo`.
        repo: String,
        /// The tag of a version, e.g. `v{version}`.
        tag: String,
    },
    /// The builds of r-hub/r-tools.
    RTools {
        /// The tool's name in r-tools.
        tool: String,
    },
}

#[derive(Debug, Clone, Deserialize)]
pub struct EntrypointRecipe {
    pub name: String,
    /// Where the executable may be, relative to the unpacked archive, after
    /// removing a single top level directory. The first that exists wins.
    /// `.exe` is added on Windows, unless `script` is set.
    pub paths: Vec<String>,
    /// The entry point is a script, run by the tool's `runtime` or the
    /// system's interpreter, not an executable.
    #[serde(default)]
    pub script: bool,
}

impl Registry {
    pub fn load() -> Result<Registry, Box<dyn Error>> {
        Registry::parse(REGISTRY_JSON)
    }

    pub fn parse(json: &str) -> Result<Registry, Box<dyn Error>> {
        let registry: Registry =
            serde_json::from_str(json).map_err(|err| format!("Invalid tool registry: {}", err))?;
        if registry.format != REGISTRY_FORMAT {
            bail!(
                "Tool registry format {} is not supported by this rig, it needs format {}",
                registry.format,
                REGISTRY_FORMAT
            );
        }
        for (name, group) in &registry.groups {
            for tool in &group.tools {
                let spec = ToolSpec::parse(tool).map_err(|err| {
                    format!(
                        "Invalid tool registry, group `{}{}`: {}",
                        GROUP_PREFIX, name, err
                    )
                })?;
                if spec.backend != Backend::Bin
                    || spec.req != VersionReq::Any
                    || !registry.tools.contains_key(&spec.name)
                {
                    bail!(
                        "Invalid tool registry, group `{}{}` has an unknown or \
                         non-`bin:` tool, or a version: `{}`",
                        GROUP_PREFIX,
                        name,
                        tool
                    );
                }
            }
        }
        Ok(registry)
    }

    /// The tools of the group `name` (without the `@`).
    pub fn group(&self, name: &str) -> Result<Vec<ToolSpec>, Box<dyn Error>> {
        let Some(group) = self.groups.get(name) else {
            let known: Vec<String> = self
                .groups
                .iter()
                .map(|(k, g)| format!("  {}{}: {}", GROUP_PREFIX, k, g.description))
                .collect();
            bail!(
                "Unknown tool group `{}{}`. Known groups:\n{}",
                GROUP_PREFIX,
                name,
                known.join("\n")
            )
        };
        // `Registry::parse` checked them already.
        group.tools.iter().map(|t| ToolSpec::parse(t)).collect()
    }

    pub fn get(&self, name: &str) -> Result<&Recipe, Box<dyn Error>> {
        match self.tools.get(name) {
            Some(recipe) => Ok(recipe),
            None => {
                let known: Vec<String> = self
                    .tools
                    .iter()
                    .map(|(k, r)| format!("  {}{}: {}", Backend::Bin.prefix(), k, r.description))
                    .collect();
                bail!(
                    "Unknown tool `{}{}`. Known tools:\n{}",
                    Backend::Bin.prefix(),
                    name,
                    known.join("\n")
                )
            }
        }
    }
}

impl Recipe {
    /// Check that the tool can run on `platform`, on this system: that it
    /// has a build for the platform, and that the system meets its
    /// requirements. `name` is the tool's name, for the error message.
    pub fn check_platform(&self, name: &str, platform: &str) -> Result<(), Box<dyn Error>> {
        self.choose(name, platform).map(|_| ())
    }

    /// Where to get the tool for `platform`, on this system.
    pub fn choose(&self, name: &str, platform: &str) -> Result<Chosen<'_>, Box<dyn Error>> {
        self.choose_with(name, platform, system_libc())
    }

    /// Where to get the tool for `platform`, with the C library `libc`:
    /// the tool's own source if it has a build for the platform that runs
    /// with `libc`, otherwise the fallback r-tools builds, if they have one.
    fn choose_with(
        &self,
        name: &str,
        platform: &str,
        libc: &SystemLibc,
    ) -> Result<Chosen<'_>, Box<dyn Error>> {
        let mut problem = None;
        if let Some(value) = self.platforms.get(platform) {
            let glibc = match self.requires.glibc.as_deref() {
                Some(min) if platform.starts_with("linux-") => check_glibc(min, libc),
                _ => Ok(()),
            };
            match glibc {
                Ok(()) => {
                    return Ok(match &self.source {
                        Source::GithubRelease { .. } => Chosen::Github { template: value },
                        Source::RTools { tool } => Chosen::RTools {
                            tool,
                            variant: value,
                        },
                    })
                }
                Err(msg) => problem = Some(msg),
            }
        }
        if let Some(fb) = &self.fallback {
            if let Some(variant) = fb.platforms.get(platform) {
                debug!("Using the r-tools build of {} for {}", name, platform);
                return Ok(Chosen::RTools {
                    tool: &fb.tool,
                    variant,
                });
            }
        }
        if let Some(msg) = problem {
            bail!("{}{} {}", Backend::Bin.prefix(), name, msg);
        }
        let mut platforms: Vec<&String> = self.platforms.keys().collect();
        if let Some(fb) = &self.fallback {
            platforms.extend(fb.platforms.keys());
        }
        platforms.sort();
        platforms.dedup();
        bail!(
            "No build for {}. This tool is available for: {}.",
            platform,
            platforms
                .iter()
                .map(|p| p.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )
    }

    /// The repository of a tool with GitHub releases, empty otherwise.
    fn repo(&self) -> &str {
        match &self.source {
            Source::GithubRelease { repo, .. } => repo,
            Source::RTools { .. } => "",
        }
    }

    /// The tag template of a tool with GitHub releases, empty otherwise.
    fn tag_template(&self) -> &str {
        match &self.source {
            Source::GithubRelease { tag, .. } => tag,
            Source::RTools { .. } => "",
        }
    }

    pub fn tag_for(&self, version: &str) -> String {
        self.tag_template().replace("{version}", version)
    }

    /// The version of a tag, `None` if the tag does not fit the template.
    pub fn version_of_tag(&self, tag: &str) -> Option<String> {
        let template = self.tag_template();
        if template.is_empty() {
            return None;
        }
        let (pre, post) = template.split_once("{version}")?;
        let version = tag.strip_prefix(pre)?.strip_suffix(post)?;
        if version.is_empty() || RPackageVersion::from_str(version).is_err() {
            return None;
        }
        Some(version.to_string())
    }

    pub fn download_url(&self, tag: &str, asset: &str) -> String {
        format!(
            "https://github.com/{}/releases/download/{}/{}",
            self.repo(),
            tag,
            asset
        )
    }
}

/// A version of a tool, ready to download.
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    pub name: String,
    pub version: String,
    pub url: String,
    /// The expected sha256 of the download, if the source publishes it.
    pub sha256: Option<String>,
}

// ---------------------------------------------------------------------------
// GitHub releases
//
// We do not use the GitHub API, because without a token it allows only 60
// requests an hour, which is easy to run out of, e.g. on CI. Instead:
// - the latest release comes from the `/releases/latest` redirect,
// - the other versions from the repository's tags, see `list_tags()`,
// - whether a version has a build for the platform from a HEAD request to
//   its download URL.
// The downloads are over HTTPS from github.com, so we do not check
// checksums.

/// The tags of a GitHub repository, from its git server, with a git
/// protocol v2 `ls-refs` request. This is a single, small request, without
/// the API's rate limit, and without needing `git`.
fn list_tags(repo: &str) -> Result<Vec<String>, Box<dyn Error>> {
    let url = format!("https://github.com/{}.git/git-upload-pack", repo);
    let body = crate::utils::block_on(async {
        let resp = crate::utils::http_client()
            .post(&url)
            .header("Git-Protocol", "version=2")
            .header("Content-Type", "application/x-git-upload-pack-request")
            .header("Accept", "application/x-git-upload-pack-result")
            .body(ls_refs_request("refs/tags/"))
            .send()
            .await
            .map_err(|err| format!("Cannot list the tags of {}: {}", repo, err))?;
        let status = resp.status();
        if !status.is_success() {
            bail!(
                "Cannot list the tags of {}: HTTP {} from {}",
                repo,
                status,
                url
            );
        }
        Ok::<Vec<u8>, Box<dyn Error>>(resp.bytes().await?.to_vec())
    })?;
    parse_ls_refs(&body)
        .map(|refs| {
            refs.iter()
                .filter_map(|r| r.strip_prefix("refs/tags/"))
                .map(|t| t.to_string())
                .collect()
        })
        .map_err(|err| format!("Cannot list the tags of {}: {}", repo, err).into())
}

/// A git pkt-line: its length in four hex digits, including the length
/// itself, then the data.
fn pkt_line(data: &str) -> String {
    format!("{:04x}{}", data.len() + 4, data)
}

/// The body of an `ls-refs` request for the refs that start with `prefix`.
fn ls_refs_request(prefix: &str) -> String {
    format!(
        "{}0001{}0000",
        pkt_line("command=ls-refs\n"),
        pkt_line(&format!("ref-prefix {}\n", prefix))
    )
}

/// The ref names in an `ls-refs` response: pkt-lines of
/// `<object-id> <ref-name>[ <attributes>]`, ended by a flush packet.
fn parse_ls_refs(body: &[u8]) -> Result<Vec<String>, Box<dyn Error>> {
    let mut refs = Vec::new();
    let mut rest = body;
    loop {
        if rest.len() < 4 {
            bail!("truncated response from the git server");
        }
        let len = std::str::from_utf8(&rest[..4])
            .ok()
            .and_then(|h| usize::from_str_radix(h, 16).ok())
            .ok_or("invalid response from the git server")?;
        if len == 0 {
            break;
        }
        if len < 4 {
            // A delimiter or response-end packet.
            rest = &rest[4..];
            continue;
        }
        if rest.len() < len {
            bail!("truncated response from the git server");
        }
        let line = String::from_utf8_lossy(&rest[4..len]);
        let line = line.trim_end_matches('\n');
        if let Some(msg) = line.strip_prefix("ERR ") {
            bail!("git server error: {}", msg);
        }
        if let Some(name) = line.split(' ').nth(1) {
            refs.push(name.to_string());
        }
        rest = &rest[len..];
    }
    Ok(refs)
}

/// Whether a release download URL exists. GitHub redirects an existing
/// asset to its storage, and answers 404 for a missing one.
fn asset_exists(url: &str) -> Result<bool, Box<dyn Error>> {
    crate::utils::block_on(async {
        let client = crate::utils::http_client_builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        let resp = client
            .head(url)
            .send()
            .await
            .map_err(|err| format!("Cannot reach {}: {}", url, err))?;
        let status = resp.status();
        if status.is_success() || status.is_redirection() {
            Ok(true)
        } else if status == reqwest::StatusCode::NOT_FOUND {
            Ok(false)
        } else {
            bail!("HTTP {} from {}", status, url)
        }
    })
}

impl Recipe {
    fn resolved(&self, name: &str, version: &str, asset_template: &str) -> Resolved {
        Resolved {
            name: name.to_string(),
            version: version.to_string(),
            url: self.download_url(
                &self.tag_for(version),
                &asset_template.replace("{version}", version),
            ),
            sha256: None,
        }
    }

    /// The version of the latest release, `None` if its tag does not fit
    /// the tag template.
    fn latest_version(&self) -> Result<Option<String>, Box<dyn Error>> {
        let repo = self.repo();
        let (owner, repo_name) = repo.split_once('/').unwrap_or((repo, ""));
        let tag = crate::pkgsource::git::resolve_release_tag(owner, repo_name)?;
        let version = self.version_of_tag(&tag);
        if version.is_none() {
            debug!("Latest release tag `{}` of {} has no version", tag, repo);
        }
        Ok(version)
    }
}

/// The versions in `tags` that satisfy `req` and are older than `latest`,
/// newest first. Tags newer than the latest release are pre-releases or
/// not released yet.
fn candidate_versions(
    recipe: &Recipe,
    tags: &[String],
    req: &VersionReq,
    latest: Option<&str>,
) -> Vec<String> {
    let latest = latest.and_then(|l| RPackageVersion::from_str(l).ok());
    let mut versions: Vec<(RPackageVersion, String)> = tags
        .iter()
        .filter_map(|t| recipe.version_of_tag(t))
        .filter_map(|v| RPackageVersion::from_str(&v).ok().map(|pv| (pv, v)))
        .filter(|(pv, _)| latest.as_ref().map(|l| pv < l).unwrap_or(true))
        .filter(|(pv, _)| req.matches(pv))
        .collect();
    versions.sort_by(|a, b| b.0.cmp(&a.0));
    versions.dedup_by(|a, b| a.0 == b.0);
    versions.into_iter().map(|(_, v)| v).collect()
}

/// The released versions of a tool that match `req`, newest first. For
/// GitHub releases, the latest release and the older versions from the
/// tags. This does not check which of these have a build for the platform,
/// because that needs a request for each version. For r-tools builds, the
/// versions with a build for `platform`.
pub fn released_versions(
    recipe: &Recipe,
    name: &str,
    req: &VersionReq,
    platform: &str,
) -> Result<Vec<String>, Box<dyn Error>> {
    if let Chosen::RTools { tool, variant } = recipe.choose(name, platform)? {
        let index = rtools::index(tool)?;
        return Ok(rtools::versions(&index, req, platform, variant)
            .into_iter()
            .map(|(v, _)| v.to_string())
            .collect());
    }
    let latest = recipe.latest_version()?;
    let tags = list_tags(recipe.repo())?;
    Ok(released_from_tags(recipe, &tags, req, latest.as_deref()))
}

fn released_from_tags(
    recipe: &Recipe,
    tags: &[String],
    req: &VersionReq,
    latest: Option<&str>,
) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(latest) = latest {
        if req.matches_str(latest) {
            out.push(latest.to_string());
        }
    }
    out.extend(candidate_versions(recipe, tags, req, latest));
    out
}

/// Find the version of a tool to use for `req`: the newest version that
/// matches `req` and has a build for `platform`.
pub fn resolve(
    recipe: &Recipe,
    name: &str,
    req: &VersionReq,
    platform: &str,
) -> Result<Resolved, Box<dyn Error>> {
    let template = match recipe.choose(name, platform)? {
        Chosen::Github { template } => template,
        Chosen::RTools { tool, variant } => {
            return resolve_rtools(name, tool, variant, req, platform)
        }
    };
    let prefix = Backend::Bin.prefix();

    if let Some(version) = req.exact() {
        let r = recipe.resolved(name, &version, template);
        if asset_exists(&r.url)? {
            return Ok(r);
        }
        bail!(
            "{}{} has no version {} for {} (no {} at https://github.com/{})",
            prefix,
            name,
            version,
            platform,
            r.url.rsplit('/').next().unwrap_or(&r.url),
            recipe.repo()
        );
    }

    // A version in the cache needs no HEAD request.
    let available = |r: &Resolved| -> Result<bool, Box<dyn Error>> {
        if read_cache_entry(Backend::Bin, name, &r.version, platform)?.is_some() {
            return Ok(true);
        }
        asset_exists(&r.url)
    };

    // Usually the latest release will do.
    let latest = recipe.latest_version()?;
    if let Some(latest) = &latest {
        if req.matches_str(latest) {
            let r = recipe.resolved(name, latest, template);
            if available(&r)? {
                return Ok(r);
            }
            debug!("{} {} has no build for {}", name, latest, platform);
        }
    }

    // Otherwise an older version, from the tags.
    let tags = list_tags(recipe.repo())?;
    let candidates = candidate_versions(recipe, &tags, req, latest.as_deref());
    for version in candidates.iter().take(MAX_CANDIDATES) {
        let r = recipe.resolved(name, version, template);
        if available(&r)? {
            return Ok(r);
        }
        debug!("{} {} has no build for {}", name, version, platform);
    }

    bail!(
        "No version of {}{} matches `{}` for {}",
        prefix,
        name,
        req.to_string().trim_start_matches('@'),
        platform
    )
}

/// The newest r-tools build of `tool` that matches `req`, for `platform`.
/// `name` is the tool's name in rig.
fn resolve_rtools(
    name: &str,
    tool: &str,
    variant: &str,
    req: &VersionReq,
    platform: &str,
) -> Result<Resolved, Box<dyn Error>> {
    let index = rtools::index(tool)?;
    match rtools::versions(&index, req, platform, variant).first() {
        Some((version, asset)) => Ok(Resolved {
            name: name.to_string(),
            version: version.to_string(),
            url: asset.url.clone(),
            sha256: Some(asset.sha256.clone()),
        }),
        None => bail!(
            "No version of {}{} matches `{}` for {} \
             (in the builds at https://github.com/r-hub/r-tools)",
            Backend::Bin.prefix(),
            name,
            req.to_string().trim_start_matches('@'),
            platform
        ),
    }
}

// ---------------------------------------------------------------------------
// Download and unpack into the cache

fn exe_name(path: &str) -> String {
    if cfg!(windows) && Path::new(path).extension().is_none() {
        format!("{}.exe", path)
    } else {
        path.to_string()
    }
}

/// The root of an unpacked archive: its single top level directory if it
/// has one and nothing else, `dir` itself otherwise.
fn archive_root(dir: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let entries: Vec<std::fs::DirEntry> = std::fs::read_dir(dir)?.collect::<Result<_, _>>()?;
    if entries.len() == 1 && entries[0].file_type()?.is_dir() {
        Ok(entries[0].path())
    } else {
        Ok(dir.to_path_buf())
    }
}

/// Find the entry points of `recipe` under `root`.
pub fn find_entrypoints(recipe: &Recipe, root: &Path) -> Result<Vec<Entrypoint>, Box<dyn Error>> {
    let mut out = Vec::new();
    for ep in &recipe.entrypoints {
        let name = |p: &String| if ep.script { p.clone() } else { exe_name(p) };
        let found = ep.paths.iter().map(name).find(|p| root.join(p).is_file());
        match found {
            Some(path) => out.push(Entrypoint {
                name: ep.name.clone(),
                kind: "exe".to_string(),
                path,
                install_path: String::new(),
            }),
            None => bail!(
                "Cannot find `{}` in the downloaded archive (looked for {})",
                ep.name,
                ep.paths.iter().map(name).collect::<Vec<_>>().join(", ")
            ),
        }
    }
    Ok(out)
}

/// Fail if `actual` is not the `expected` sha256 of `url`.
fn check_sha256(url: &str, expected: Option<&str>, actual: &str) -> Result<(), Box<dyn Error>> {
    match expected {
        Some(exp) if !exp.eq_ignore_ascii_case(actual) => bail!(
            "The sha256 of {} is {}, but it should be {}",
            url,
            actual,
            exp
        ),
        _ => Ok(()),
    }
}

/// Download `url` to `path`, and check its sha256 against `expected`.
/// Returns the sha256.
fn download_checked(
    url: &str,
    expected: Option<&str>,
    path: &Path,
) -> Result<String, Box<dyn Error>> {
    crate::output::OUTPUT.status(&format!("Downloading {}", url));
    let client = crate::utils::http_client();
    crate::download::download_file(&client, url, path.as_os_str())?;
    let actual = crate::utils::calculate_file_hash(path)?;
    check_sha256(url, expected, &actual)?;
    Ok(actual)
}

/// Where rig puts the wrappers that run entry points with a runtime.
const WRAPPER_DIR: &str = "rig-bin";

/// The wrapper that runs `script` with `interpreter`, both relative to the
/// tool's directory, with `/`. The wrapper is in [`WRAPPER_DIR`], and finds
/// the tool's directory from its own path, so the tool directory can move.
fn wrapper_text(interpreter: &str, script: &str, windows: bool) -> String {
    if windows {
        let interpreter = interpreter.replace('/', "\\");
        let script = script.replace('/', "\\");
        format!(
            "@echo off\r\n\
             rem Written by rig.\r\n\
             \"%~dp0..\\{}\" \"%~dp0..\\{}\" %*\r\n\
             exit /b %ERRORLEVEL%\r\n",
            interpreter, script
        )
    } else {
        format!(
            "#!/bin/sh\n\
             # Written by rig.\n\
             d=\"$(dirname \"$(readlink -f \"$0\")\")/..\"\n\
             exec \"$d/{}\" \"$d/{}\" \"$@\"\n",
            interpreter, script
        )
    }
}

/// The wrapper of the entry point `name`, relative to the tool's
/// directory.
fn wrapper_path(name: &str, windows: bool) -> String {
    if windows {
        format!("{}/{}.bat", WRAPPER_DIR, name)
    } else {
        format!("{}/{}", WRAPPER_DIR, name)
    }
}

/// Install the runtime of `recipe` into `root`, if it has one for
/// `platform`, and point `entrypoints` to wrappers that run them with it.
/// `scratch` is a path prefix for temporary files.
fn add_runtime(
    recipe: &Recipe,
    platform: &str,
    root: &Path,
    entrypoints: &mut [Entrypoint],
    scratch: &Path,
) -> Result<(), Box<dyn Error>> {
    let rt = match &recipe.runtime {
        Some(rt) => rt,
        None => return Ok(()),
    };
    let variant = match rt.platforms.get(platform) {
        Some(v) => v,
        None => return Ok(()),
    };
    let index = rtools::index(&rt.tool)?;
    let (version, asset) = rtools::versions(&index, &VersionReq::Any, platform, variant)
        .first()
        .cloned()
        .ok_or_else(|| {
            format!(
                "No {} build for {} at https://github.com/r-hub/r-tools",
                rt.tool, platform
            )
        })?;
    debug!("Adding {} {} to the tool", rt.tool, version);

    let download = temp_sibling(scratch, &format!("{}-download", rt.tool));
    let unpack = temp_sibling(scratch, &format!("{}-unpack", rt.tool));
    let result = (|| -> Result<(), Box<dyn Error>> {
        download_checked(&asset.url, Some(&asset.sha256), &download)?;
        crate::install::unpack_package(&download, &unpack)
            .map_err(|err| format!("Cannot unpack {}: {}", asset.url, err))?;
        let rt_root = archive_root(&unpack)?;
        let command = exe_name(&rt.command);
        if !rt_root.join(&command).is_file() {
            bail!("Cannot find `{}` in {}", command, asset.url);
        }
        std::fs::rename(&rt_root, root.join(&rt.dir))?;

        let windows = cfg!(windows);
        let interpreter = format!("{}/{}", rt.dir, command);
        std::fs::create_dir_all(root.join(WRAPPER_DIR))?;
        for ep in entrypoints.iter_mut() {
            let wrapper = wrapper_path(&ep.name, windows);
            let path = root.join(&wrapper);
            std::fs::write(&path, wrapper_text(&interpreter, &ep.path, windows))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
            }
            ep.path = wrapper;
        }
        Ok(())
    })();
    let _ = std::fs::remove_file(&download);
    let mut tmp = download.as_os_str().to_os_string();
    tmp.push(".tmp");
    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_dir_all(&unpack);
    result
}

/// Download `resolved`, check it, unpack it into the cache, and write the
/// cache entry's receipt. A failed download leaves nothing in the cache.
pub fn fetch(
    recipe: &Recipe,
    resolved: &Resolved,
    platform: &str,
) -> Result<CacheEntry, Box<dyn Error>> {
    let dest = cache_entry_dir(Backend::Bin, &resolved.name, &resolved.version, platform)?;
    let tool_cache = cache_tool_dir(Backend::Bin, &resolved.name)?;
    std::fs::create_dir_all(&tool_cache)?;

    let download = temp_sibling(&dest, "download");
    let unpack = temp_sibling(&dest, "unpack");
    let result = (|| -> Result<CacheEntry, Box<dyn Error>> {
        // Checked if the source publishes a sha256, e.g. r-tools.
        // Otherwise only recorded in the receipt: the download is over
        // HTTPS.
        let actual = download_checked(&resolved.url, resolved.sha256.as_deref(), &download)?;

        crate::install::unpack_package(&download, &unpack)
            .map_err(|err| format!("Cannot unpack {}: {}", resolved.url, err))?;
        let root = archive_root(&unpack)?;
        let mut entrypoints = find_entrypoints(recipe, &root)?;
        add_runtime(recipe, platform, &root, &mut entrypoints, &dest)?;

        let receipt = Receipt {
            tool: ReceiptTool {
                name: resolved.name.clone(),
                backend: Backend::Bin.key().to_string(),
                version: resolved.version.clone(),
                requirement: String::new(),
                platform: platform.to_string(),
                source: ReceiptSource {
                    url: Some(resolved.url.clone()),
                    sha256: Some(actual),
                    reference: None,
                },
                entrypoints,
                env: vec![],
                installed_at: super::store::now(),
                rig_version: env!("CARGO_PKG_VERSION").to_string(),
                ..Default::default()
            },
        };

        // The directory first, then the receipt, which marks the entry
        // complete.
        if dest.exists() {
            std::fs::remove_dir_all(&dest)?;
        }
        std::fs::rename(&root, &dest)?;
        receipt.write(&cache_receipt_path(&dest))?;
        Ok(CacheEntry {
            dir: dest.clone(),
            receipt,
        })
    })();

    let _ = std::fs::remove_file(&download);
    let mut tmp = download.as_os_str().to_os_string();
    tmp.push(".tmp");
    let _ = std::fs::remove_file(&tmp);
    let _ = std::fs::remove_dir_all(&unpack);
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLATFORMS: [&str; 6] = [
        "macos-aarch64",
        "macos-x86_64",
        "linux-aarch64",
        "linux-x86_64",
        "windows-aarch64",
        "windows-x86_64",
    ];

    #[test]
    fn embedded_registry_parses() {
        let reg = Registry::load().unwrap();
        let new_glibc = SystemLibc::Glibc("2.39".to_string());
        for name in [
            "air",
            "checkbashisms",
            "ghostscript",
            "jarl",
            "pandoc",
            "q2",
            "qpdf",
            "quarto",
            "tidy",
        ] {
            let recipe = reg.get(name).unwrap();
            for p in PLATFORMS {
                match recipe.choose_with(name, p, &new_glibc).unwrap() {
                    Chosen::Github { template } => assert!(!template.is_empty()),
                    Chosen::RTools { tool, variant } => {
                        assert!(!tool.is_empty() && !variant.is_empty())
                    }
                }
            }
            assert!(!recipe.entrypoints.is_empty());
        }
        let err = reg.get("nope").unwrap_err().to_string();
        assert!(err.contains("bin:pandoc"), "{}", err);
    }

    #[test]
    fn groups_are_checked() {
        let reg = Registry::load().unwrap();
        let check: Vec<String> = reg.group("check").unwrap().iter().map(|s| s.id()).collect();
        assert_eq!(
            check,
            vec![
                "bin:checkbashisms",
                "bin:tidy",
                "bin:qpdf",
                "bin:ghostscript"
            ]
        );
        let err = reg.group("nope").unwrap_err().to_string();
        assert!(err.contains("@check"), "{}", err);

        let json = |tools: &str| {
            format!(
                r#"{{
                  "format": 1,
                  "tools": {{
                    "one": {{
                      "source": {{ "type": "github-release", "repo": "o/one", "tag": "v{{version}}" }},
                      "platforms": {{ "linux-x86_64": "one.tar.gz" }},
                      "entrypoints": [ {{ "name": "one", "paths": ["one"] }} ]
                    }}
                  }},
                  "groups": {{ "g": {{ "tools": [{}] }} }}
                }}"#,
                tools
            )
        };
        assert!(Registry::parse(&json(r#""bin:one""#)).is_ok());
        assert!(Registry::parse(&json(r#""bin:two""#)).is_err());
        assert!(Registry::parse(&json(r#""bin:one@1.0""#)).is_err());
        assert!(Registry::parse(&json(r#""one""#)).is_err());
    }

    #[test]
    fn glibc_requirement() {
        let glibc = |v: &str| SystemLibc::Glibc(v.to_string());
        assert!(check_glibc("2.34", &glibc("2.35")).is_ok());
        assert!(check_glibc("2.34", &glibc("2.34")).is_ok());
        assert!(check_glibc("2.34", &glibc("3.0")).is_ok());
        let err = check_glibc("2.34", &glibc("2.31")).unwrap_err();
        assert_eq!(err, "needs glibc 2.34 or newer, this system has glibc 2.31");
        let err = check_glibc("2.34", &SystemLibc::Musl).unwrap_err();
        assert_eq!(err, "needs glibc 2.34 or newer, this system uses musl");
        assert!(check_glibc("2.34", &SystemLibc::Unknown).is_ok());
    }

    fn test_registry() -> Registry {
        Registry::parse(
            r#"{"format": 1, "tools": {
              "t": {
                "source": { "type": "github-release", "repo": "o/t", "tag": "v{version}" },
                "platforms": { "linux-x86_64": "t-linux.zip", "macos-aarch64": "t-mac.zip" },
                "entrypoints": [ { "name": "t", "paths": ["t"] } ],
                "requires": { "glibc": "2.34" }
              },
              "f": {
                "source": { "type": "github-release", "repo": "o/f", "tag": "v{version}" },
                "platforms": { "linux-x86_64": "f-linux.zip", "macos-aarch64": "f-mac.zip" },
                "entrypoints": [ { "name": "f", "paths": ["f"] } ],
                "requires": { "glibc": "2.34" },
                "fallback": { "tool": "f2", "platforms": { "linux-x86_64": "musl", "linux-aarch64": "musl" } }
              },
              "r": {
                "source": { "type": "r-tools", "tool": "r2" },
                "platforms": { "linux-x86_64": "musl", "windows-x86_64": "msvc" },
                "entrypoints": [ { "name": "r", "paths": ["bin/r"] } ]
              }
            }}"#,
        )
        .unwrap()
    }

    #[test]
    fn requirements_apply_on_linux_only() {
        let reg = test_registry();
        let t = reg.get("t").unwrap();
        let old = SystemLibc::Glibc("2.31".to_string());
        let err = t
            .choose_with("t", "linux-x86_64", &old)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "bin:t needs glibc 2.34 or newer, this system has glibc 2.31"
        );
        assert_eq!(
            t.choose_with("t", "macos-aarch64", &old).unwrap(),
            Chosen::Github {
                template: "t-mac.zip"
            }
        );
        let new = SystemLibc::Glibc("2.39".to_string());
        assert!(t.choose_with("t", "linux-x86_64", &new).is_ok());

        // Tools without requirements run everywhere they have a build.
        let pandoc = Registry::load().unwrap();
        let pandoc = pandoc.get("pandoc").unwrap();
        assert!(pandoc
            .choose_with("pandoc", "linux-x86_64", &SystemLibc::Musl)
            .is_ok());
        assert!(pandoc.choose_with("pandoc", "solaris-sparc", &new).is_err());
    }

    #[test]
    fn r_tools_fallback_where_upstream_does_not_run() {
        let reg = test_registry();
        let f = reg.get("f").unwrap();
        let rtools = Chosen::RTools {
            tool: "f2",
            variant: "musl",
        };
        let new = SystemLibc::Glibc("2.39".to_string());
        let old = SystemLibc::Glibc("2.31".to_string());
        assert_eq!(
            f.choose_with("f", "linux-x86_64", &new).unwrap(),
            Chosen::Github {
                template: "f-linux.zip"
            }
        );
        assert_eq!(f.choose_with("f", "linux-x86_64", &old).unwrap(), rtools);
        assert_eq!(
            f.choose_with("f", "linux-x86_64", &SystemLibc::Musl)
                .unwrap(),
            rtools
        );
        // Unknown C library: assume the upstream build runs.
        assert_eq!(
            f.choose_with("f", "linux-x86_64", &SystemLibc::Unknown)
                .unwrap(),
            Chosen::Github {
                template: "f-linux.zip"
            }
        );
        // No upstream build for the platform at all.
        assert_eq!(
            f.choose_with("f", "linux-aarch64", &new).unwrap(),
            Chosen::RTools {
                tool: "f2",
                variant: "musl"
            }
        );
        assert_eq!(
            f.choose_with("f", "macos-aarch64", &SystemLibc::Unknown)
                .unwrap(),
            Chosen::Github {
                template: "f-mac.zip"
            }
        );
        let err = f
            .choose_with("f", "windows-x86_64", &new)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "No build for windows-x86_64. This tool is available for: \
             linux-aarch64, linux-x86_64, macos-aarch64."
        );
    }

    #[test]
    fn r_tools_source() {
        let reg = test_registry();
        let r = reg.get("r").unwrap();
        assert_eq!(
            r.choose_with("r", "linux-x86_64", &SystemLibc::Musl)
                .unwrap(),
            Chosen::RTools {
                tool: "r2",
                variant: "musl"
            }
        );
        assert_eq!(
            r.choose_with("r", "windows-x86_64", &SystemLibc::Unknown)
                .unwrap(),
            Chosen::RTools {
                tool: "r2",
                variant: "msvc"
            }
        );
        assert!(r
            .choose_with("r", "macos-aarch64", &SystemLibc::Unknown)
            .is_err());
        assert_eq!(r.version_of_tag("1.0.0"), None);
    }

    #[test]
    fn embedded_fallbacks() {
        let reg = Registry::load().unwrap();
        for name in ["air", "qpdf", "quarto"] {
            let recipe = reg.get(name).unwrap();
            for p in ["linux-x86_64", "linux-aarch64"] {
                assert_eq!(
                    recipe.choose_with(name, p, &SystemLibc::Musl).unwrap(),
                    Chosen::RTools {
                        tool: name,
                        variant: "musl"
                    }
                );
            }
        }
    }

    #[test]
    fn sha256_check() {
        assert!(check_sha256("u", None, "abc").is_ok());
        assert!(check_sha256("u", Some("abc"), "abc").is_ok());
        assert!(check_sha256("u", Some("ABC"), "abc").is_ok());
        let err = check_sha256("u", Some("abd"), "abc")
            .unwrap_err()
            .to_string();
        assert_eq!(err, "The sha256 of u is abc, but it should be abd");
    }

    #[test]
    fn wrappers() {
        assert_eq!(
            wrapper_text("perl/bin/perl", "bin/checkbashisms", false),
            "#!/bin/sh\n# Written by rig.\n\
             d=\"$(dirname \"$(readlink -f \"$0\")\")/..\"\n\
             exec \"$d/perl/bin/perl\" \"$d/bin/checkbashisms\" \"$@\"\n"
        );
        assert_eq!(
            wrapper_text("perl/bin/perl.exe", "bin/checkbashisms", true),
            "@echo off\r\nrem Written by rig.\r\n\
             \"%~dp0..\\perl\\bin\\perl.exe\" \"%~dp0..\\bin\\checkbashisms\" %*\r\n\
             exit /b %ERRORLEVEL%\r\n"
        );
        assert_eq!(wrapper_path("cb", false), "rig-bin/cb");
        assert_eq!(wrapper_path("cb", true), "rig-bin/cb.bat");
    }

    #[test]
    fn script_entrypoints_get_no_exe() {
        let reg = Registry::load().unwrap();
        let cb = reg.get("checkbashisms").unwrap();
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("bin")).unwrap();
        std::fs::write(tmp.path().join("bin/checkbashisms"), "").unwrap();
        let eps = find_entrypoints(cb, tmp.path()).unwrap();
        assert_eq!(eps[0].path, "bin/checkbashisms");
    }

    #[test]
    fn unknown_requirements_are_refused() {
        let err = Registry::parse(
            r#"{"format": 1, "tools": {"t": {
                "source": { "type": "github-release", "repo": "o/t", "tag": "{version}" },
                "platforms": {}, "entrypoints": [],
                "requires": { "glibcc": "2.34" } }}}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("glibcc"), "{}", err);
    }

    #[test]
    fn future_registry_format_is_refused() {
        let err = Registry::parse(r#"{"format": 2, "tools": {}}"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("format 2"), "{}", err);
    }

    #[test]
    fn tags_and_versions() {
        let reg = Registry::load().unwrap();
        let quarto = reg.get("quarto").unwrap();
        assert_eq!(quarto.tag_for("1.8.25"), "v1.8.25");
        assert_eq!(quarto.version_of_tag("v1.8.25").as_deref(), Some("1.8.25"));
        assert_eq!(quarto.version_of_tag("1.8.25"), None);
        assert_eq!(quarto.version_of_tag("vnightly"), None);
        let pandoc = reg.get("pandoc").unwrap();
        assert_eq!(
            pandoc.version_of_tag("3.1.11.1").as_deref(),
            Some("3.1.11.1")
        );
        assert_eq!(
            pandoc.download_url("3.14", "pandoc-3.14-arm64-macOS.zip"),
            "https://github.com/jgm/pandoc/releases/download/3.14/pandoc-3.14-arm64-macOS.zip"
        );
    }

    #[test]
    fn q2_tags_and_assets() {
        let reg = Registry::load().unwrap();
        let q2 = reg.get("q2").unwrap();
        assert_eq!(q2.version_of_tag("v2.0.56").as_deref(), Some("2.0.56"));
        assert_eq!(q2.version_of_tag("nightly"), None);
        assert_eq!(q2.version_of_tag("ge-demo-1dca4b67a"), None);
        assert_eq!(q2.version_of_tag("git-epochs-demo-2026-11-25"), None);
        let template = match q2
            .choose_with("q2", "macos-aarch64", &SystemLibc::Unknown)
            .unwrap()
        {
            Chosen::Github { template } => template,
            other => panic!("unexpected choice: {:?}", other),
        };
        assert_eq!(
            q2.resolved("q2", "2.0.56", template).url,
            "https://github.com/quarto-dev/q2/releases/download/v2.0.56/q2-2.0.56-darwin_arm64.tar.gz"
        );
    }

    #[test]
    fn candidate_versions_newest_first() {
        let reg = Registry::load().unwrap();
        let quarto = reg.get("quarto").unwrap();
        let tags: Vec<String> = [
            "v1.9.12", "v1.8.25", "v1.8.3", "v1.7.33", "vnightly", "v1.8.25", "1.6.0",
        ]
        .iter()
        .map(|t| t.to_string())
        .collect();
        // Newer than the latest release: a pre-release, skipped.
        let c = candidate_versions(quarto, &tags, &VersionReq::Any, Some("1.8.25"));
        assert_eq!(c, vec!["1.8.3", "1.7.33"]);
        let c = candidate_versions(quarto, &tags, &VersionReq::Any, None);
        assert_eq!(c, vec!["1.9.12", "1.8.25", "1.8.3", "1.7.33"]);
        let req = VersionReq::parse("~1.8").unwrap();
        let c = candidate_versions(quarto, &tags, &req, Some("1.9.12"));
        assert_eq!(c, vec!["1.8.25", "1.8.3"]);
        let req = VersionReq::parse(">= 2").unwrap();
        assert!(candidate_versions(quarto, &tags, &req, None).is_empty());
    }

    #[test]
    fn released_versions_include_latest() {
        let reg = Registry::load().unwrap();
        let quarto = reg.get("quarto").unwrap();
        let tags: Vec<String> = ["v1.9.12", "v1.8.25", "v1.8.3", "vnightly", "v1.7.33"]
            .iter()
            .map(|t| t.to_string())
            .collect();
        let r = released_from_tags(quarto, &tags, &VersionReq::Any, Some("1.8.25"));
        assert_eq!(r, vec!["1.8.25", "1.8.3", "1.7.33"]);
        let req = VersionReq::parse("~1.7").unwrap();
        let r = released_from_tags(quarto, &tags, &req, Some("1.8.25"));
        assert_eq!(r, vec!["1.7.33"]);
        let r = released_from_tags(quarto, &tags, &VersionReq::Any, None);
        assert_eq!(r, vec!["1.9.12", "1.8.25", "1.8.3", "1.7.33"]);
    }

    #[test]
    fn ls_refs_request_and_response() {
        assert_eq!(
            ls_refs_request("refs/tags/"),
            "0014command=ls-refs\n0001001aref-prefix refs/tags/\n0000"
        );
        let body = format!(
            "{}{}0000",
            pkt_line("2c8bb43237f318b371bc50c4b649e808e7b5afef refs/tags/0.10\n"),
            pkt_line("536161df2dfff84511bab83c05c96dfff72a6850 refs/tags/3.8 peeled:abc\n"),
        );
        assert_eq!(
            parse_ls_refs(body.as_bytes()).unwrap(),
            vec!["refs/tags/0.10", "refs/tags/3.8"]
        );
        assert_eq!(parse_ls_refs(b"0000").unwrap(), Vec::<String>::new());
        assert!(parse_ls_refs(b"00").is_err());
        assert!(parse_ls_refs(b"0040abc").is_err());
        let err = parse_ls_refs(pkt_line("ERR no such repo\n").as_bytes())
            .unwrap_err()
            .to_string();
        assert!(err.contains("no such repo"), "{}", err);
    }

    #[test]
    fn archive_root_strips_one_folder() {
        let tmp = tempfile::tempdir().unwrap();
        let one = tmp.path().join("one");
        std::fs::create_dir_all(one.join("pandoc-3.14/bin")).unwrap();
        assert_eq!(archive_root(&one).unwrap(), one.join("pandoc-3.14"));
        let two = tmp.path().join("two");
        std::fs::create_dir_all(two.join("bin")).unwrap();
        std::fs::create_dir_all(two.join("share")).unwrap();
        assert_eq!(archive_root(&two).unwrap(), two);
        let file = tmp.path().join("file");
        std::fs::create_dir_all(&file).unwrap();
        std::fs::write(file.join("air.exe"), "").unwrap();
        assert_eq!(archive_root(&file).unwrap(), file);
    }

    #[test]
    fn find_entrypoints_tries_paths_in_order() {
        let reg = Registry::load().unwrap();
        let pandoc = reg.get("pandoc").unwrap();
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join(exe_name("pandoc")), "").unwrap();
        let eps = find_entrypoints(pandoc, tmp.path()).unwrap();
        assert_eq!(eps[0].path, exe_name("pandoc"));
        std::fs::create_dir_all(tmp.path().join("bin")).unwrap();
        std::fs::write(tmp.path().join(exe_name("bin/pandoc")), "").unwrap();
        let eps = find_entrypoints(pandoc, tmp.path()).unwrap();
        assert_eq!(eps[0].path, exe_name("bin/pandoc"));
        let empty = tempfile::tempdir().unwrap();
        assert!(find_entrypoints(pandoc, empty.path()).is_err());
    }
}
