//! Adapter from the per-package binary index to the dependency solver.
//!
//! The index lists every artifact of every version, for every target P3M has
//! ever built for. A solve is for exactly one target, so this narrows an index
//! down to that target and translates what is left into the solver's own types:
//! one [`BinaryArtifact`] per usable build, plus the source tarball URLs, which
//! are worth keeping because they are snapshot-pinned and the CRAN URLs we would
//! otherwise construct are guesses.

use std::collections::HashSet;
use std::error::Error;
use std::sync::Arc;

use log::*;

use crate::dcf::RPackageVersion;
use crate::platform::platform_to_pkg_type;
use crate::repos::binaries::{
    load_binary_index_in, prefetch_binary_indices_in, resolve_index_url, BinaryIndex, PpmStatus,
};
use crate::repos::cranlike_metadata::{
    cranlike_index_rows, cranlike_key, ensure_cranlike_index, ensure_cranlike_index_ttl,
    feed_package_names, minor_r_version, open_metadata_db, package_type_to_path,
    ppm_git_history_rows, ppm_git_history_urls, ppm_git_linux_binary_cached,
    ppm_git_linux_binary_store,
};
use crate::repos::curated::CuratedSet;
use crate::repos::feed::{CranlikeProtocol, CranlikeRepo, MetadataFeed, PpmRepoRef, RepoId};
use crate::repos::ppm_git::{
    linux_binary_tag, linux_binary_url, probe_linux_binaries, snapshot_url, transaction_of,
};
use crate::rversion::OsVersion;
use crate::solver::{BinaryArtifact, BinaryIndexLoader, PackageArtifacts};

/// The build target a solve resolves binaries for, in the index's vocabulary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryTarget {
    /// P3M platform name: `macos`, `windows`, or a Linux codename such as
    /// `jammy`. Used for P3M's own repository URLs, not for the binary index.
    pub platform: String,
    /// `x86_64` or `arm64`, P3M's spelling.
    pub arch: String,
    /// Minor R version, e.g. `4.5`.
    pub r_version: String,
    /// The canonical rig platform string of the target, e.g.
    /// `aarch64-apple-darwin`, see [`crate::platform::parse_platform_string`].
    /// This is the `platform` of the binary index rows of the target.
    pub triple: String,
}

impl BinaryTarget {
    /// The target for a rig platform and R version, or `None` when P3M builds
    /// nothing usable for it (an unknown distro, or one that is x86_64-only on an
    /// arm64 machine).
    ///
    /// Needs P3M's status document, so it can fail without a network and a cold
    /// cache. That is the caller's decision to make: solving from source is
    /// always still possible.
    pub fn detect(
        platform: &OsVersion,
        r_version: &str,
    ) -> Result<Option<BinaryTarget>, Box<dyn Error>> {
        let status = PpmStatus::load(None)?;
        let r_version = minor_r_version(r_version)?;
        Ok(status.ppm_target(platform).map(|t| BinaryTarget {
            platform: t.platform,
            arch: t.arch,
            r_version,
            triple: t.triple,
        }))
    }

    /// How the target is spelled in a lockfile and in messages: its
    /// canonical platform string, e.g. `aarch64-apple-darwin`.
    pub fn name(&self) -> String {
        self.triple.clone()
    }

    /// The OS family of the target, to filter packages by their `OS_type`.
    pub fn os_type(&self) -> crate::dcf::OsType {
        crate::dcf::OsType::from_rig_os(&self.platform)
    }
}

