//! The `bin:` backend: external tools from the tool registry,
//! `src/data/tools.json`.
//!
//! The registry says, for each tool, where its releases are, which file to
//! download on each platform, and where its commands are in the unpacked
//! archive. Only GitHub releases are supported for now.

use std::collections::BTreeMap;
use std::error::Error;
use std::path::{Path, PathBuf};

use log::debug;
use serde::Deserialize;

use super::spec::{Backend, VersionReq};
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
}

#[derive(Debug, Clone, Deserialize)]
pub struct Recipe {
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub homepage: String,
    pub source: Source,
    /// Platform (`macos-aarch64`, ...) to asset name template.
    pub platforms: BTreeMap<String, String>,
    pub entrypoints: Vec<EntrypointRecipe>,
    /// What the system needs to run the tool, beyond a build for the
    /// platform.
    #[serde(default)]
    pub requires: Requires,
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
}

#[derive(Debug, Clone, Deserialize)]
pub struct EntrypointRecipe {
    pub name: String,
    /// Where the executable may be, relative to the unpacked archive, after
    /// removing a single top level directory. The first that exists wins.
    /// `.exe` is added on Windows.
    pub paths: Vec<String>,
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
        Ok(registry)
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
        self.check_platform_with(name, platform, system_libc())
    }

    fn check_platform_with(
        &self,
        name: &str,
        platform: &str,
        libc: &SystemLibc,
    ) -> Result<(), Box<dyn Error>> {
        self.asset_template(platform)?;
        if platform.starts_with("linux-") {
            if let Some(min) = &self.requires.glibc {
                if let Err(msg) = check_glibc(min, libc) {
                    bail!("{}{} {}", Backend::Bin.prefix(), name, msg);
                }
            }
        }
        Ok(())
    }

    pub fn asset_template(&self, platform: &str) -> Result<&str, Box<dyn Error>> {
        match self.platforms.get(platform) {
            Some(t) => Ok(t),
            None => bail!(
                "No build for {}. This tool is available for: {}.",
                platform,
                self.platforms
                    .keys()
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }

    fn repo(&self) -> &str {
        match &self.source {
            Source::GithubRelease { repo, .. } => repo,
        }
    }

    fn tag_template(&self) -> &str {
        match &self.source {
            Source::GithubRelease { tag, .. } => tag,
        }
    }

    pub fn tag_for(&self, version: &str) -> String {
        self.tag_template().replace("{version}", version)
    }

    /// The version of a tag, `None` if the tag does not fit the template.
    pub fn version_of_tag(&self, tag: &str) -> Option<String> {
        let template = self.tag_template();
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

/// The released versions of a tool that match `req`, newest first: the
/// latest release and the older versions from the tags. This does not
/// check which versions have a build for the current platform, because that
/// needs a request for each version.
pub fn released_versions(recipe: &Recipe, req: &VersionReq) -> Result<Vec<String>, Box<dyn Error>> {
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

/// Find the version of a tool to use for `req`, from GitHub: the newest
/// version that matches `req` and has a build for `platform`.
pub fn resolve(
    recipe: &Recipe,
    name: &str,
    req: &VersionReq,
    platform: &str,
) -> Result<Resolved, Box<dyn Error>> {
    let template = recipe.asset_template(platform)?;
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
        let found = ep
            .paths
            .iter()
            .map(|p| exe_name(p))
            .find(|p| root.join(p).is_file());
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
                ep.paths
                    .iter()
                    .map(|p| exe_name(p))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        }
    }
    Ok(out)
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
        crate::output::OUTPUT.status(&format!("Downloading {}", resolved.url));
        let client = crate::utils::http_client();
        crate::download::download_file(&client, &resolved.url, download.as_os_str())?;

        // Recorded in the receipt, not checked: the download is over HTTPS.
        let actual = crate::utils::calculate_file_hash(&download)?;

        crate::install::unpack_package(&download, &unpack)
            .map_err(|err| format!("Cannot unpack {}: {}", resolved.url, err))?;
        let root = archive_root(&unpack)?;
        let entrypoints = find_entrypoints(recipe, &root)?;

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
        for name in ["air", "jarl", "pandoc", "qpdf", "quarto"] {
            let recipe = reg.get(name).unwrap();
            for p in PLATFORMS {
                let t = recipe.asset_template(p).unwrap();
                assert!(!t.is_empty(), "{} {}", name, p);
            }
            assert!(!recipe.entrypoints.is_empty());
        }
        let err = reg.get("nope").unwrap_err().to_string();
        assert!(err.contains("bin:pandoc"), "{}", err);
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

    #[test]
    fn requirements_apply_on_linux_only() {
        let reg = Registry::load().unwrap();
        let qpdf = reg.get("qpdf").unwrap();
        assert_eq!(qpdf.requires.glibc.as_deref(), Some("2.34"));
        let old = SystemLibc::Glibc("2.31".to_string());
        let err = qpdf
            .check_platform_with("qpdf", "linux-x86_64", &old)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "bin:qpdf needs glibc 2.34 or newer, this system has glibc 2.31"
        );
        assert!(qpdf
            .check_platform_with("qpdf", "macos-aarch64", &old)
            .is_ok());
        assert!(qpdf
            .check_platform_with("qpdf", "windows-x86_64", &old)
            .is_ok());
        let new = SystemLibc::Glibc("2.39".to_string());
        assert!(qpdf
            .check_platform_with("qpdf", "linux-aarch64", &new)
            .is_ok());

        // Tools without requirements run everywhere they have a build.
        let pandoc = reg.get("pandoc").unwrap();
        assert!(pandoc
            .check_platform_with("pandoc", "linux-x86_64", &SystemLibc::Musl)
            .is_ok());
        assert!(pandoc
            .check_platform_with("pandoc", "solaris-sparc", &new)
            .is_err());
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
