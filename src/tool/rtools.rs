//! Builds from the r-hub/r-tools repository.
//!
//! r-tools publishes builds of tools for platforms where upstream has none,
//! e.g. static musl builds for Linux. Each tool has an index,
//! `index/<tool>.json`, that lists its versions, newest first, and the
//! download URL and sha256 of each build. We read the index from
//! raw.githubusercontent.com, so we do not need the GitHub API.

use std::collections::HashMap;
use std::error::Error;
use std::sync::{Mutex, OnceLock};

use serde::Deserialize;

use super::spec::VersionReq;
use crate::dcf::RPackageVersion;

const INDEX_URL: &str = "https://raw.githubusercontent.com/r-hub/r-tools/main/index";

#[derive(Debug, Clone, Deserialize)]
pub struct Index {
    #[allow(dead_code)]
    pub tool: String,
    pub versions: Vec<IndexVersion>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct IndexVersion {
    pub version: String,
    pub assets: Vec<Asset>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Asset {
    /// `linux`, `macos`, `windows` or `any`.
    pub os: String,
    /// E.g. `musl`, `native`, `msvc`, `script`.
    pub variant: String,
    /// `x86_64`, `aarch64` or `any`.
    pub arch: String,
    pub url: String,
    pub sha256: String,
}

pub fn parse_index(json: &str) -> Result<Index, Box<dyn Error>> {
    Ok(serde_json::from_str(json)?)
}

/// The index of `tool`, downloaded once per run.
pub fn index(tool: &str) -> Result<Index, Box<dyn Error>> {
    static CACHE: OnceLock<Mutex<HashMap<String, Index>>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(idx) = cache.lock().unwrap().get(tool) {
        return Ok(idx.clone());
    }
    let url = format!("{}/{}.json", INDEX_URL, tool);
    let body = crate::utils::block_on(async {
        let resp = crate::utils::http_client()
            .get(&url)
            .send()
            .await
            .map_err(|err| format!("Cannot download {}: {}", url, err))?;
        let status = resp.status();
        if !status.is_success() {
            bail!("Cannot download {}: HTTP {}", url, status);
        }
        Ok::<String, Box<dyn Error>>(resp.text().await?)
    })?;
    let idx = parse_index(&body).map_err(|err| format!("Invalid index at {}: {}", url, err))?;
    cache.lock().unwrap().insert(tool.to_string(), idx.clone());
    Ok(idx)
}

/// The build of `version` for `platform` (`linux-x86_64`, ...), of
/// `variant`. On Windows on arm64 an x86_64 build will do, it runs
/// emulated.
pub fn asset_for<'a>(
    version: &'a IndexVersion,
    platform: &str,
    variant: &str,
) -> Option<&'a Asset> {
    let (os, arch) = platform.split_once('-').unwrap_or((platform, ""));
    let fits = |a: &&Asset, arch: &str| {
        (a.os == os || a.os == "any") && (a.arch == arch || a.arch == "any") && a.variant == variant
    };
    let exact = version.assets.iter().find(|a| fits(a, arch));
    if exact.is_some() || platform != "windows-aarch64" {
        return exact;
    }
    version.assets.iter().find(|a| fits(a, "x86_64"))
}