/// A [`BinaryIndexLoader`] backed by the P3M per-package indices of one or
/// more feeds: CRAN's, and possibly a Bioconductor release's. If several feeds
/// have the same version of a package, the first feed's source URL wins, the
/// same way the source metadata picks the first repository's version.
///
/// One HTTP request per package and feed, cached for a day, made lazily as the
/// solver visits packages. A Bioconductor index is only requested for the
/// packages that release has, so CRAN packages cost no extra requests.
///
/// The feed of a curated PPM repository only has the binaries of the curated
/// versions, at the paths of that repository, see [`CuratedSet::binary_url`].
pub struct P3mBinaryLoader {
    target: BinaryTarget,
    feeds: Vec<(MetadataFeed, Option<HashSet<String>>)>,
    /// The curated packages of each feed in [`P3mBinaryLoader::feeds`], for
    /// the feed of a curated PPM repository.
    curated: Vec<Option<Arc<CuratedSet>>>,
}

impl P3mBinaryLoader {
    /// A loader for the indices of `feeds`, whose metadata must already be
    /// in the cache, see [`crate::repos::cranlike_metadata::ensure_feeds_fresh`].
    pub fn new_for(target: BinaryTarget, feeds: &[MetadataFeed]) -> Self {
        // The offline feeds have no binary index, see
        // [`super::offline::OfflineBinaryLoader`].
        let feeds: Vec<MetadataFeed> = feeds
            .iter()
            .filter(|feed| feed.offline.is_none())
            .cloned()
            .collect();
        let curated: Vec<Option<Arc<CuratedSet>>> = feeds
            .iter()
            .map(|feed| {
                let c = feed.curated.as_ref()?;
                crate::repos::curated::load(c)
                    .map_err(|e| debug!("Cannot load curated repository: {}", e))
                    .ok()
            })
            .collect();
        let feeds = feeds
            .iter()
            .zip(curated.iter())
            .map(|(feed, set)| {
                let names = if let Some(set) = set {
                    Some(set.names())
                } else if feed.curated.is_some() {
                    // Cannot load the curated packages: no binaries.
                    Some(HashSet::new())
                } else if feed.repo.is_bioc() {
                    // Without the names, no Bioconductor index is fetched,
                    // and the release's packages solve from source.
                    Some(feed_package_names(feed).unwrap_or_else(|e| {
                        debug!("Cannot list the packages of {}: {}", feed.repo, e);
                        HashSet::new()
                    }))
                } else {
                    None
                };
                (feed.clone(), names)
            })
            .collect();
        P3mBinaryLoader {
            target,
            feeds,
            curated,
        }
    }

    fn has(names: &Option<HashSet<String>>, package: &str) -> bool {
        names.as_ref().is_none_or(|n| n.contains(package))
    }
}

impl BinaryIndexLoader for P3mBinaryLoader {
    fn load_artifacts(&self, package: &str) -> Result<PackageArtifacts, Box<dyn Error>> {
        let mut out = PackageArtifacts::default();
        for ((feed, names), curated) in self.feeds.iter().zip(self.curated.iter()) {
            if !Self::has(names, package) {
                continue;
            }
            let Some(cached) = load_binary_index_in(feed, package, None)? else {
                continue;
            };
            let mut artifacts = artifacts_for_target(&cached.index, &self.target);
            if let Some(set) = curated {
                curate_artifacts(&mut artifacts, feed, set, package);
                out.merge(artifacts);
                continue;
            }
            for bin in &mut artifacts.binaries {
                bin.repository = Some(feed.repo.clone());
                bin.url = resolve_index_url(feed, package, &bin.url);
            }
            for url in artifacts.source_urls.values_mut() {
                *url = resolve_index_url(feed, package, url);
            }
            out.merge(artifacts);
        }
        Ok(out)
    }

    fn target_name(&self) -> String {
        self.target.name()
    }

    fn prefetch(&self, packages: &[String]) {
        for (feed, names) in &self.feeds {
            let packages: Vec<String> = packages
                .iter()
                .filter(|p| Self::has(names, p))
                .cloned()
                .collect();
            prefetch_binary_indices_in(feed, &packages, None);
        }
    }
}

