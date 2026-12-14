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
    cache_entry_dir, cache_receipt_path, cache_tool_dir, temp_sibling, CacheEntry, Entrypoint,
    Receipt, ReceiptSource, ReceiptTool,
};
use crate::dcf::RPackageVersion;

const REGISTRY_JSON: &str = include_str!("../data/tools.json");

/// The registry format this rig understands.
const REGISTRY_FORMAT: u32 = 1;

/// How many pages of 100 releases to look at for a version requirement.
const MAX_RELEASE_PAGES: u32 = 10;

#[derive(Debug, Clone, Deserialize)]
pub struct Registry {
    pub format: u32,
    pub tools: BTreeMap<String, Recipe>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Recipe {
    #[serde(default)]
    pub description: String,
    /// Not used yet, for a later `rig tool list --available`.
    #[serde(default)]
    #[allow(dead_code)]
    pub homepage: String,
    pub source: Source,
    /// Platform (`macos-aarch64`, ...) to asset name template.
    pub platforms: BTreeMap<String, String>,
    pub entrypoints: Vec<EntrypointRecipe>,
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
    pub sha256: Option<String>,
}

// ---------------------------------------------------------------------------
// GitHub releases

#[derive(Debug, Clone, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

#[derive(Debug, Clone, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

/// A GitHub token from `GITHUB_TOKEN` or `GITHUB_PAT`, for the API's higher
/// rate limit. Only ever sent to `api.github.com`.
fn github_token() -> Option<String> {
    for var in ["GITHUB_TOKEN", "GITHUB_PAT"] {
        if let Ok(val) = std::env::var(var) {
            let val = val.trim();
            if !val.is_empty() {
                return Some(val.to_string());
            }
        }
    }
    None
}

/// GET a GitHub API URL, keeping the response in `cache_file` (and its
/// ETag in `cache_file.etag`), so an unchanged answer costs no rate limit,
/// and an earlier answer is used when GitHub cannot be reached.
fn github_api_get(url: &str, cache_file: &Path) -> Result<Option<String>, Box<dyn Error>> {
    let etag_file = {
        let mut p = cache_file.as_os_str().to_os_string();
        p.push(".etag");
        PathBuf::from(p)
    };
    let cached = std::fs::read_to_string(cache_file).ok();
    let etag = if cached.is_some() {
        crate::download::read_etag_file(&etag_file)
    } else {
        None
    };
    let result: Result<(u16, Option<String>, String), Box<dyn Error>> =
        crate::utils::block_on(async {
            let client = crate::utils::http_client();
            let mut req = client
                .get(url)
                .header("Accept", "application/vnd.github+json")
                .header("X-GitHub-Api-Version", "2022-11-28");
            if let Some(token) = github_token() {
                req = req.bearer_auth(token);
            }
            if let Some(etag) = &etag {
                req = req.header("If-None-Match", etag);
            }
            let resp = req.send().await?;
            let status = resp.status().as_u16();
            let new_etag = resp
                .headers()
                .get("etag")
                .and_then(|v| v.to_str().ok())
                .map(|s| s.to_string());
            let body = resp.text().await?;
            Ok((status, new_etag, body))
        });

    match result {
        Ok((304, _, _)) if cached.is_some() => {
            debug!("{} not modified, using {}", url, cache_file.display());
            Ok(cached)
        }
        Ok((200, new_etag, body)) => {
            if let Some(parent) = cache_file.parent() {
                std::fs::create_dir_all(parent)?;
            }
            crate::utils::write_atomically(cache_file, body.as_bytes())?;
            crate::download::write_etag_file(&etag_file, new_etag.as_deref());
            Ok(Some(body))
        }
        Ok((404, _, _)) => Ok(None),
        Ok((status, _, body)) => {
            let hint = if status == 403 || status == 429 {
                " (rate limited? Set GITHUB_TOKEN for a higher limit)"
            } else {
                ""
            };
            let msg = format!(
                "GitHub API error at {}: HTTP {}{}: {}",
                url,
                status,
                hint,
                body.chars().take(200).collect::<String>()
            );
            match cached {
                Some(cached) => {
                    debug!("{}, using the cached answer", msg);
                    Ok(Some(cached))
                }
                None => bail!("{}", msg),
            }
        }
        Err(err) => match cached {
            Some(cached) => {
                debug!("Cannot reach {}: {}, using the cached answer", url, err);
                Ok(Some(cached))
            }
            None => bail!("Cannot reach {}: {}", url, err),
        },
    }
}

fn github_cache_file(repo: &str, what: &str) -> Result<PathBuf, Box<dyn Error>> {
    let safe = |s: &str| {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>()
    };
    Ok(crate::cache::get_cache_dir()?
        .join("tools")
        .join("github")
        .join(safe(repo))
        .join(format!("{}.json", safe(what))))
}

fn sha256_of_digest(digest: &Option<String>) -> Option<String> {
    digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .map(|d| d.to_lowercase())
}

/// Pick the newest release that satisfies `req` and has an asset for
/// `asset_template`. Drafts and pre-releases are skipped.
fn pick_release(
    recipe: &Recipe,
    name: &str,
    releases: &[GhRelease],
    req: &VersionReq,
    asset_template: &str,
) -> Option<Resolved> {
    let mut best: Option<(RPackageVersion, Resolved)> = None;
    for rel in releases {
        if rel.draft || rel.prerelease {
            continue;
        }
        let Some(version) = recipe.version_of_tag(&rel.tag_name) else {
            continue;
        };
        let Ok(pv) = RPackageVersion::from_str(&version) else {
            continue;
        };
        if !req.matches(&pv) {
            continue;
        }
        let asset_name = asset_template.replace("{version}", &version);
        let Some(asset) = rel.assets.iter().find(|a| a.name == asset_name) else {
            continue;
        };
        if best.as_ref().map(|(b, _)| &pv > b).unwrap_or(true) {
            best = Some((
                pv,
                Resolved {
                    name: name.to_string(),
                    version,
                    url: asset.browser_download_url.clone(),
                    sha256: sha256_of_digest(&asset.digest),
                },
            ));
        }
    }
    best.map(|(_, r)| r)
}

/// Find the version of a tool to use for `req`, from GitHub.
pub fn resolve(
    recipe: &Recipe,
    name: &str,
    req: &VersionReq,
    platform: &str,
) -> Result<Resolved, Box<dyn Error>> {
    let template = recipe.asset_template(platform)?;
    let repo = recipe.repo();

    // An exact version: look up its release, or build the URL.
    if let Some(version) = req.exact() {
        let tag = recipe.tag_for(&version);
        let asset_name = template.replace("{version}", &version);
        let url = format!(
            "https://api.github.com/repos/{}/releases/tags/{}",
            repo, tag
        );
        match github_api_get(&url, &github_cache_file(repo, &format!("tag-{}", tag))?) {
            Ok(Some(body)) => {
                let rel: GhRelease = serde_json::from_str(&body)?;
                match rel.assets.iter().find(|a| a.name == asset_name) {
                    Some(asset) => {
                        return Ok(Resolved {
                            name: name.to_string(),
                            version,
                            url: asset.browser_download_url.clone(),
                            sha256: sha256_of_digest(&asset.digest),
                        })
                    }
                    None => bail!(
                        "{}{} {} has no build for {} ({} is missing)",
                        Backend::Bin.prefix(),
                        name,
                        version,
                        platform,
                        asset_name
                    ),
                }
            }
            Ok(None) => bail!(
                "{}{} has no version {} (no release `{}` at https://github.com/{})",
                Backend::Bin.prefix(),
                name,
                version,
                tag,
                repo
            ),
            Err(err) => {
                debug!("{}, building the download URL from the template", err);
                return Ok(Resolved {
                    name: name.to_string(),
                    version,
                    url: recipe.download_url(&tag, &asset_name),
                    sha256: None,
                });
            }
        }
    }

    // Otherwise go through the releases, newest first, until one matches.
    let mut api_error = None;
    for page in 1..=MAX_RELEASE_PAGES {
        let url = format!(
            "https://api.github.com/repos/{}/releases?per_page=100&page={}",
            repo, page
        );
        let body = match github_api_get(
            &url,
            &github_cache_file(repo, &format!("releases-{}", page))?,
        ) {
            Ok(Some(body)) => body,
            Ok(None) => break,
            Err(err) => {
                api_error = Some(err);
                break;
            }
        };
        let releases: Vec<GhRelease> = serde_json::from_str(&body)?;
        if let Some(r) = pick_release(recipe, name, &releases, req, template) {
            return Ok(r);
        }
        if releases.len() < 100 {
            break;
        }
    }

    // Without the API we can still find the latest release.
    if let Some(err) = api_error {
        debug!("{}", err);
        let (owner, repo_name) = repo.split_once('/').unwrap_or((repo, ""));
        let tag = crate::pkgsource::git::resolve_release_tag(owner, repo_name)
            .map_err(|e| format!("{}; {}", err, e))?;
        let version = recipe
            .version_of_tag(&tag)
            .ok_or_else(|| format!("Cannot find the version of release tag `{}`", tag))?;
        if !req.matches_str(&version) {
            bail!(
                "{} (the latest release, {}, does not match {})",
                err,
                version,
                req
            );
        }
        let asset_name = template.replace("{version}", &version);
        return Ok(Resolved {
            name: name.to_string(),
            version,
            url: recipe.download_url(&tag, &asset_name),
            sha256: None,
        });
    }

    bail!(
        "No version of {}{} matches `{}` for {}",
        Backend::Bin.prefix(),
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

        let actual = crate::utils::calculate_file_hash(&download)?;
        match &resolved.sha256 {
            Some(expected) if &actual != expected => bail!(
                "Checksum mismatch for {}: expected sha256 {}, got {}",
                resolved.url,
                expected,
                actual
            ),
            Some(_) => debug!("sha256 of {} is OK", resolved.url),
            None => debug!("No sha256 for {}, not checking it", resolved.url),
        }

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
                    url: resolved.url.clone(),
                    sha256: Some(actual),
                },
                entrypoints,
                env: vec![],
                installed_at: super::store::now(),
                rig_version: env!("CARGO_PKG_VERSION").to_string(),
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
        for name in ["air", "jarl", "pandoc", "quarto"] {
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

    fn release(tag: &str, assets: &[&str], pre: bool) -> GhRelease {
        GhRelease {
            tag_name: tag.to_string(),
            draft: false,
            prerelease: pre,
            assets: assets
                .iter()
                .map(|a| GhAsset {
                    name: a.to_string(),
                    browser_download_url: format!("https://dl/{}/{}", tag, a),
                    digest: Some("sha256:ABC".to_string()),
                })
                .collect(),
        }
    }

    #[test]
    fn pick_release_newest_match() {
        let reg = Registry::load().unwrap();
        let pandoc = reg.get("pandoc").unwrap();
        let t = pandoc.asset_template("macos-aarch64").unwrap();
        let rels = vec![
            release("3.2", &["pandoc-3.2-arm64-macOS.zip"], true),
            release("3.1.12", &["pandoc-3.1.12-arm64-macOS.zip"], false),
            release("3.1.11.1", &["pandoc-3.1.11.1-arm64-macOS.zip"], false),
            release("3.1.13", &["pandoc-3.1.13-x86_64-macOS.zip"], false),
            release("3.0", &["pandoc-3.0-arm64-macOS.zip"], false),
        ];
        let any = pick_release(pandoc, "pandoc", &rels, &VersionReq::Any, t).unwrap();
        // 3.2 is a pre-release, 3.1.13 has no arm64 build.
        assert_eq!(any.version, "3.1.12");
        assert_eq!(any.sha256.as_deref(), Some("abc"));
        let req = VersionReq::parse("< 3.1.12").unwrap();
        let r = pick_release(pandoc, "pandoc", &rels, &req, t).unwrap();
        assert_eq!(r.version, "3.1.11.1");
        let req = VersionReq::parse("~3.0").unwrap();
        let r = pick_release(pandoc, "pandoc", &rels, &req, t).unwrap();
        assert_eq!(r.version, "3.0");
        let req = VersionReq::parse(">= 4").unwrap();
        assert!(pick_release(pandoc, "pandoc", &rels, &req, t).is_none());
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