/// The versions of the index that match `req` and have a build for
/// `platform`, newest first, with their builds.
pub fn versions<'a>(
    index: &'a Index,
    req: &VersionReq,
    platform: &str,
    variant: &str,
) -> Vec<(&'a str, &'a Asset)> {
    let mut out: Vec<(RPackageVersion, &str, &Asset)> = index
        .versions
        .iter()
        .filter_map(|v| {
            let pv = RPackageVersion::from_str(&v.version).ok()?;
            if !req.matches(&pv) {
                return None;
            }
            let asset = asset_for(v, platform, variant)?;
            Some((pv, v.version.as_str(), asset))
        })
        .collect();
    out.sort_by(|a, b| b.0.cmp(&a.0));
    out.dedup_by(|a, b| a.0 == b.0);
    out.into_iter().map(|(_, v, a)| (v, a)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const INDEX: &str = r#"{
      "tool": "ghostscript",
      "versions": [
        { "version": "10.08.1", "tag": "ghostscript-10.08.1", "assets": [
          { "os": "linux", "variant": "musl", "arch": "aarch64", "file": "a",
            "url": "https://x/gs-10.08.1-linux-aarch64", "sha256": "1" },
          { "os": "linux", "variant": "musl", "arch": "x86_64", "file": "b",
            "url": "https://x/gs-10.08.1-linux-x86_64", "sha256": "2" },
          { "os": "windows", "variant": "installer", "arch": "x86_64", "file": "c",
            "url": "https://x/gs-10.08.1-windows-x86_64", "sha256": "3" }
        ] },
        { "version": "10.07.0", "tag": "ghostscript-10.07.0", "assets": [
          { "os": "linux", "variant": "musl", "arch": "x86_64", "file": "d",
            "url": "https://x/gs-10.07.0-linux-x86_64", "sha256": "4" },
          { "os": "macos", "variant": "native", "arch": "aarch64", "file": "e",
            "url": "https://x/gs-10.07.0-macos-aarch64", "sha256": "5" }
        ] },
        { "version": "9.56.1", "tag": "ghostscript-9.56.1", "assets": [
          { "os": "any", "variant": "script", "arch": "any", "file": "f",
            "url": "https://x/gs-9.56.1", "sha256": "6" }
        ] }
      ]
    }"#;

    fn urls(idx: &Index, req: &str, platform: &str, variant: &str) -> Vec<String> {
        let req = if req.is_empty() {
            VersionReq::Any
        } else {
            VersionReq::parse(req).unwrap()
        };
        versions(idx, &req, platform, variant)
            .into_iter()
            .map(|(_, a)| a.url.clone())
            .collect()
    }

    #[test]
    fn builds_for_the_platform() {
        let idx = parse_index(INDEX).unwrap();
        assert_eq!(
            urls(&idx, "", "linux-x86_64", "musl"),
            vec![
                "https://x/gs-10.08.1-linux-x86_64",
                "https://x/gs-10.07.0-linux-x86_64"
            ]
        );
        assert_eq!(
            urls(&idx, "", "linux-aarch64", "musl"),
            vec!["https://x/gs-10.08.1-linux-aarch64"]
        );
        assert_eq!(
            urls(&idx, "", "macos-aarch64", "native"),
            vec!["https://x/gs-10.07.0-macos-aarch64"]
        );
        assert!(urls(&idx, "", "macos-x86_64", "native").is_empty());
        assert!(urls(&idx, "", "linux-x86_64", "glibc").is_empty());
    }

    #[test]
    fn any_os_and_arch() {
        let idx = parse_index(INDEX).unwrap();
        for p in ["linux-x86_64", "macos-aarch64", "windows-aarch64"] {
            assert_eq!(urls(&idx, "", p, "script"), vec!["https://x/gs-9.56.1"]);
        }
    }

    #[test]
    fn windows_arm64_uses_x86_64_builds() {
        let idx = parse_index(INDEX).unwrap();
        assert_eq!(
            urls(&idx, "", "windows-aarch64", "installer"),
            vec!["https://x/gs-10.08.1-windows-x86_64"]
        );
        assert!(urls(&idx, "", "linux-aarch64", "installer").is_empty());
    }

    #[test]
    fn version_requirements() {
        let idx = parse_index(INDEX).unwrap();
        assert_eq!(
            urls(&idx, "10.07.0", "linux-x86_64", "musl"),
            vec!["https://x/gs-10.07.0-linux-x86_64"]
        );
        assert_eq!(
            urls(&idx, "< 10.08", "linux-x86_64", "musl"),
            vec!["https://x/gs-10.07.0-linux-x86_64"]
        );
        assert!(urls(&idx, ">= 11", "linux-x86_64", "musl").is_empty());
        let v = versions(&idx, &VersionReq::Any, "linux-x86_64", "musl");
        assert_eq!(v[0].0, "10.08.1");
        assert_eq!(v[0].1.sha256, "2");
    }
}