/// Keep the artifacts of the curated versions `set` of `package` only, at
/// the paths of the curated repository. The binaries of the archived
/// versions are mostly not available, then they are dropped, and the version
/// is installed from source.
fn curate_artifacts(
    artifacts: &mut PackageArtifacts,
    feed: &MetadataFeed,
    set: &CuratedSet,
    package: &str,
) {
    // The paths of the metadata, in the curated repository.
    let feed = feed
        .curated
        .as_ref()
        .map(|c| feed.clone().with_files(&c.url()))
        .unwrap_or_else(|| feed.clone());
    let binaries = std::mem::take(&mut artifacts.binaries);
    for mut bin in binaries {
        let url = resolve_index_url(&feed, package, &bin.url);
        let Some(url) = set.binary_url(package, &bin.version.original, &url) else {
            continue;
        };
        bin.url = url;
        bin.repository = Some(feed.repo.clone());
        artifacts.binaries.push(bin);
    }
    let allowed = |v: &RPackageVersion| set.allows(package, &v.original);
    artifacts.source_urls = artifacts
        .source_urls
        .keys()
        .filter_map(|v| Some((v.clone(), set.source_url(package, &v.original)?)))
        .collect();
    artifacts.source_sha256.retain(|v, _| allowed(v));
}

impl PackageArtifacts {
    /// Add the artifacts of a lower priority source: all of its binaries,
    /// but only the source URLs and hashes of versions we do not have yet.
    fn merge(&mut self, mut other: PackageArtifacts) {
        self.binaries.append(&mut other.binaries);
        for (ver, url) in other.source_urls {
            self.source_urls.entry(ver).or_insert(url);
        }
        for (ver, sha) in other.source_sha256 {
            self.source_sha256.entry(ver).or_insert(sha);
        }
    }
}

/// The binary package type, its path in a CRAN-like repository, and the file
/// extension of its packages, for a build target. Only macOS and Windows
/// x86_64 have a standard binary layout, everything else is source only.
pub fn cranlike_binary_layout(target: &BinaryTarget) -> Option<(String, String, &'static str)> {
    let (pkg_type, ext) = match target.platform.as_str() {
        "windows" if target.arch == "x86_64" => ("win.binary".to_string(), ".zip"),
        "macos" => {
            let platform = OsVersion {
                rig_platform: None,
                arch: if target.arch == "arm64" {
                    "aarch64".to_string()
                } else {
                    target.arch.clone()
                },
                vendor: "apple".to_string(),
                os: "darwin".to_string(),
                distro: None,
                version: None,
            };
            let rver = format!("{}.0", target.r_version);
            (platform_to_pkg_type(&platform, &rver)?, ".tgz")
        }
        _ => return None,
    };
    let path = package_type_to_path(&pkg_type, &target.r_version).ok()?;
    Some((pkg_type, path, ext))
}

/// A [`BinaryIndexLoader`] backed by the binary `PACKAGES` indices of
/// CRAN-like repositories.
///
/// The indices are downloaded when the loader is created, one per
/// repository, and then queried per package from the metadata database. A
/// repository without binaries for the target simply has none.
pub struct CranlikeBinaryLoader {
    target: BinaryTarget,
    pkg_type: String,
    /// The repositories, with the database keys of their binary and source
    /// indices.
    repos: Vec<(RepoId, String, String)>,
    conn: Option<rusqlite::Connection>,
}

impl CranlikeBinaryLoader {
    pub fn new_for(target: BinaryTarget, repos: &[CranlikeRepo]) -> Self {
        let mut loader = CranlikeBinaryLoader {
            target,
            pkg_type: String::new(),
            repos: vec![],
            conn: None,
        };
        let Some((pkg_type, path, ext)) = cranlike_binary_layout(&loader.target) else {
            return loader;
        };
        for repo in repos {
            let r_version = loader.target.r_version.clone();
            if let Err(e) = ensure_cranlike_index(repo, &path, &pkg_type, Some(&r_version), ext) {
                debug!("Cannot load binary packages of {}: {}", repo.url, e);
                continue;
            }
            loader.repos.push((
                repo.repo_id(),
                cranlike_key(repo, &path),
                cranlike_key(repo, "src/contrib"),
            ));
        }
        loader.pkg_type = pkg_type;
        loader.conn = open_metadata_db()
            .map_err(|e| debug!("Cannot open the package metadata database: {}", e))
            .ok();
        loader
    }
}

impl BinaryIndexLoader for CranlikeBinaryLoader {
    fn load_artifacts(&self, package: &str) -> Result<PackageArtifacts, Box<dyn Error>> {
        let mut out = PackageArtifacts::default();
        let Some(conn) = &self.conn else {
            return Ok(out);
        };
        for (idx, (repo, key, src_key)) in self.repos.iter().enumerate() {
            let rows = cranlike_index_rows(conn, key, &self.pkg_type, package)?;
            if rows.is_empty() {
                continue;
            }
            // Like P3M, a binary carries the hash of the source package it
            // was built from, if the repository has it.
            let sources = cranlike_index_rows(conn, src_key, "source", package)?;
            for row in rows {
                let Some(url) = row.download_url else {
                    continue;
                };
                let sha256 = sources
                    .iter()
                    .find(|s| s.version == row.version)
                    .and_then(|s| s.checksum.clone())
                    .or(row.checksum)
                    .unwrap_or_default();
                out.binaries.push(BinaryArtifact {
                    version: row.version,
                    // The row of a P3M index is small, so this does not
                    // clash with the builds of the same version there.
                    row: u32::MAX - idx as u32,
                    url,
                    // Empty if the repository has no checksums: then an
                    // installed package of the same version is up to date.
                    sha256,
                    linkingto: vec![],
                    repository: Some(repo.clone()),
                    built: row.built,
                });
            }
        }
        Ok(out)
    }

    fn target_name(&self) -> String {
        self.target.name()
    }
}

/// How long a snapshot's binary `PACKAGES` file, or a Linux binary URL
/// without a binary, is cached, in hours. Package Manager may still build a
/// binary of an old version, which then appears in the snapshot of its
/// transaction.
const PPM_GIT_BINARY_TTL_HOURS: f64 = 7.0 * 24.0;

/// A [`BinaryIndexLoader`] for Package Manager Git and local repositories,
/// for every version of their packages, see [`crate::repos::ppm_git`].
///
/// A version's binaries are in the snapshot of the transaction that added
/// the version:
///
/// * On macOS and Windows they are in the binary `PACKAGES` file of that
///   snapshot, e.g. `<repo>/<tran>/bin/macosx/sonoma-arm64/contrib/4.6`.
///   These are cached for a week, as a binary may be added later.
/// * On Linux, the binary `PACKAGES` files of Package Manager are not
///   usable (the arm64 one lists the x86_64 binaries), so rig asks the
///   `__linux__` URL of each version with a `HEAD` request, see
///   [`probe_linux_binaries`]. A binary is cached for good, no binary for a
///   week.
///
/// Like for P3M, the hash of a binary is the sha256 of the source package
/// it was built from, which the history has for every version.
pub struct PpmGitBinaryLoader {
    target: BinaryTarget,
    repos: Vec<(CranlikeRepo, PpmRepoRef)>,
    /// The binary package type and its path in a snapshot, on macOS and
    /// Windows.
    layout: Option<(String, String)>,
    conn: Option<rusqlite::Connection>,
}

impl PpmGitBinaryLoader {
    /// A loader for the Package Manager Git and local repositories among
    /// `repos`.
    /// Their histories must already be in the cache, see
    /// [`crate::repos::cranlike_metadata::ensure_repos_fresh`].
    pub fn new_for(target: BinaryTarget, repos: &[CranlikeRepo]) -> Self {
        let repos: Vec<(CranlikeRepo, PpmRepoRef)> = repos
            .iter()
            .filter(|r| r.protocol == CranlikeProtocol::PpmApi)
            .filter_map(|r| r.ppm.clone().map(|p| (r.clone(), p)))
            .collect();
        let conn = open_metadata_db()
            .map_err(|e| debug!("Cannot open the package metadata database: {}", e))
            .ok();
        let mut loader = PpmGitBinaryLoader {
            target,
            repos,
            layout: None,
            conn,
        };
        let Some(conn) = &loader.conn else {
            return loader;
        };
        if let Some((pkg_type, path, ext)) = cranlike_binary_layout(&loader.target) {
            for (repo, ppm) in &loader.repos {
                for tran in transactions(conn, repo, ppm) {
                    let snap = snapshot_repo(repo, ppm, tran);
                    if let Err(e) = ensure_cranlike_index_ttl(
                        &snap,
                        &path,
                        &pkg_type,
                        Some(&loader.target.r_version),
                        ext,
                        PPM_GIT_BINARY_TTL_HOURS,
                    ) {
                        debug!("Cannot load binary packages of {}: {}", snap.url, e);
                    }
                }
            }
            loader.layout = Some((pkg_type, path));
        } else if loader.is_linux() {
            loader.probe_linux();
        }
        loader
    }

    fn is_linux(&self) -> bool {
        !matches!(self.target.platform.as_str(), "macos" | "windows")
    }

    /// The `__linux__` URL of a version, from its source URL in the history.
    fn linux_url(&self, ppm: &PpmRepoRef, source_url: &str) -> Option<String> {
        let tran = transaction_of(ppm, source_url)?;
        let file = source_url.rsplit('/').next()?;
        Some(linux_binary_url(
            ppm,
            &self.target.platform,
            tran,
            file,
            &self.target.r_version,
            &self.target.arch,
        ))
    }

    /// Find out which versions have a Linux binary for the target, for the
    /// ones not in the cache.
    fn probe_linux(&self) {
        let Some(conn) = &self.conn else {
            return;
        };
        let mut todo = vec![];
        for (repo, ppm) in &self.repos {
            let urls = ppm_git_history_urls(conn, repo).unwrap_or_else(|e| {
                debug!("Cannot read the versions of {}: {}", repo.name, e);
                vec![]
            });
            for url in urls {
                let Some(url) = self.linux_url(ppm, &url) else {
                    continue;
                };
                if ppm_git_linux_binary_cached(conn, &url, PPM_GIT_BINARY_TTL_HOURS).is_none() {
                    todo.push(url);
                }
            }
        }
        if todo.is_empty() {
            return;
        }
        debug!("Looking for {} Linux binaries", todo.len());
        let tag = linux_binary_tag(
            &self.target.r_version,
            &self.target.platform,
            &self.target.arch,
        );
        let found = probe_linux_binaries(&todo, &tag);
        for (url, is_binary) in todo.iter().zip(found) {
            let Some(is_binary) = is_binary else {
                continue;
            };
            if let Err(e) = ppm_git_linux_binary_store(conn, url, is_binary) {
                debug!("Cannot cache {}: {}", url, e);
            }
        }
    }
}

/// The transactions of the versions in the history of `repo`.
fn transactions(conn: &rusqlite::Connection, repo: &CranlikeRepo, ppm: &PpmRepoRef) -> Vec<i64> {
    let urls = ppm_git_history_urls(conn, repo).unwrap_or_else(|e| {
        debug!("Cannot read the versions of {}: {}", repo.name, e);
        vec![]
    });
    let mut out: Vec<i64> = urls.iter().filter_map(|u| transaction_of(ppm, u)).collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// The snapshot of transaction `tran` of `repo`, as a CRAN-like repository.
fn snapshot_repo(repo: &CranlikeRepo, ppm: &PpmRepoRef, tran: i64) -> CranlikeRepo {
    CranlikeRepo {
        name: repo.name.clone(),
        url: snapshot_url(ppm, tran),
        protocol: CranlikeProtocol::Cran,
        ppm: None,
        vulns: None,
        blocks: None,
    }
}

impl BinaryIndexLoader for PpmGitBinaryLoader {
    fn load_artifacts(&self, package: &str) -> Result<PackageArtifacts, Box<dyn Error>> {
        let mut out = PackageArtifacts::default();
        let Some(conn) = &self.conn else {
            return Ok(out);
        };
        for (idx, (repo, ppm)) in self.repos.iter().enumerate() {
            for row in ppm_git_history_rows(conn, repo, package)? {
                let Some(source_url) = row.download_url else {
                    continue;
                };
                let sha256 = row.checksum.clone().unwrap_or_default();
                out.source_urls
                    .entry(row.version.clone())
                    .or_insert_with(|| source_url.clone());
                if !sha256.is_empty() {
                    out.source_sha256
                        .entry(row.version.clone())
                        .or_insert_with(|| sha256.clone());
                }
                let binary = match &self.layout {
                    Some((pkg_type, path)) => {
                        let Some(tran) = transaction_of(ppm, &source_url) else {
                            continue;
                        };
                        let key = cranlike_key(&snapshot_repo(repo, ppm, tran), path);
                        cranlike_index_rows(conn, &key, pkg_type, package)?
                            .into_iter()
                            .find(|b| b.version == row.version)
                            .and_then(|b| b.download_url.map(|url| (url, b.built)))
                    }
                    None if self.is_linux() => self
                        .linux_url(ppm, &source_url)
                        .filter(|url| {
                            ppm_git_linux_binary_cached(conn, url, PPM_GIT_BINARY_TTL_HOURS)
                                == Some(true)
                        })
                        .map(|url| (url, None)),
                    None => None,
                };
                let Some((url, built)) = binary else {
                    continue;
                };
                out.binaries.push(BinaryArtifact {
                    version: row.version,
                    // Apart from the rows of P3M and of other CRAN-like
                    // repositories, see `CranlikeBinaryLoader`.
                    row: u32::MAX - 1000 - idx as u32,
                    url,
                    sha256,
                    linkingto: vec![],
                    repository: Some(repo.repo_id()),
                    built,
                });
            }
        }
        Ok(out)
    }

    fn target_name(&self) -> String {
        self.target.name()
    }
}

/// Several [`BinaryIndexLoader`]s for the same target, in order of
/// precedence: their binaries together, and the source URLs and hashes of
/// the first loader that has them.
pub struct ChainedBinaryLoader {
    loaders: Vec<Box<dyn BinaryIndexLoader>>,
}

impl ChainedBinaryLoader {
    pub fn new(loaders: Vec<Box<dyn BinaryIndexLoader>>) -> Self {
        ChainedBinaryLoader { loaders }
    }
}

impl BinaryIndexLoader for ChainedBinaryLoader {
    fn load_artifacts(&self, package: &str) -> Result<PackageArtifacts, Box<dyn Error>> {
        let mut out = PackageArtifacts::default();
        for loader in &self.loaders {
            match loader.load_artifacts(package) {
                Ok(artifacts) => out.merge(artifacts),
                Err(e) => debug!("Failed to load binary artifacts for '{}': {}", package, e),
            }
        }
        Ok(out)
    }

    fn target_name(&self) -> String {
        self.loaders
            .first()
            .map(|l| l.target_name())
            .unwrap_or_default()
    }

    fn prefetch(&self, packages: &[String]) {
        for loader in &self.loaders {
            loader.prefetch(packages);
        }
    }
}

/// Narrow an index to one target.
///
/// Split out from the loader so it can be exercised against the fixtures without
/// touching the network.
///
/// Rows are dropped rather than reported when they cannot be used: a version or
/// a `linkingto` version that does not parse as an [`RPackageVersion`] cannot be
/// compared with what the source metadata says, and a build we cannot pin
/// correctly is worse than no build at all.
pub fn artifacts_for_target(index: &BinaryIndex, target: &BinaryTarget) -> PackageArtifacts {
    let mut out = PackageArtifacts::default();
    for version in index.versions() {
        let parsed = match RPackageVersion::from_str(version) {
            Ok(v) => v,
            Err(_) => {
                debug!(
                    "Skipping unparseable version '{}' of '{}' in binary index",
                    version,
                    index.package()
                );
                continue;
            }
        };
        for row in index.rows_for_version(version) {
            if row.is_source() {
                out.source_urls
                    .entry(parsed.clone())
                    .or_insert_with(|| row.url().to_string());
                out.source_sha256
                    .entry(parsed.clone())
                    .or_insert_with(|| row.source_id().to_string());
                continue;
            }
            if row.platform() != target.triple || row.r_version() != target.r_version {
                continue;
            }
            let mut linkingto = Vec::new();
            let mut ok = true;
            for lt in row.linkingto() {
                match RPackageVersion::from_str(lt.version) {
                    Ok(v) => linkingto.push((lt.package.to_string(), v, lt.sha256.to_string())),
                    Err(_) => {
                        debug!(
                            "Skipping binary {} {} (row {}): unparseable LinkingTo version \
                            '{} {}'",
                            index.package(),
                            version,
                            row.row_index(),
                            lt.package,
                            lt.version
                        );
                        ok = false;
                        break;
                    }
                }
            }
            if !ok {
                continue;
            }
            out.binaries.push(BinaryArtifact {
                version: parsed.clone(),
                row: row.row_index() as u32,
                url: row.url().to_string(),
                sha256: row.source_id().to_string(),
                linkingto,
                repository: None,
                built: row.built().map(String::from),
            });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn fixture_index(name: &str) -> BinaryIndex {
        let path = PathBuf::from("tests/fixtures/binaries").join(name);
        let rows = crate::repos::binaries::parse_binaries_tsv(&fs::read(path).unwrap()).unwrap();
        // `BinaryRow` has no package name, so take it from the file name.
        let package = name.split('.').next().unwrap();
        let blob = crate::repos::binaries::blob::build(package, &rows).unwrap();
        BinaryIndex::open_blob(&blob).unwrap()
    }

    fn target(platform: &str, arch: &str, r_version: &str) -> BinaryTarget {
        let triple_arch = if arch == "arm64" { "aarch64" } else { arch };
        let triple = match platform {
            "macos" => format!("{}-apple-darwin", triple_arch),
            "windows" => format!("{}-w64-mingw32", triple_arch),
            "xenial" => format!("{}-unknown-linux-gnu-ubuntu-16.04", triple_arch),
            other => format!("{}-{}", triple_arch, other),
        };
        BinaryTarget {
            platform: platform.to_string(),
            arch: arch.to_string(),
            r_version: r_version.to_string(),
            triple,
        }
    }

    #[test]
    fn cranlike_binary_layouts() {
        let layout = |p: &str, a: &str, r: &str| cranlike_binary_layout(&target(p, a, r));
        assert_eq!(
            layout("macos", "arm64", "4.5"),
            Some((
                "mac.binary.big-sur-arm64".to_string(),
                "bin/macosx/big-sur-arm64/contrib/4.5".to_string(),
                ".tgz"
            ))
        );
        assert_eq!(
            layout("macos", "x86_64", "4.5").unwrap().1,
            "bin/macosx/big-sur-x86_64/contrib/4.5"
        );
        assert_eq!(
            layout("macos", "arm64", "4.6").unwrap().1,
            "bin/macosx/sonoma-arm64/contrib/4.6"
        );
        assert_eq!(
            layout("windows", "x86_64", "4.5"),
            Some((
                "win.binary".to_string(),
                "bin/windows/contrib/4.5".to_string(),
                ".zip"
            ))
        );
        assert_eq!(layout("windows", "arm64", "4.5"), None);
        assert_eq!(layout("jammy", "x86_64", "4.5"), None);
    }

    struct FixedLoader(Vec<(&'static str, &'static str, &'static str)>);

    impl BinaryIndexLoader for FixedLoader {
        fn load_artifacts(&self, _package: &str) -> Result<PackageArtifacts, Box<dyn Error>> {
            let mut out = PackageArtifacts::default();
            for (ver, url, sha) in &self.0 {
                let v = RPackageVersion::from_str(ver).unwrap();
                out.source_urls.insert(v.clone(), url.to_string());
                out.source_sha256.insert(v, sha.to_string());
            }
            Ok(out)
        }
        fn target_name(&self) -> String {
            "testos-x86_64".to_string()
        }
    }

    #[test]
    fn chained_loader_prefers_the_first_loader() {
        let chained = ChainedBinaryLoader::new(vec![
            Box::new(FixedLoader(vec![("1.0", "first", "a")])),
            Box::new(FixedLoader(vec![
                ("1.0", "second", "b"),
                ("2.0", "second", "c"),
            ])),
        ]);
        let artifacts = chained.load_artifacts("pkg").unwrap();
        let v1 = RPackageVersion::from_str("1.0").unwrap();
        let v2 = RPackageVersion::from_str("2.0").unwrap();
        assert_eq!(artifacts.source_urls[&v1], "first");
        assert_eq!(artifacts.source_sha256[&v1], "a");
        assert_eq!(artifacts.source_urls[&v2], "second");
        assert_eq!(chained.target_name(), "testos-x86_64");
    }

    #[test]
    fn source_urls_come_from_the_index() {
        let index = fixture_index("pak.tsv.zst");
        let artifacts = artifacts_for_target(&index, &target("macos", "arm64", "4.5"));
        let v = RPackageVersion::from_str("0.9.0").unwrap();
        assert!(artifacts.source_urls[&v].ends_with("/src/contrib/pak_0.9.0.tar.gz"));
        // Source rows are collected whatever the target is.
        let other = artifacts_for_target(&index, &target("nosuchdistro", "x86_64", "4.5"));
        assert_eq!(other.source_urls.len(), artifacts.source_urls.len());
        assert!(other.binaries.is_empty());
    }

    #[test]
    fn only_the_target_s_binaries_are_offered() {
        let index = fixture_index("pak.tsv.zst");
        let artifacts = artifacts_for_target(&index, &target("macos", "arm64", "4.5"));
        assert!(!artifacts.binaries.is_empty());
        for bin in artifacts.binaries.iter() {
            let row = index
                .rows_for_version(&bin.version.original)
                .find(|r| r.row_index() as u32 == bin.row)
                .unwrap();
            assert_eq!(row.platform(), "aarch64-apple-darwin");
            assert_eq!(row.r_version(), "4.5");
            assert_eq!(row.url(), bin.url);
        }
    }

    #[test]
    fn several_builds_of_one_version_differ_by_linkingto() {
        // dplyr 0.7.4 on Ubuntu 16.04/R 3.4 has several builds that differ only in the
        // plogr version they were compiled against.
        let index = fixture_index("dplyr.tsv.zst");
        let artifacts = artifacts_for_target(&index, &target("xenial", "x86_64", "3.4"));
        let mut builds: Vec<&BinaryArtifact> = artifacts
            .binaries
            .iter()
            .filter(|b| b.version.original == "0.7.4")
            .collect();
        builds.sort_by_key(|b| b.row);
        assert!(
            builds.len() > 1,
            "expected several 0.7.4 builds, got {}",
            builds.len()
        );
        // Each one pins its own LinkingTo versions, and they are not all the same.
        let plogr: Vec<String> = builds
            .iter()
            .filter_map(|b| {
                b.linkingto
                    .iter()
                    .find(|(p, _, _)| p == "plogr")
                    .map(|(_, v, _)| v.original.clone())
            })
            .collect();
        assert!(plogr.len() > 1);
        assert!(
            plogr.iter().any(|v| v != &plogr[0]),
            "expected differing plogr versions, got {:?}",
            plogr
        );
    }
}
