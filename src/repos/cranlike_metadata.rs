use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use flate2::read::GzDecoder;
use fs4::fs_std::FileExt;
use log::debug;
use rds2rust::RObject;
use rds2rust::RObject::*;
use rds2rust::VectorData;
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use xz2::read::XzDecoder;
use zstd::stream::read::Decoder as ZstdDecoder;

use crate::cache::{get_cache_dir, lock_file_is_current, lock_file_path, open_lock_file};
use crate::dcf::*;
use crate::download::{
    download_first_available_, fetch_optional_if_modified_, fetch_range_suffix_, ConditionalFetch,
    RangeFetch,
};
use crate::output::{Context, OUTPUT};
use crate::rds::*;
use crate::repos::blocks;
use crate::repos::curated::CuratedSet;
use crate::repos::feed::{
    resolve_download_url, CranlikeProtocol, CranlikeRepo, MetadataFeed, OfflineSource, PkgRepo,
    RepoFilter, RepoId,
};
use crate::repos::policy::VersionPolicy;
use crate::repos::vulns::{self, Vuln, VulnSource};
use crate::solver::PackageVersionLoader;
use crate::utils::{calculate_hash, create_parent_dir_if_needed, get_metadata_lock_timeout};

// `rig proj lock` now solves several `(R version, platform)` targets in
// parallel, each opening its own connection to the same on-disk cache
// database. Without a busy timeout, a connection that finds the database
// briefly locked by another thread's write (e.g. `ensure_db_schema`'s
// `CREATE TABLE IF NOT EXISTS`) would fail immediately with `SQLITE_BUSY`
// instead of waiting its turn.
fn open_db<P: AsRef<Path>>(path: P) -> Result<Connection, Box<dyn Error>> {
    if let Some(parent) = path.as_ref().parent() {
        std::fs::create_dir_all(parent)?;
    }
    let conn = Connection::open(path)?;
    conn.busy_timeout(std::time::Duration::from_secs(30))?;
    Ok(conn)
}

/// How often to check whether the metadata update lock is free.
const METADATA_LOCK_POLL: std::time::Duration = std::time::Duration::from_millis(200);

/// Take an exclusive lock on updating the metadata stored under `key`, held
/// until the returned `File` is dropped. `name` is the repository's name, for
/// the messages shown while waiting for the lock.
///
/// If another process holds the lock for longer than the
/// `metadata-lock-timeout` setting ([`get_metadata_lock_timeout`]), e.g.
/// because its download stalled, this warns and returns `None`, and the
/// caller updates the metadata without the lock.
///
/// Callers must check freshness again after taking the lock.
fn lock_metadata_update(key: &str, name: &str) -> Result<Option<File>, Box<dyn Error>> {
    let lock_path = lock_file_path(&format!("metadata-{}", calculate_hash(key)))?;
    lock_metadata_file(&lock_path, name, get_metadata_lock_timeout()?)
}

/// [`lock_metadata_update`], with the lock file at `lock_path`, waiting at
/// most `timeout` for it.
fn lock_metadata_file(
    lock_path: &Path,
    name: &str,
    timeout: std::time::Duration,
) -> Result<Option<File>, Box<dyn Error>> {
    let mut lock_file = open_lock_file(lock_path)?;
    let contended = fs4::lock_contended_error().raw_os_error();
    let deadline = std::time::Instant::now() + timeout;
    let mut announced = false;
    loop {
        match lock_file.try_lock_exclusive() {
            Ok(()) if lock_file_is_current(&lock_file, lock_path) => return Ok(Some(lock_file)),
            Ok(()) => {
                // `rig cache clean --category locks` deleted the file while
                // we waited for it, so this lock excludes no one.
                debug!(
                    "Lock file {} was removed, opening it again",
                    lock_path.display()
                );
                lock_file = open_lock_file(lock_path)?;
                continue;
            }
            Err(e) if e.raw_os_error() != contended => return Err(e.into()),
            Err(_) => {}
        }
        if !announced {
            debug!(
                "Metadata update lock {} is taken, waiting",
                lock_path.display()
            );
            OUTPUT.status(&format!(
                "Waiting for another rig process to update the metadata of repository {}",
                name
            ));
            announced = true;
        }
        if std::time::Instant::now() >= deadline {
            let secs = timeout.as_secs();
            let waited = if secs >= 60 && secs.is_multiple_of(60) {
                format!("{} minutes", secs / 60)
            } else {
                format!("{} seconds", secs)
            };
            OUTPUT.warn(&format!(
                "Gave up waiting for another rig process to update the metadata of \
                 repository {} after {}, updating it here",
                name, waited
            ));
            return Ok(None);
        }
        std::thread::sleep(METADATA_LOCK_POLL);
    }
}

pub(crate) fn package_type_to_path(
    pkg_type: &str,
    r_version: &str,
) -> Result<String, Box<dyn Error>> {
    use regex::Regex;

    if pkg_type == "source" {
        return Ok("src/contrib".to_string());
    }

    // Pattern: ^([[:lower:]]+)[.]binary(|[.]([[:alnum:]_-]+))$
    // In Rust regex: ^([a-z]+)\.binary(|\.([a-zA-Z0-9_-]+))$
    let re = Regex::new(r"^([a-z]+)\.binary(|\.([a-zA-Z0-9_-]+))$")?;

    if let Some(caps) = re.captures(pkg_type) {
        let os_raw = caps.get(1).map(|m| m.as_str()).unwrap_or("");

        // Switch "mac" -> "macosx", "win" -> "windows"
        let os = match os_raw {
            "mac" => "macosx",
            "win" => "windows",
            other => other,
        };

        // Check if there's a subtype (group 3)
        if let Some(subtype) = caps.get(3) {
            // bin/{os}/{subtype}/contrib/{ver}
            Ok(format!(
                "bin/{}/{}/contrib/{}",
                os,
                subtype.as_str(),
                r_version
            ))
        } else {
            // bin/{os}/contrib/{ver}
            Ok(format!("bin/{}/contrib/{}", os, r_version))
        }
    } else {
        bail!("Invalid package type: {}", pkg_type);
    }
}

pub(crate) fn minor_r_version(r_version: &str) -> Result<String, Box<dyn Error>> {
    // If version has only 2 parts (e.g., "4.3"), append ".0" for semver parsing
    let version_str = if r_version.matches('.').count() == 1 {
        format!("{}.0", r_version)
    } else {
        r_version.to_string()
    };

    let version = match semver::Version::parse(&version_str) {
        Ok(v) => v,
        Err(e) => {
            // Some callers (e.g. the build cache) treat this as a routine
            // "not a numeric version" case and handle it quietly; the ones
            // that consider it a real failure report it themselves.
            debug!("Invalid R version format '{}': {}", r_version, e);
            bail!("Invalid R version format '{}': {}", r_version, e)
        }
    };
    Ok(format!("{}.{}", version.major, version.minor))
}

/// Candidate metadata URLs for a repo path, in preference order: `PACKAGES.gz`,
/// `PACKAGES.rds`, `PACKAGES`. The plain `PACKAGES` URL doubles as the cache-key
/// for the temporary download file.
pub(crate) fn cranlike_urls(repo_url: &str, path: &str) -> [String; 3] {
    [
        repo_url.to_string() + "/" + path + "/PACKAGES.gz",
        repo_url.to_string() + "/" + path + "/PACKAGES.rds",
        repo_url.to_string() + "/" + path + "/PACKAGES",
    ]
}

/// Downloads/refreshes the ALLPACKAGES and ARCHIVEDPACKAGES caches of `feed`
/// if stale.
fn ensure_feed_fresh(feed: &MetadataFeed) -> Result<(), Box<dyn Error>> {
    if let Some(source) = &feed.offline {
        return super::offline::ensure_offline_fresh(feed, source, &feed_display_name(feed));
    }
    let url = feed.allpackages_url.as_str();
    ensure_packages_cached(
        &[url],
        url,
        url,
        "source",
        None,
        "ALLPACKAGES",
        Feed::Cranlike,
        &feed_display_name(feed),
    )?;
    ensure_archived_fresh(feed)?;
    Ok(())
}

fn ensure_archived_fresh(feed: &MetadataFeed) -> Result<(), Box<dyn Error>> {
    let url = feed.archived_url.as_str();
    ensure_packages_cached(
        &[url],
        url,
        url,
        "source",
        None,
        "ARCHIVEDPACKAGES",
        Feed::Archived,
        &feed_display_name(feed),
    )?;
    Ok(())
}

/// The name of `feed` in status messages.
fn feed_display_name(feed: &MetadataFeed) -> String {
    if let Some(name) = feed.offline.as_ref().and(feed.name.as_ref()) {
        return name.clone();
    }
    match &feed.repo {
        RepoId::Cran if is_append_only(&feed.allpackages_url) => "P3M".to_string(),
        RepoId::Cran => feed
            .allpackages_url
            .trim_end_matches("/ALLPACKAGES.zst")
            .to_string(),
        RepoId::Bioc(v) => format!("Bioconductor {}", v),
        RepoId::Cranlike { name, .. } => name.clone(),
    }
}

lazy_static::lazy_static! {
    /// The Bioconductor feeds that failed to load in this process. They are
    /// not tried again, so that the solves of several targets do not each
    /// download (and warn about) the same missing feed.
    static ref FAILED_FEEDS: std::sync::Mutex<std::collections::HashSet<String>> =
        std::sync::Mutex::new(std::collections::HashSet::new());

    /// The repositories whose metadata update was already reported in this
    /// process, see [`announce_update`].
    static ref ANNOUNCED_REPOS: std::sync::Mutex<std::collections::HashSet<String>> =
        std::sync::Mutex::new(std::collections::HashSet::new());

    /// Held while updating the history of a Package Manager Git or local repository,
    /// so that the solves of several targets do not ask the API about the
    /// same versions at the same time.
    static ref PPM_GIT_HISTORY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
}

/// Report that the metadata of repository `name` is being updated, once per
/// process. A repository has several metadata files (e.g. a source and a
/// binary index), and they should not each print a line.
pub(crate) fn announce_update(name: &str) {
    if ANNOUNCED_REPOS.lock().unwrap().insert(name.to_string()) {
        OUTPUT.status(&format!("Updating metadata of repository {}", name));
    }
}

/// Downloads/refreshes the caches of `feeds` if stale, and returns the feeds
/// that are usable. `rig proj lock` calls this once, sequentially, before
/// fanning solves for several targets out to threads, so those threads only
/// ever read the cache (via [`DbSourcePackageLoader::new_for`], which also
/// calls this but then finds nothing to download).
///
/// CRAN's feed must load. A Bioconductor feed that fails to load (e.g. a
/// release older than the metadata server has) is dropped with a warning, and
/// the solve goes on with CRAN only.
pub(crate) fn ensure_feeds_fresh(
    feeds: &[MetadataFeed],
) -> Result<Vec<MetadataFeed>, Box<dyn Error>> {
    let mut out = vec![];
    for feed in feeds {
        if !feed.repo.is_bioc() {
            ensure_feed_fresh(feed)?;
            out.push(feed.clone());
            continue;
        }
        if FAILED_FEEDS.lock().unwrap().contains(&feed.allpackages_url) {
            continue;
        }
        match ensure_feed_fresh(feed) {
            Ok(()) => out.push(feed.clone()),
            Err(e) => {
                debug!(
                    "Cannot load Bioconductor metadata from {}, using CRAN only: {}",
                    feed.allpackages_url, e
                );
                OUTPUT.warn(&format!(
                    "Cannot load Bioconductor {} metadata, using CRAN packages only.",
                    feed.repo
                ));
                FAILED_FEEDS
                    .lock()
                    .unwrap()
                    .insert(feed.allpackages_url.clone());
            }
        }
    }
    Ok(out)
}

/// The database key of the `PACKAGES` index at `path` (e.g. `src/contrib`)
/// in a CRAN-like repository: its full URL, which is unique per repository,
/// package type and R version.
pub(crate) fn cranlike_key(repo: &CranlikeRepo, path: &str) -> String {
    format!("{}/{}", repo.url, path)
}

/// Ensure the source index of each of `repos` is fresh in the database, and
/// return the repositories that are usable. A repository whose index cannot
/// be loaded is dropped with a warning.
fn ensure_cranlike_sources_fresh(repos: &[PkgRepo]) -> Vec<PkgRepo> {
    // The CRAN feed of the solve, to tell the CRAN packages of a mixed
    // Package Manager repository from the others.
    let cran_key = repos.iter().find_map(|r| match r {
        PkgRepo::Extended(feed) if feed.repo == RepoId::Cran => Some(feed.allpackages_url.clone()),
        _ => None,
    });
    let mut out = vec![];
    for repo in repos {
        let PkgRepo::Cranlike(cranlike) = repo else {
            out.push(repo.clone());
            continue;
        };
        let key = cranlike_key(cranlike, "src/contrib");
        if FAILED_FEEDS.lock().unwrap().contains(&key) {
            continue;
        }
        match ensure_cranlike_index(cranlike, "src/contrib", "source", None, ".tar.gz") {
            Ok(()) => {
                // Without its history, the solve still has the current
                // versions, from `PACKAGES`.
                if let Err(e) = ensure_ppm_git_history(cranlike, cran_key.as_deref()) {
                    debug!("Cannot update the versions of {}: {}", cranlike.name, e);
                }
                out.push(repo.clone())
            }
            Err(e) => {
                debug!("Cannot load package metadata from {}: {}", key, e);
                OUTPUT.warn(&format!(
                    "Cannot load package metadata from repository {}, skipping it.",
                    cranlike.name
                ));
                FAILED_FEEDS.lock().unwrap().insert(key);
            }
        }
    }
    out
}

/// The versions of each package in the index with database key `key`.
fn index_versions(
    conn: &Connection,
    key: &str,
) -> Result<HashMap<String, Vec<String>>, Box<dyn Error>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    let mut stmt = conn.prepare("SELECT name, version FROM packages WHERE repo_id = ?1")?;
    for id in source_repo_ids(conn, key, "source")? {
        let rows = stmt.query_map(params![id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (name, version) = row?;
            out.entry(name).or_default().push(version);
        }
    }
    Ok(out)
}

/// The packages of the index with database key `key` that have a version
/// that is not a version of the same package in the feed with database key
/// `feed_key`. The `+` keeps SQLite from looking up the feed's rows by
/// `repo_id`, which is a scan of the whole feed for every package, instead
/// of by name and version.
fn versions_not_in(
    conn: &Connection,
    key: &str,
    feed_key: &str,
) -> Result<HashSet<String>, Box<dyn Error>> {
    let feed_ids = source_repo_ids(conn, feed_key, "source")?;
    let feed_ids = feed_ids
        .iter()
        .map(|id| id.to_string())
        .collect::<Vec<_>>()
        .join(", ");
    let mut stmt = conn.prepare(&format!(
        "SELECT DISTINCT p.name FROM packages p WHERE p.repo_id = ?1 AND NOT EXISTS \
         (SELECT 1 FROM packages c WHERE c.name = p.name AND c.version = p.version \
         AND +c.repo_id IN ({}))",
        feed_ids
    ))?;
    let mut out = HashSet::new();
    for id in source_repo_ids(conn, key, "source")? {
        for name in stmt.query_map(params![id], |row| row.get::<_, String>(0))? {
            out.insert(name?);
        }
    }
    Ok(out)
}

/// Ensure the history of a Package Manager Git or local repository is in the
/// database: every version of every package in its `PACKAGES` index, see
/// [`crate::repos::ppm_git`]. Call it after [`ensure_cranlike_index`]
/// refreshed the index. A no-op for other repositories.
///
/// For a mixed repository, one with a CRAN source and Git or local sources,
/// only the packages that do not come from CRAN have a history. CRAN's feed
/// `cran_key` has the CRAN ones. The candidates are the packages with a
/// version that is not in the feed, and the API tells which of them come
/// from another source. The others are new CRAN versions that the feed does
/// not have yet, the `PACKAGES` index serves them. rig remembers these, see
/// [`MixedCranVersions`], so it does not ask about them again. Without a
/// CRAN feed a mixed repository has no history.
///
/// The history is stored under [`ppm_git_history_key`], and it is never
/// refreshed, only added to: a version of a Git or local repository never changes.
/// rig only asks the API about a package if its current version is not in
/// the history yet. The current version is stored last, after the older
/// ones, so if a request fails, rig asks again next time.
fn ensure_ppm_git_history(
    repo: &CranlikeRepo,
    cran_key: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    let Some(key) = ppm_git_history_key(&PkgRepo::Cranlike(repo.clone())) else {
        return Ok(());
    };
    let Some(ppm) = &repo.ppm else {
        return Ok(());
    };
    let _guard = PPM_GIT_HISTORY_LOCK
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    let db = metadata_db_file()?;
    ensure_db_schema(&db)?;
    let conn = open_db(&db)?;
    let index_key = cranlike_key(repo, "src/contrib");
    let current = index_versions(&conn, &index_key)?;
    let candidates = match (ppm.is_mixed(), cran_key) {
        (false, _) => None,
        (true, Some(cran_key)) => Some(versions_not_in(&conn, &index_key, cran_key)?),
        (true, None) => {
            debug!(
                "No CRAN feed, no history for the packages of mixed repository {}",
                repo.name
            );
            return Ok(());
        }
    };
    let mut from_cran = MixedCranVersions::load(&index_key);
    let known = index_versions(&conn, &key)?;
    let mut wanted: Vec<crate::repos::ppm_git::Wanted> = current
        .iter()
        .filter(|(name, _)| candidates.as_ref().is_none_or(|c| c.contains(*name)))
        .filter(|(name, versions)| !versions.iter().all(|v| from_cran.has(name, v)))
        .filter(|(name, versions)| {
            let known = known.get(*name);
            !versions
                .iter()
                .all(|v| known.is_some_and(|k| k.contains(v)))
        })
        .map(|(name, _)| crate::repos::ppm_git::Wanted {
            package: name.clone(),
            known: known.get(name).cloned().unwrap_or_default(),
        })
        .collect();
    let has_history = !source_repo_ids(&conn, &key, "source")?.is_empty();
    drop(conn);
    if wanted.is_empty() && has_history {
        debug!("Versions of {} are up to date (cached)", repo.name);
        return Ok(());
    }
    wanted.sort_by(|a, b| a.package.cmp(&b.package));

    announce_update(&repo.name);
    // The sources of a mixed repository, by id.
    let sources: HashMap<i64, crate::repos::ppm_git::RepoSource> = if ppm.is_mixed() {
        crate::repos::ppm_git::fetch_sources(ppm)?
            .into_iter()
            .map(|s| (s.id, s))
            .collect()
    } else {
        HashMap::new()
    };
    let cran_sources: HashSet<i64> = sources
        .values()
        .filter(|s| s.is_cran())
        .map(|s| s.id)
        .collect();
    // The files of a mixed repository are at its last transaction.
    let last_tran = if ppm.is_mixed() {
        Some(crate::repos::curated::latest_transaction(
            &crate::repos::feed::CuratedRepo {
                base: ppm.base.clone(),
                repo: ppm.repo.clone(),
                bioc_version: None,
                latest: true,
                ..Default::default()
            },
        )?)
    } else {
        None
    };
    let fetched = crate::repos::ppm_git::fetch_new_versions(ppm, &wanted, &cran_sources);
    let mut packages = vec![];
    for (name, records) in fetched {
        for rec in records {
            let source = sources.get(&rec.source_id);
            if ppm.is_mixed() && source.is_none_or(|s| s.is_cran()) {
                debug!(
                    "{} {} of {} comes from CRAN, or an unknown source",
                    name, rec.version, repo.name
                );
                if source.is_some() {
                    from_cran.add(&name, &rec.version);
                }
                continue;
            }
            match rec.to_package(ppm) {
                Ok(mut pkg) => {
                    if let Some(source) = source {
                        pkg.ppm_source = Some(format!("{}::{}", source.kind(), source.name));
                    }
                    if let Some(tran) = last_tran {
                        pkg.download_url = Some(rec.mixed_download_url(ppm, tran));
                    }
                    packages.push(pkg)
                }
                Err(e) => debug!("Skipping {} {}: {}", name, rec.version, e),
            }
        }
    }
    debug!(
        "Adding {} versions to the history of {}",
        packages.len(),
        repo.name
    );
    if ppm.is_mixed() {
        from_cran.save(&index_key);
    }
    save_packages_to_db(
        &packages,
        &db,
        &key,
        None,
        "source",
        "ppm-git-history",
        None,
        false,
        None,
    )
}

/// The versions of a mixed Package Manager repository that the API said
/// come from its CRAN source, but that CRAN's feed does not have yet, see
/// [`ensure_ppm_git_history`]. Kept in the cache, so rig does not ask about
/// them again. Versions that the feed has by now are dropped, as they are
/// not candidates any more.
#[derive(Debug, Default)]
struct MixedCranVersions {
    versions: HashSet<(String, String)>,
    changed: bool,
}

impl MixedCranVersions {
    /// The cache file of the repository with index key `index_key`.
    fn path(index_key: &str) -> Option<std::path::PathBuf> {
        let dir = crate::cache::get_cache_dir().ok()?;
        Some(dir.join("p3m").join("mixed").join(format!(
            "cran-versions-{}.json",
            crate::utils::calculate_hash(index_key)
        )))
    }

    fn load(index_key: &str) -> MixedCranVersions {
        let versions: Vec<(String, String)> = MixedCranVersions::path(index_key)
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        MixedCranVersions {
            versions: versions.into_iter().collect(),
            changed: false,
        }
    }

    fn has(&self, name: &str, version: &str) -> bool {
        self.versions
            .contains(&(name.to_string(), version.to_string()))
    }

    fn add(&mut self, name: &str, version: &str) {
        self.changed |= self
            .versions
            .insert((name.to_string(), version.to_string()));
    }

    fn save(&self, index_key: &str) {
        if !self.changed {
            return;
        }
        let Some(path) = MixedCranVersions::path(index_key) else {
            return;
        };
        let mut versions: Vec<&(String, String)> = self.versions.iter().collect();
        versions.sort();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match serde_json::to_vec(&versions) {
            Ok(json) => {
                if let Err(e) = std::fs::write(&path, json) {
                    debug!("Cannot write {}: {}", path.display(), e);
                }
            }
            Err(e) => debug!("Cannot serialize the CRAN versions: {}", e),
        }
    }
}

/// The versions of `package` in the history of the Package Manager Git
/// repository `repo`, from the cache, see [`ensure_ppm_git_history`].
pub(crate) fn ppm_git_history_rows(
    conn: &Connection,
    repo: &CranlikeRepo,
    package: &str,
) -> Result<Vec<CranlikeRow>, Box<dyn Error>> {
    match ppm_git_history_key(&PkgRepo::Cranlike(repo.clone())) {
        Some(key) => cranlike_index_rows(conn, &key, "source", package),
        None => Ok(vec![]),
    }
}

/// The download URLs of every version in the history of the Package Manager
/// Git or local repository `repo`, from the cache.
pub(crate) fn ppm_git_history_urls(
    conn: &Connection,
    repo: &CranlikeRepo,
) -> Result<Vec<String>, Box<dyn Error>> {
    let Some(key) = ppm_git_history_key(&PkgRepo::Cranlike(repo.clone())) else {
        return Ok(vec![]);
    };
    let mut out = vec![];
    let mut stmt = conn.prepare(
        "SELECT download_url FROM packages WHERE repo_id = ?1 AND download_url IS NOT NULL",
    )?;
    for id in source_repo_ids(conn, &key, "source")? {
        for url in stmt.query_map(params![id], |row| row.get::<_, String>(0))? {
            out.push(url?);
        }
    }
    Ok(out)
}

/// A cached answer of [`crate::repos::ppm_git::probe_linux_binaries`] for
/// `url`: whether it serves a binary. A binary is cached for good, no binary
/// for `negative_ttl_hours`, as Package Manager may still build it.
pub(crate) fn ppm_git_linux_binary_cached(
    conn: &Connection,
    url: &str,
    negative_ttl_hours: f64,
) -> Option<bool> {
    conn.query_row(
        "SELECT is_binary FROM ppm_git_linux_binaries
         WHERE url = ?1
           AND (is_binary = 1 OR (julianday('now') - julianday(checked)) * 24 < ?2)",
        params![url, negative_ttl_hours],
        |row| row.get::<_, bool>(0),
    )
    .ok()
}

/// Remember whether `url` serves a binary, see
/// [`ppm_git_linux_binary_cached`].
pub(crate) fn ppm_git_linux_binary_store(
    conn: &Connection,
    url: &str,
    is_binary: bool,
) -> Result<(), Box<dyn Error>> {
    conn.execute(
        "INSERT OR REPLACE INTO ppm_git_linux_binaries (url, is_binary, checked)
         VALUES (?1, ?2, CURRENT_TIMESTAMP)",
        params![url, is_binary],
    )?;
    Ok(())
}

/// Ensure the `PACKAGES` index at `path` of a CRAN-like repository is in the
/// database and fresh (24h), downloading it if needed.
///
/// `pkg_type` is `source` or a binary type, e.g. `mac.binary.big-sur-arm64`,
/// `r_version` the minor R version of a binary index, and `ext` the file
/// extension of the packages, used to build their download URLs.
///
/// A repository without this index (404 for both `PACKAGES.gz` and
/// `PACKAGES`) is stored as an empty index, so that a repository without
/// binaries is not asked again for a day. Unlike ALLPACKAGES, a `PACKAGES`
/// file is rewritten, not appended to, so it is always downloaded in full.
pub(crate) fn ensure_cranlike_index(
    repo: &CranlikeRepo,
    path: &str,
    pkg_type: &str,
    r_version: Option<&str>,
    ext: &str,
) -> Result<(), Box<dyn Error>> {
    ensure_cranlike_index_ttl(repo, path, pkg_type, r_version, ext, 24.0)
}

/// [`ensure_cranlike_index`], with a cached index fresh for `ttl_hours`.
pub(crate) fn ensure_cranlike_index_ttl(
    repo: &CranlikeRepo,
    path: &str,
    pkg_type: &str,
    r_version: Option<&str>,
    ext: &str,
    ttl_hours: f64,
) -> Result<(), Box<dyn Error>> {
    let key = cranlike_key(repo, path);
    let db = metadata_db_file()?;
    ensure_db_schema(&db)?;
    if is_repo_cache_recent_(&db, &key, pkg_type, ttl_hours).unwrap_or(false) {
        debug!("Metadata of {} is up to date (cached)", key);
        return Ok(());
    }

    // Another process may be updating it already, see
    // [`lock_metadata_update`].
    let _lock = lock_metadata_update(&format!("{}/{}", key, pkg_type), &repo.name)?;
    if is_repo_cache_recent_(&db, &key, pkg_type, ttl_hours).unwrap_or(false) {
        debug!("Metadata of {} was updated by another process", key);
        return Ok(());
    }

    announce_update(&repo.name);
    let etag = get_repo_etag(&db, &key, pkg_type).ok();
    for file in ["PACKAGES.gz", "PACKAGES"] {
        let url = format!("{}/{}", key, file);
        match fetch_optional_if_modified_(&url, etag.as_deref(), None)? {
            ConditionalFetch::NotFound => continue,
            ConditionalFetch::NotModified => {
                touch_repo_last_updated(&db, &key, pkg_type)?;
                return Ok(());
            }
            ConditionalFetch::Fetched { bytes, etag } => {
                let data = decompress_gzip_maybe(bytes)?;
                let packages = parse_cranlike_packages(&data, repo, path, ext)?;
                debug!("Parsed {} packages from {}", packages.len(), url);
                save_packages_to_db(
                    &packages,
                    &db,
                    &key,
                    r_version,
                    pkg_type,
                    path,
                    etag.as_deref(),
                    true,
                    None,
                )?;
                return Ok(());
            }
        }
    }

    debug!("No PACKAGES file at {}", key);
    save_packages_to_db(&[], &db, &key, r_version, pkg_type, path, None, true, None)?;
    Ok(())
}

pub(crate) fn decompress_gzip_maybe(bytes: Vec<u8>) -> Result<Vec<u8>, Box<dyn Error>> {
    if bytes.len() >= 2 && bytes[0..2] == [0x1f, 0x8b] {
        let mut data = Vec::new();
        GzDecoder::new(bytes.as_slice()).read_to_end(&mut data)?;
        Ok(data)
    } else {
        Ok(bytes)
    }
}

/// Parse the `PACKAGES` file of a CRAN-like repository, at `path` in `repo`.
///
/// The packages get a download URL, unless the index has one (`DownloadURL`):
/// `File` or `<package>_<version><ext>` in the directory of the index, or in
/// its `Path` subdirectory. Their `sha256sum` is the `SHA256` checksum of the
/// file, or else its `MD5sum`: there is no upstream CRAN tarball here, so the
/// file itself is the identity of the package. If it changes, the package is
/// reinstalled, even if its version is the same. A package without either
/// checksum has no hash, and an installed package of the same version counts
/// as up to date.
fn parse_cranlike_packages(
    data: &[u8],
    repo: &CranlikeRepo,
    path: &str,
    ext: &str,
) -> Result<Vec<Package>, Box<dyn Error>> {
    let paragraphs = parse_dcf_reader(data)?;
    let mut packages = vec![];
    for para in paragraphs.iter() {
        let mut pkg = match Package::from_dcf_paragraph(para) {
            Ok(pkg) => pkg,
            Err(e) => {
                debug!(
                    "Skipping unparseable package metadata in {}: {}",
                    repo.url, e
                );
                continue;
            }
        };
        if pkg.download_url.is_none() {
            let file = pkg
                .file
                .clone()
                .unwrap_or_else(|| format!("{}_{}{}", pkg.name, pkg.version.original, ext));
            let dir = match &pkg.path {
                Some(sub) => format!("{}/{}/{}", repo.url, path, sub.trim_matches('/')),
                None => format!("{}/{}", repo.url, path),
            };
            pkg.download_url = Some(format!("{}/{}", dir, file));
        }
        if pkg.sha256sum.is_none() {
            pkg.sha256sum = para
                .get("SHA256")
                .or_else(|| para.get("MD5sum"))
                .map(|s| s.trim().to_string());
        }
        packages.push(pkg);
    }
    Ok(packages)
}

/// One package version in the `PACKAGES` index of a CRAN-like repository.
#[derive(Debug, Clone)]
pub(crate) struct CranlikeRow {
    pub version: RPackageVersion,
    pub download_url: Option<String>,
    pub checksum: Option<String>,
    /// The timestamp of the `Built` field, e.g. `2025-06-20 10:00:00 UTC`.
    pub built: Option<String>,
}

/// The timestamp of a `Built` field, as stored in the database, as JSON.
fn built_timestamp(json: Option<&str>) -> Option<String> {
    let built: DCFBuilt = serde_json::from_str(json?).ok()?;
    Some(built.timestamp).filter(|t| !t.is_empty())
}

/// The versions of `package` in the index with database key `key` (see
/// [`cranlike_key`]), from the cache, without refreshing it.
pub(crate) fn cranlike_index_rows(
    conn: &Connection,
    key: &str,
    pkg_type: &str,
    package: &str,
) -> Result<Vec<CranlikeRow>, Box<dyn Error>> {
    let repo_ids = source_repo_ids(conn, key, pkg_type)?;
    let mut stmt = conn.prepare_cached(
        "SELECT version, download_url, sha256sum, repo_id, built FROM packages WHERE name = ?1",
    )?;
    let rows = stmt.query_map(params![package], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, Option<String>>(2)?,
            row.get::<_, i64>(3)?,
            row.get::<_, Option<String>>(4)?,
        ))
    })?;
    let mut out = vec![];
    for row in rows {
        let (ver, download_url, checksum, repo_id, built) = row?;
        if !repo_ids.contains(&repo_id) {
            continue;
        }
        out.push(CranlikeRow {
            version: RPackageVersion::from_str(&ver)?,
            // A plain CRAN-like repository, never a P3M feed.
            download_url: download_url.map(|url| resolve_download_url(key, &url, None)),
            checksum,
            built: built_timestamp(built.as_deref()),
        });
    }
    Ok(out)
}

/// The database key and package type of the source index of a repository,
/// as stored by [`ensure_feeds_fresh`] or [`ensure_cranlike_index`].
fn source_index_key(repo: &PkgRepo) -> String {
    match repo {
        PkgRepo::Extended(feed) => feed.allpackages_url.clone(),
        PkgRepo::Cranlike(cranlike) => cranlike_key(cranlike, "src/contrib"),
    }
}

/// The database key of the version history of a Package Manager Git
/// repository, see [`ensure_ppm_git_history`]. `None` for other
/// repositories.
pub(crate) fn ppm_git_history_key(repo: &PkgRepo) -> Option<String> {
    match repo {
        PkgRepo::Cranlike(c) if c.protocol == CranlikeProtocol::PpmApi && c.ppm.is_some() => {
            Some(cranlike_key(c, "ppm-git-history"))
        }
        _ => None,
    }
}

/// A [`PackageVersionLoader`] backed by the shared SQLite database. It queries a
/// single package's versions on demand from the ALLPACKAGES histories of its
/// feeds (CRAN, and possibly a Bioconductor release), so the solver only
/// materializes the packages it actually visits instead of the whole version
/// history.
///
/// ALLPACKAGES already lists every version of every package ever published on
/// CRAN, including the current ones, so the current `PACKAGES` file of a CRAN
/// mirror is not consulted: it would only add versions published in the window
/// between the last ALLPACKAGES rebuild and now.
pub struct DbSourcePackageLoader {
    conn: Connection,
    /// repo ids of the indices to search, with the position of the
    /// repository they belong to in [`DbSourcePackageLoader::repos`], and
    /// whether the index is the fallback of the repository: the `PACKAGES`
    /// file of a Package Manager Git or local repository, whose versions are also in
    /// its history, with better URLs.
    repo_ids: Vec<(i64, usize, bool)>,
    /// For each repository in [`DbSourcePackageLoader::repos`], the URL of
    /// its index, that its download URLs are relative to, and the repository
    /// of the package files of a P3M feed, see [`resolve_download_url`].
    download_bases: Vec<(String, Option<String>)>,
    /// The repositories to search, in order: if several of them have the same
    /// version of a package, the first one wins.
    repos: Vec<RepoId>,
    /// `--exclude-newer` cutoff day, `YYYY-MM-DD`: versions whose snapshot
    /// date is after it are hidden from the solver.
    exclude_newer: Option<String>,
    /// The repositories each package may come from, see [`RepoFilter`].
    filter: RepoFilter,
    /// The OS the solve is for: versions whose `OS_type` does not work on
    /// it are hidden from the solver. `None` keeps every version, e.g. for a
    /// source-only lock, which may be installed on any OS.
    os_type: Option<OsType>,
    /// The packages `os_type` hid every version of, with their `OS_type`,
    /// see [`PackageVersionLoader::os_type_hidden`].
    os_type_hidden: RefCell<HashMap<String, String>>,
    /// The versions of each package that are hidden because their
    /// repository blocks them, with the reason, see
    /// [`PackageVersionLoader::blocked_hidden`].
    blocked_hidden: RefCell<HashMap<String, Vec<(RPackageVersion, String)>>>,
    /// The `ppm-cran-extended-offline` feeds, with their database keys.
    /// Some of their versions are only looked up when the solver asks for
    /// the package, see [`super::offline::resolve_pending`].
    offline: Vec<(String, OfflineSource)>,
    /// For each repository in [`DbSourcePackageLoader::repos`], the curated
    /// packages and versions of a feed of a curated PPM repository: only
    /// these are served, and they download from that repository, see
    /// [`super::curated`].
    curated: Vec<Option<Arc<CuratedSet>>>,
    /// For each repository in [`DbSourcePackageLoader::repos`], the
    /// database key of the source of the known vulnerabilities of its
    /// packages, see [`crate::repos::vulns`]. `None` if it has none, e.g. a
    /// Git repository, or if rig does not look them up. A package of one
    /// repository may be a different package in another one, so the
    /// vulnerabilities of a source only apply to its own repositories.
    vuln_keys: Vec<Option<String>>,
    /// The known vulnerabilities of each package and source looked up so
    /// far.
    vulns: RefCell<HashMap<(String, String), VulnList>>,
    /// For each repository in [`DbSourcePackageLoader::repos`], the
    /// database key of the source of its blocked versions, see
    /// [`crate::repos::blocks`]. `None` if it has none, e.g. a repository of
    /// the public P3M instance, or if rig does not look them up.
    block_keys: Vec<Option<String>>,
    /// The blocked versions of each package and source looked up so far.
    blocks: RefCell<HashMap<(String, String), BlockList>>,
}

/// The blocked versions of a package in a source, with their policies, see
/// [`DbSourcePackageLoader::blocks`].
type BlockList = Arc<HashMap<String, VersionPolicy>>;

/// The known vulnerabilities of a package in a source, see
/// [`DbSourcePackageLoader::vulns`].
type VulnList = Arc<Vec<Vuln>>;

impl DbSourcePackageLoader {
    /// A loader for `repos`, extended feeds and CRAN-like repositories, in
    /// order of precedence. A repository that fails to load is not searched,
    /// except for CRAN's feed, which must load.
    pub fn new_for_repos(repos: &[PkgRepo]) -> Result<Self, Box<dyn Error>> {
        let repos = ensure_repos_fresh(repos)?;
        let conn = open_metadata_db()?;
        let mut repo_ids = vec![];
        let mut download_bases = vec![];
        let mut curated = vec![];
        for (idx, repo) in repos.iter().enumerate() {
            let key = source_index_key(repo);
            let history = ppm_git_history_key(repo);
            for id in source_repo_ids(&conn, &key, "source")? {
                repo_ids.push((id, idx, history.is_some()));
            }
            if let Some(history) = &history {
                for id in source_repo_ids(&conn, history, "source")? {
                    repo_ids.push((id, idx, false));
                }
            }
            let files = match repo {
                PkgRepo::Extended(feed) => feed.files.clone(),
                PkgRepo::Cranlike(_) => None,
            };
            download_bases.push((key, files));
            curated.push(curated_set_of(repo));
        }
        let offline = repos
            .iter()
            .filter_map(|r| match r {
                PkgRepo::Extended(feed) => feed
                    .offline
                    .clone()
                    .map(|src| (feed.allpackages_url.clone(), src)),
                PkgRepo::Cranlike(_) => None,
            })
            .collect();
        let block_keys = block_keys(&repos)?;
        if block_keys.iter().any(|k| k.is_some()) {
            blocks::ensure_schema(&conn)?;
        }
        Ok(DbSourcePackageLoader {
            conn,
            repo_ids,
            download_bases,
            repos: repos.iter().map(|r| r.repo_id()).collect(),
            exclude_newer: None,
            filter: RepoFilter::default(),
            os_type: None,
            os_type_hidden: RefCell::new(HashMap::new()),
            blocked_hidden: RefCell::new(HashMap::new()),
            offline,
            curated,
            vuln_keys: vuln_keys(&repos)?,
            vulns: RefCell::new(HashMap::new()),
            block_keys,
            blocks: RefCell::new(HashMap::new()),
        })
    }

    /// A loader for the indices with database keys `keys`, in order of
    /// precedence, on an open connection, without refreshing anything.
    #[cfg(test)]
    fn from_conn(conn: Connection, keys: &[(&str, RepoId)]) -> Self {
        let mut repo_ids = vec![];
        for (idx, (key, _)) in keys.iter().enumerate() {
            for id in source_repo_ids(&conn, key, "source").unwrap() {
                repo_ids.push((id, idx, false));
            }
        }
        DbSourcePackageLoader {
            conn,
            repo_ids,
            download_bases: keys
                .iter()
                .map(|(key, _)| (key.to_string(), None))
                .collect(),
            repos: keys.iter().map(|(_, repo)| repo.clone()).collect(),
            exclude_newer: None,
            filter: RepoFilter::default(),
            os_type: None,
            os_type_hidden: RefCell::new(HashMap::new()),
            blocked_hidden: RefCell::new(HashMap::new()),
            offline: vec![],
            curated: vec![None; keys.len()],
            vuln_keys: vec![None; keys.len()],
            vulns: RefCell::new(HashMap::new()),
            block_keys: vec![None; keys.len()],
            blocks: RefCell::new(HashMap::new()),
        }
    }

    /// Add the blocked versions of the source `key` to the policies of the
    /// package versions of the repository at position `idx`, see
    /// [`crate::repos::blocks`].
    #[cfg(test)]
    fn with_block_key(mut self, idx: usize, key: String) -> Self {
        self.block_keys[idx] = Some(key);
        self
    }

    /// The blocked versions of `package` in the repository at position
    /// `idx`, from the PPM API, see [`crate::repos::blocks`]. A database
    /// error is only logged: then there are none.
    fn blocks_of(&self, idx: usize, package: &str) -> BlockList {
        let Some(key) = self.block_keys.get(idx).and_then(|k| k.as_ref()) else {
            return Arc::new(HashMap::new());
        };
        let cache_key = (package.to_string(), key.clone());
        if let Some(b) = self.blocks.borrow().get(&cache_key) {
            return b.clone();
        }
        let found = blocks::cached_blocks(&self.conn, key, package).unwrap_or_else(|e| {
            debug!("Cannot read the blocked versions of {}: {}", package, e);
            vec![]
        });
        let found: BlockList = Arc::new(found.into_iter().collect());
        self.blocks.borrow_mut().insert(cache_key, found.clone());
        found
    }

    /// Add the known vulnerabilities of the source `key` to the policies
    /// of the package versions of the repository at position `idx`, see
    /// [`crate::repos::vulns`].
    #[cfg(test)]
    fn with_vuln_key(mut self, idx: usize, key: String) -> Self {
        self.vuln_keys[idx] = Some(key);
        self
    }

    /// The known vulnerabilities of `package` in the repository at
    /// position `idx`, from the PPM API, see [`crate::repos::vulns`]. A
    /// database error is only logged: then there are none.
    fn vulns_of(&self, idx: usize, package: &str) -> VulnList {
        let Some(key) = self.vuln_keys.get(idx).and_then(|k| k.as_ref()) else {
            return Arc::new(vec![]);
        };
        let cache_key = (package.to_string(), key.clone());
        if let Some(v) = self.vulns.borrow().get(&cache_key) {
            return v.clone();
        }
        let found = vulns::cached_vulns(&self.conn, std::slice::from_ref(key), package)
            .unwrap_or_else(|e| {
                debug!("Cannot read the vulnerabilities of {}: {}", package, e);
                vec![]
            });
        let found = Arc::new(found);
        self.vulns.borrow_mut().insert(cache_key, found.clone());
        found
    }

    /// `policy`, the policy of `package` `version` in the repository at
    /// position `idx`, with the known vulnerabilities and the blocks of that
    /// repository from the PPM API.
    fn add_api_policy(
        &self,
        idx: usize,
        package: &str,
        version: &RPackageVersion,
        policy: Option<VersionPolicy>,
    ) -> Option<VersionPolicy> {
        let vulns = self.vulns_of(idx, package);
        let policy = vulns::with_vulns(policy, &vulns, version);
        let blocks = self.blocks_of(idx, package);
        if blocks.is_empty() {
            return policy;
        }
        let block = blocks.get(&version.to_string()).or_else(|| {
            blocks
                .iter()
                .find(|(v, _)| RPackageVersion::from_str(v).is_ok_and(|v| &v == version))
                .map(|(_, p)| p)
        });
        blocks::with_block(policy, block)
    }

    /// Only serve the curated versions `set` from the repository at
    /// position `idx`, see [`DbSourcePackageLoader::curated`].
    #[cfg(test)]
    fn with_curated(mut self, idx: usize, set: CuratedSet) -> Self {
        self.curated[idx] = Some(Arc::new(set));
        self
    }

    /// Hide the versions published after `cutoff` (`YYYY-MM-DD`), see
    /// [`crate::exclude_newer`]. `None` keeps every version.
    pub fn with_exclude_newer(mut self, cutoff: Option<String>) -> Self {
        self.exclude_newer = cutoff;
        self
    }

    /// Hide the versions that do not work on `os_type`, according to their
    /// `OS_type` field. `None` keeps every version.
    pub fn with_os_type(mut self, os_type: Option<OsType>) -> Self {
        self.os_type = os_type;
        self
    }

    /// Limit the repositories each package may come from, see
    /// [`RepoFilter`].
    pub fn with_repo_filter(mut self, filter: RepoFilter) -> Self {
        self.filter = filter;
        self
    }

    /// The repositories this loader searches, in order.
    pub fn repositories(&self) -> Vec<RepoId> {
        self.repos.clone()
    }

    /// The position and the repository of a database repo id.
    fn repo_of(&self, repo_id: i64) -> Option<(usize, &RepoId)> {
        self.repo_index(repo_id)
            .map(|(idx, _)| (idx, &self.repos[idx]))
    }

    /// The position of the repository of a database repo id, and whether
    /// it is a fallback index, see [`DbSourcePackageLoader::repo_ids`].
    fn repo_index(&self, repo_id: i64) -> Option<(usize, bool)> {
        self.repo_ids
            .iter()
            .find(|(id, _, _)| *id == repo_id)
            .map(|(_, idx, fallback)| (*idx, *fallback))
    }
}

/// Ensure the metadata of `repos` is fresh, and return the usable ones, in
/// order, see [`ensure_feeds_fresh`] and [`ensure_cranlike_sources_fresh`].
///
/// The feed of a curated PPM repository is only usable if its curated
/// packages can be loaded, see [`super::curated`]. Otherwise it is dropped,
/// with a warning: it is never used without the filter.
pub(crate) fn ensure_repos_fresh(repos: &[PkgRepo]) -> Result<Vec<PkgRepo>, Box<dyn Error>> {
    let usable_feeds = ensure_feeds_fresh(&PkgRepo::feeds(repos))?;
    let repos: Vec<PkgRepo> = repos
        .iter()
        .filter(|r| match r {
            PkgRepo::Extended(feed) => usable_feeds.contains(feed) && ensure_curated_loads(feed),
            PkgRepo::Cranlike(_) => true,
        })
        .cloned()
        .collect();
    let repos = ensure_cranlike_sources_fresh(&repos);
    if vulns::enabled()? {
        let sources: Vec<VulnSource> = repos.iter().filter_map(|r| r.vulns()).collect();
        if !sources.is_empty() {
            let mut conn = open_metadata_db()?;
            vulns::ensure_vulns_fresh(&mut conn, &sources);
        }
    }
    Ok(repos)
}

/// For each of `repos`, the database key of the source of the known
/// vulnerabilities of its packages, all `None` if rig does not look them
/// up, see [`crate::repos::vulns`].
fn vuln_keys(repos: &[PkgRepo]) -> Result<Vec<Option<String>>, Box<dyn Error>> {
    let enabled = vulns::enabled()?;
    Ok(repos
        .iter()
        .map(|r| r.vulns().filter(|_| enabled).map(|s| s.key()))
        .collect())
}

/// For each of `repos`, the database key of the source of its blocked
/// versions, all `None` if rig does not look them up, see
/// [`crate::repos::blocks`].
fn block_keys(repos: &[PkgRepo]) -> Result<Vec<Option<String>>, Box<dyn Error>> {
    let enabled = blocks::enabled()?;
    Ok(repos
        .iter()
        .map(|r| r.blocks().filter(|_| enabled).map(|s| s.key()))
        .collect())
}

/// Whether the curated packages of `feed` can be loaded, if it is the feed
/// of a curated PPM repository. A curated repository that fails to load is
/// not tried again in this process, and it is only reported once.
fn ensure_curated_loads(feed: &MetadataFeed) -> bool {
    let Some(curated) = &feed.curated else {
        return true;
    };
    let key = format!("curated:{}", curated.display_name());
    if FAILED_FEEDS.lock().unwrap().contains(&key) {
        return false;
    }
    match super::curated::load(curated) {
        Ok(_) => true,
        Err(e) => {
            debug!(
                "Cannot load the curated packages of {}: {}",
                curated.display_name(),
                e
            );
            OUTPUT.warn(&format!(
                "Cannot load the packages of curated repository {}, skipping it.",
                feed.name.clone().unwrap_or_else(|| curated.display_name())
            ));
            FAILED_FEEDS.lock().unwrap().insert(key);
            false
        }
    }
}

/// The curated packages of `repo`, if it is the feed of a curated PPM
/// repository, and they are loaded, see [`ensure_curated_loads`].
fn curated_set_of(repo: &PkgRepo) -> Option<Arc<CuratedSet>> {
    match repo {
        PkgRepo::Extended(MetadataFeed {
            curated: Some(curated),
            ..
        }) => super::curated::load(curated).ok(),
        _ => None,
    }
}

/// The shared metadata database, the same file every feed is cached in.
pub(crate) fn open_metadata_db() -> Result<Connection, Box<dyn Error>> {
    open_db(metadata_db_file()?)
}

pub(crate) fn metadata_db_file() -> Result<PathBuf, Box<dyn Error>> {
    let repo_local = repo_local_file(&MetadataFeed::cran().allpackages_url)?;
    repo_db_file(&repo_local)
}

/// Whether a version first seen on `snapshot`, the ALLPACKAGES `Snapshot`
/// field (`YYYY-MM-DD`), is published on or before `cutoff` (`YYYY-MM-DD`).
/// Versions without a snapshot date are kept.
fn published_by(snapshot: Option<&str>, cutoff: Option<&str>) -> bool {
    let (Some(cutoff), Some(date)) = (cutoff, snapshot) else {
        return true;
    };
    date <= cutoff
}

/// Resolve the repo id(s) for a given `(url, pkg_type)` in the shared database.
fn source_repo_ids(
    conn: &Connection,
    url: &str,
    pkg_type: &str,
) -> Result<Vec<i64>, Box<dyn Error>> {
    let url = url.trim_end_matches('/');
    let mut stmt = conn.prepare("SELECT id FROM repos WHERE url = ?1 AND pkg_type = ?2")?;
    let ids = stmt
        .query_map(params![url, pkg_type], |row| row.get::<_, i64>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(ids)
}

impl PackageVersionLoader for DbSourcePackageLoader {
    fn load_versions(&self, package: &str) -> Result<Vec<Package>, Box<dyn Error>> {
        // The versions of an offline feed that rig has no metadata for yet.
        for (key, source) in &self.offline {
            if let Err(e) = super::offline::resolve_pending(&self.conn, key, source, package) {
                debug!(
                    "Cannot look up the versions of {} in {}: {}",
                    package, key, e
                );
            }
        }
        // Query by name only: this uses the `(name, ...)` index and touches just
        // the handful of rows for this package, whereas adding `repo_id = ?`
        // makes SQLite pick the repo_id index and scan the whole (200k-row)
        // ALLPACKAGES repo. We filter to our repos and dedup by version here.
        // `sha256sum` comes along for the ride: it is the identity of the
        // upstream CRAN tarball, which `rig pkg install` records in the
        // installed package as `RemoteHash`. It is the only source of that hash
        // on a source-only solve, where no binary index is loaded at all.
        // `system_requirements` too: the lockfile records it, so that
        // `rig proj sync` can install the OS packages a Linux install needs.
        //
        // A package may be in several repositories: the solver sees the
        // versions of all of them, and if the same version is in several, the
        // row of the first repository wins.
        struct Row {
            deps_json: String,
            sha256sum: Option<String>,
            download_url: Option<String>,
            system_requirements: Option<String>,
            // Only for a CRAN-like repository, to reinstall a newer build.
            built: Option<String>,
            os_type: Option<String>,
            policy: Option<VersionPolicy>,
            ppm_source: Option<String>,
            repo: RepoId,
            rank: usize,
        }
        let mut best: HashMap<String, Row> = HashMap::new();
        // The `SystemRequirements` of each version, from any repository. A
        // CRAN-like `PACKAGES` file, e.g. CRAN's own, usually does not have
        // them, so a version from there takes them from P3M's metadata.
        let mut sysreqs_any: HashMap<String, String> = HashMap::new();
        // The `OS_type` of a version hidden because of it, if any.
        let mut hidden_os_type: Option<String> = None;
        // The versions hidden because their repository blocks them.
        let mut hidden_blocked: Vec<(String, String)> = vec![];
        let mut stmt = self.conn.prepare_cached(
            "SELECT version, dependencies, sha256sum, repo_id, download_url, \
             system_requirements, built, os_type, policy, snapshot, ppm_source \
             FROM packages WHERE name = ?1",
        )?;
        let rows = stmt.query_map(params![package], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
                row.get::<_, Option<String>>(7)?,
                row.get::<_, Option<String>>(8)?,
                row.get::<_, Option<String>>(9)?,
                row.get::<_, Option<String>>(10)?,
            ))
        })?;
        let rows = rows.collect::<Result<Vec<_>, _>>()?;
        // The versions in the history of a Package Manager Git or local repository,
        // by repository. Its `PACKAGES` file is only a fallback for these,
        // even if the history version is hidden, e.g. by `--exclude-newer`.
        let in_history: std::collections::HashSet<(usize, String)> = rows
            .iter()
            .filter_map(|r| match self.repo_index(r.3) {
                Some((idx, false)) => Some((idx, r.0.clone())),
                _ => None,
            })
            .collect();
        for row in rows {
            let (
                ver,
                deps_json,
                sha256sum,
                repo_id,
                download_url,
                sysreqs,
                built,
                os_type,
                policy,
                snapshot,
                ppm_source,
            ) = row;
            let Some((rank, repo)) = self.repo_of(repo_id) else {
                continue; // row from a repo we do not source from
            };
            if let Some(Some(set)) = self.curated.get(rank) {
                if !set.allows(package, &ver) {
                    continue; // not in the curated repository
                }
            }
            if self
                .repo_index(repo_id)
                .is_some_and(|(_, fallback)| fallback)
                && in_history.contains(&(rank, ver.clone()))
            {
                continue; // the history of the repository has this version
            }
            if self
                .os_type
                .is_some_and(|os| !os.allows(os_type.as_deref()))
            {
                hidden_os_type = os_type;
                continue; // does not work on the target OS
            }
            if !published_by(snapshot.as_deref(), self.exclude_newer.as_deref()) {
                continue; // published after the --exclude-newer cutoff
            }
            if let Some(s) = &sysreqs {
                sysreqs_any.entry(ver.clone()).or_insert_with(|| s.clone());
            }
            if !self.filter.allows(package, repo) {
                continue; // pinned to another repo, or an explicit repo
            }
            let policy = policy.and_then(|p| serde_json::from_str::<VersionPolicy>(&p).ok());
            let policy = match RPackageVersion::from_str(&ver) {
                Ok(v) => self.add_api_policy(rank, package, &v, policy),
                Err(_) => policy,
            };
            if let Some(p) = policy.as_ref().filter(|p| p.is_blocked()) {
                hidden_blocked.push((ver.clone(), p.block_reason()));
                continue; // the repository refuses to serve it
            }
            if best.get(&ver).is_some_and(|b| b.rank <= rank) {
                continue;
            }
            best.insert(
                ver,
                Row {
                    deps_json,
                    sha256sum,
                    download_url,
                    system_requirements: sysreqs,
                    built: built.filter(|_| repo.is_cranlike()),
                    os_type,
                    policy,
                    ppm_source,
                    repo: repo.clone(),
                    rank,
                },
            );
        }

        let mut out: Vec<Package> = Vec::with_capacity(best.len());
        for (ver, row) in best {
            let version = RPackageVersion::from_str(&ver)?;
            let deps: PackageDependencies = serde_json::from_str(&row.deps_json)?;
            let mut pkg = Package::from_crandb(package.to_string(), version, deps.dependencies);
            pkg.sha256sum = row.sha256sum;
            let curated = self.curated.get(row.rank).and_then(|c| c.as_ref());
            pkg.download_url = match (row.download_url, self.download_bases.get(row.rank)) {
                // A curated repository serves its versions at its own paths.
                _ if curated.is_some() => curated.and_then(|set| set.source_url(package, &ver)),
                (Some(url), Some((index, files))) => {
                    Some(resolve_download_url(index, &url, files.as_deref()))
                }
                (url, _) => url,
            };
            pkg.built = row
                .built
                .and_then(|b| serde_json::from_str::<DCFBuilt>(&b).ok());
            pkg.system_requirements = row
                .system_requirements
                .or_else(|| sysreqs_any.get(&ver).cloned());
            pkg.os_type = row.os_type;
            pkg.policy = row.policy;
            pkg.ppm_source = row.ppm_source;
            pkg.repository = Some(row.repo);
            out.push(pkg);
        }
        // A version that another repository serves is not hidden.
        let mut blocked: Vec<(RPackageVersion, String)> = vec![];
        for (ver, reason) in hidden_blocked {
            let Ok(v) = RPackageVersion::from_str(&ver) else {
                continue;
            };
            if out.iter().any(|p| p.version == v) || blocked.iter().any(|(b, _)| *b == v) {
                continue;
            }
            blocked.push((v, reason));
        }
        if !blocked.is_empty() {
            blocked.sort_by(|a, b| a.0.cmp(&b.0));
            self.blocked_hidden
                .borrow_mut()
                .insert(package.to_string(), blocked);
        }
        if let (true, Some(os_type)) = (out.is_empty(), hidden_os_type) {
            self.os_type_hidden
                .borrow_mut()
                .insert(package.to_string(), os_type);
        }
        Ok(out)
    }

    fn os_type_hidden(&self, package: &str) -> Option<String> {
        self.os_type_hidden.borrow().get(package).cloned()
    }

    fn blocked_hidden(&self, package: &str) -> Vec<(RPackageVersion, String)> {
        self.blocked_hidden
            .borrow()
            .get(package)
            .cloned()
            .unwrap_or_default()
    }
}

/// One version of a package in a repository, with the repository's policy
/// about it, see [`DbSourcePackageLoader::audit_versions`].
#[derive(Debug, Clone)]
pub struct AuditVersion {
    pub version: RPackageVersion,
    /// The hash of the original source tarball, `RemoteHash` of an
    /// installed package.
    pub sha256sum: Option<String>,
    pub policy: Option<VersionPolicy>,
    /// The day the version was published, `YYYY-MM-DD`, the ALLPACKAGES
    /// `Snapshot` field, if known.
    pub published: Option<String>,
    /// Whether the version is from CRAN, as opposed to e.g. Bioconductor.
    pub from_cran: bool,
}

/// A package version with a policy, see
/// [`DbSourcePackageLoader::policy_versions`].
pub struct PolicyVersion {
    pub package: String,
    pub version: String,
    pub policy: VersionPolicy,
}

impl DbSourcePackageLoader {
    /// Every package version with a policy, i.e. known vulnerabilities or
    /// a block, in the repositories of this loader. For the summary of
    /// `rig audit`.
    pub fn policy_versions(&self) -> Result<Vec<PolicyVersion>, Box<dyn Error>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT name, version, repo_id, policy FROM packages WHERE policy IS NOT NULL",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        // The packages with known vulnerabilities or blocked versions from
        // the PPM API: all their versions are checked below, with the merged
        // policies.
        let keys: Vec<String> = self.vuln_keys.iter().flatten().cloned().collect();
        let mut vuln_pkgs = vulns::cached_packages(&self.conn, &keys).unwrap_or_else(|e| {
            debug!("Cannot read the vulnerabilities: {}", e);
            vec![]
        });
        let keys: Vec<String> = self.block_keys.iter().flatten().cloned().collect();
        if !keys.is_empty() {
            let blocked = blocks::cached_packages(&self.conn, &keys).unwrap_or_else(|e| {
                debug!("Cannot read the blocked versions: {}", e);
                vec![]
            });
            vuln_pkgs.extend(blocked);
            vuln_pkgs.sort();
            vuln_pkgs.dedup();
        }
        let mut out = vec![];
        for row in rows {
            let (name, version, repo_id, policy) = row?;
            if self.repo_of(repo_id).is_none() || vuln_pkgs.contains(&name) {
                continue;
            }
            if let Ok(policy) = serde_json::from_str::<VersionPolicy>(&policy) {
                out.push(PolicyVersion {
                    package: name,
                    version,
                    policy,
                });
            }
        }
        for name in vuln_pkgs {
            for v in self.audit_versions(&name)? {
                if let Some(policy) = v.policy {
                    out.push(PolicyVersion {
                        package: name.clone(),
                        version: v.version.to_string(),
                        policy,
                    });
                }
            }
        }
        Ok(out)
    }

    /// Every version of `package` in the repositories of this loader, from
    /// every repository, with the blocked ones, and without any of the
    /// filters of [`PackageVersionLoader::load_versions`]. For `rig audit`.
    pub fn audit_versions(&self, package: &str) -> Result<Vec<AuditVersion>, Box<dyn Error>> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT version, sha256sum, repo_id, policy, snapshot FROM packages WHERE name = ?1",
        )?;
        let rows = stmt.query_map(params![package], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })?;
        let mut out = vec![];
        for row in rows {
            let (ver, sha256sum, repo_id, policy, snapshot) = row?;
            let Some((idx, repo)) = self.repo_of(repo_id) else {
                continue;
            };
            let from_cran = *repo == RepoId::Cran;
            let Ok(version) = RPackageVersion::from_str(&ver) else {
                continue;
            };
            let policy = policy.and_then(|p| serde_json::from_str(&p).ok());
            let policy = self.add_api_policy(idx, package, &version, policy);
            out.push(AuditVersion {
                version,
                sha256sum,
                policy,
                published: snapshot,
                from_cran,
            });
        }
        out.sort_by(|a, b| a.version.cmp(&b.version));
        Ok(out)
    }
}

/// Whether `package` is archived in the extended feed `feed`, from the
/// cache, see [`archived_package`].
pub fn archived_package_in(
    feed: &MetadataFeed,
    package: &str,
) -> Result<Option<ArchivedPackage>, Box<dyn Error>> {
    let repo_local = repo_local_file(&feed.archived_url)?;
    let repo_db = repo_db_file(&repo_local)?;
    archived_package_in_db(&repo_db, &feed.archived_url, package)
}

/// The names of the packages in `feed`'s ALLPACKAGES history, from the
/// cache, without refreshing it.
pub fn feed_package_names(
    feed: &MetadataFeed,
) -> Result<std::collections::HashSet<String>, Box<dyn Error>> {
    let conn = open_metadata_db()?;
    let repo_ids = source_repo_ids(&conn, &feed.allpackages_url, "source")?;
    let mut out = std::collections::HashSet::new();
    let mut stmt = conn.prepare_cached("SELECT DISTINCT name FROM packages WHERE repo_id = ?1")?;
    for id in repo_ids {
        for name in stmt.query_map(params![id], |row| row.get::<_, String>(0))? {
            out.insert(name?);
        }
    }
    Ok(out)
}

/// One version of a package in the ALLPACKAGES history, with the fields that
/// identify the original CRAN tarball it was built from.
#[derive(Debug, Clone)]
pub struct AllPackagesVersion {
    pub version: RPackageVersion,
    /// The `Id` of the version, for P3M the sha256 of the original CRAN
    /// tarball.
    pub sha256sum: Option<String>,
    /// The date the version first appeared in P3M, `YYYY-MM-DD`, the
    /// ALLPACKAGES `Snapshot` field.
    pub snapshot: Option<String>,
}

impl AllPackagesVersion {
    /// The P3M snapshot date the version was published in, as `YYYY-MM-DD`.
    pub fn snapshot(&self) -> Option<String> {
        self.snapshot.clone()
    }
}

/// Every version of `package` in the ALLPACKAGES history, refreshing the
/// metadata first if the cache is stale.
pub fn allpackages_versions(package: &str) -> Result<Vec<AllPackagesVersion>, Box<dyn Error>> {
    let feed = MetadataFeed::cran();
    ensure_feed_fresh(&feed)?;

    let conn = open_metadata_db()?;
    let repo_ids = source_repo_ids(&conn, &feed.allpackages_url, "source")?;

    // Query by name only, for the same reason as `load_versions()` above: it
    // keeps SQLite on the `(name, ...)` index instead of scanning the whole
    // ALLPACKAGES repo.
    let mut stmt =
        conn.prepare("SELECT version, sha256sum, repo_id, snapshot FROM packages WHERE name = ?1")?;
    let rows = stmt.query_map(params![package], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, Option<String>>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?;

    let mut out: Vec<AllPackagesVersion> = vec![];
    for row in rows {
        let (ver, sha256sum, repo_id, snapshot) = row?;
        if !repo_ids.contains(&repo_id) {
            continue; // row from a repo we do not source from
        }
        out.push(AllPackagesVersion {
            version: RPackageVersion::from_str(&ver)?,
            sha256sum,
            snapshot,
        });
    }

    Ok(out)
}

/// Every package of `repos`, at its latest version, from the shared metadata
/// database, refreshing the metadata first if the cache is stale.
///
/// ALLPACKAGES keeps the full history of every version ever published,
/// archived or not, so packages a feed has archived are omitted by cross
/// referencing its ARCHIVEDPACKAGES, unless `include_archived` is set. A
/// package archived in one feed is still listed if it is alive in another
/// repository. The `PACKAGES` index of a CRAN-like repository only lists its
/// current packages. A package in several repositories is listed at its
/// highest version, and on a tie with the version of the first repository.
pub fn all_available_packages(
    repos: &[PkgRepo],
    include_archived: bool,
    os_type: Option<OsType>,
) -> Result<Vec<Package>, Box<dyn Error>> {
    let repos = ensure_repos_fresh(repos)?;
    let conn = open_metadata_db()?;

    let mut best: HashMap<String, (RPackageVersion, String, RepoId)> = HashMap::new();
    for repo in &repos {
        let curated = curated_set_of(repo);
        let feed_best =
            feed_latest_packages(&conn, &source_index_key(repo), os_type, curated.as_deref())?;
        let archived = match repo {
            // The archived packages of a curated repository are the ones
            // that it does not have currently.
            PkgRepo::Extended(feed) if !include_archived && curated.is_none() => {
                feed_archived_names(&conn, &feed.archived_url)?
            }
            _ => std::collections::HashSet::new(),
        };
        for (name, (version, deps_json)) in feed_best {
            if archived.contains(&name) {
                continue;
            }
            if !include_archived && curated.as_ref().is_some_and(|c| !c.is_current(&name)) {
                continue;
            }
            let better = match best.get(&name) {
                None => true,
                Some((v, _, _)) => version > *v,
            };
            if better {
                best.insert(name, (version, deps_json, repo.repo_id()));
            }
        }
    }

    let mut out = Vec::with_capacity(best.len());
    for (name, (version, deps_json, repo)) in best {
        let deps: PackageDependencies = serde_json::from_str(&deps_json)?;
        let mut pkg = Package::from_crandb(name, version, deps.dependencies);
        pkg.repository = Some(repo);
        out.push(pkg);
    }
    Ok(out)
}

/// `name -> (latest version, dependencies JSON)` of the ALLPACKAGES feed at
/// `url`, of the versions that work on `os_type`, if given, and that are in
/// the curated repository `curated`, if given.
fn feed_latest_packages(
    conn: &Connection,
    url: &str,
    os_type: Option<OsType>,
    curated: Option<&CuratedSet>,
) -> Result<HashMap<String, (RPackageVersion, String)>, Box<dyn Error>> {
    let repo_ids = source_repo_ids(conn, url, "source")?;
    let mut best: HashMap<String, (RPackageVersion, String)> = HashMap::new();
    let placeholders = repo_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let sql = format!(
        "SELECT name, version, dependencies, os_type FROM packages WHERE repo_id IN ({})",
        placeholders
    );
    let mut stmt = conn.prepare(&sql)?;
    let sql_params: Vec<&dyn rusqlite::ToSql> = repo_ids
        .iter()
        .map(|id| id as &dyn rusqlite::ToSql)
        .collect();
    let rows = stmt.query_map(sql_params.as_slice(), |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, Option<String>>(3)?,
        ))
    })?;
    for row in rows {
        let (name, ver, deps_json, pkg_os_type) = row?;
        if os_type.is_some_and(|os| !os.allows(pkg_os_type.as_deref())) {
            continue;
        }
        if curated.is_some_and(|c| !c.allows(&name, &ver)) {
            continue;
        }
        let version = RPackageVersion::from_str(&ver)?;
        match best.get(&name) {
            Some((best_version, _)) if *best_version >= version => {}
            _ => {
                best.insert(name, (version, deps_json));
            }
        }
    }
    Ok(best)
}

/// The names of the packages in the ARCHIVEDPACKAGES feed at `url`.
fn feed_archived_names(
    conn: &Connection,
    url: &str,
) -> Result<std::collections::HashSet<String>, Box<dyn Error>> {
    let archived_repo_ids = source_repo_ids(conn, url, "source")?;
    let placeholders = archived_repo_ids
        .iter()
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT DISTINCT name FROM archived_packages WHERE repo_id IN ({})",
        placeholders
    );
    let mut stmt = conn.prepare(&sql)?;
    let sql_params: Vec<&dyn rusqlite::ToSql> = archived_repo_ids
        .iter()
        .map(|id| id as &dyn rusqlite::ToSql)
        .collect();
    let rows = stmt.query_map(sql_params.as_slice(), |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<Result<_, _>>()?)
}

#[derive(Debug, Clone)]
pub struct ArchivedPackage {
    /// The date CRAN archived the package, as `YYYY-MM-DD`.
    pub archived: String,
}

/// Whether CRAN has archived `package`, and if so when.
pub fn archived_package(package: &str) -> Result<Option<ArchivedPackage>, Box<dyn Error>> {
    let feed = MetadataFeed::cran();
    ensure_archived_fresh(&feed)?;

    let repo_local = repo_local_file(&feed.archived_url)?;
    let repo_db = repo_db_file(&repo_local)?;
    archived_package_in_db(&repo_db, &feed.archived_url, package)
}

/// The `archived_packages` row of `package` for the feed at `feed_url`, without
/// refreshing anything.
fn archived_package_in_db(
    db_path: &PathBuf,
    feed_url: &str,
    package: &str,
) -> Result<Option<ArchivedPackage>, Box<dyn Error>> {
    let conn = open_db(db_path)?;
    let repo_ids = source_repo_ids(&conn, feed_url, "source")?;

    let mut stmt =
        conn.prepare("SELECT archived, repo_id FROM archived_packages WHERE name = ?1")?;
    let rows = stmt.query_map(params![package], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
    })?;

    for row in rows {
        let (archived, repo_id) = row?;
        if !repo_ids.contains(&repo_id) {
            continue; // row from a feed we do not use
        }
        return Ok(Some(ArchivedPackage { archived }));
    }

    Ok(None)
}

/// Which metadata feed is being cached, i.e. how a freshly downloaded file is
/// stored and which table holds its rows.
#[derive(Clone, Copy, PartialEq)]
enum Feed {
    /// A cranlike `PACKAGES` / `ALLPACKAGES` file, stored in the `packages`
    /// table.
    Cranlike,
    /// The `ARCHIVEDPACKAGES` file, stored in the `archived_packages` table.
    Archived,
}

/// Whether the metadata file at `url` only ever grows at its end, so that a
/// refresh may fetch only the new records, see [`try_trailing_refresh`].
/// This holds for the default P3M feeds of CRAN and Bioconductor, which are
/// histories. Other feeds, e.g. the own metadata of a PPM repository, may
/// change old records, e.g. to block a version, so they are always
/// downloaded in full.
fn is_append_only(url: &str) -> bool {
    let cran = MetadataFeed::cran();
    url == cran.allpackages_url
        || url == cran.archived_url
        || url.starts_with(&format!(
            "{}/",
            MetadataFeed::bioc_metadata_url().trim_end_matches("/%v")
        ))
}

/// Outcome of ensuring a cranlike metadata file is present and fresh in the DB.
enum CacheState {
    /// The metadata was (re)downloaded, parsed and stored.
    FreshlyParsed,
    /// The database already holds a fresh copy; nothing was parsed.
    Cached,
}

/// Number of trailing bytes of previously-parsed text kept as a fingerprint,
/// to detect the origin rewriting a feed rather than only appending to it.
const TAIL_WINDOW: usize = 512;

fn tail_window_len(parsed_len: i64) -> usize {
    (parsed_len.max(0) as usize).min(TAIL_WINDOW)
}

/// The last [`TAIL_WINDOW`] bytes of `data` (or all of it, if shorter).
fn tail_slice(data: &[u8]) -> &[u8] {
    &data[data.len().saturating_sub(TAIL_WINDOW)..]
}

fn hash_bytes(data: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(data);
    format!("{:x}", hasher.finalize())
}

/// How much of a feed has already been parsed and stored, if any:
/// `(parsed_len, tail_hash)`, as recorded by the last successful parse.
fn get_repo_progress(db_path: &PathBuf, repo_url: &str, pkg_type: &str) -> Option<(i64, String)> {
    let conn = open_db(db_path).ok()?;
    let repo_url = repo_url.trim_end_matches('/');
    conn.query_row(
        "SELECT parsed_len, tail_hash FROM repos
         WHERE url = ?1 AND pkg_type = ?2 AND parsed_len IS NOT NULL AND tail_hash IS NOT NULL",
        params![repo_url, pkg_type],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    )
    .ok()
}

fn touch_repo_last_updated(
    db_path: &PathBuf,
    repo_url: &str,
    pkg_type: &str,
) -> Result<(), Box<dyn Error>> {
    let conn = open_db(db_path)?;
    let repo_url = repo_url.trim_end_matches('/');
    conn.execute(
        "UPDATE repos SET last_updated = CURRENT_TIMESTAMP WHERE url = ?1 AND pkg_type = ?2",
        params![repo_url, pkg_type],
    )?;
    Ok(())
}

/// Parse `packages` and store them, dispatching to the feed's table.
#[allow(clippy::too_many_arguments)]
fn store_packages(
    packages: &[Package],
    repo_db: &PathBuf,
    repo_url_key: &str,
    r_version: Option<&str>,
    pkg_type: &str,
    path: &str,
    feed: Feed,
    etag: Option<&str>,
    replace: bool,
    progress: Option<(i64, &str)>,
) -> Result<(), Box<dyn Error>> {
    match feed {
        Feed::Cranlike => save_packages_to_db(
            packages,
            repo_db,
            repo_url_key,
            r_version,
            pkg_type,
            path,
            etag,
            replace,
            progress,
        ),
        Feed::Archived => save_archived_to_db(
            packages,
            repo_db,
            repo_url_key,
            pkg_type,
            path,
            etag,
            replace,
            progress,
        ),
    }
}

/// Outcome of a trailing-only refresh attempt. See [`try_trailing_refresh`].
enum TrailingOutcome {
    /// The feed has not grown since `parsed_len`; nothing to parse.
    Unchanged,
    /// The tail overlap matched: the feed only grew by appending. Holds the
    /// overlap plus the genuinely new bytes, exactly as fetched.
    Appended(Vec<u8>),
    /// The server returned the whole plain-text body (it ignored `Range`).
    Full(Vec<u8>),
}

/// Try to refresh a feed by fetching only what was appended after
/// `parsed_len`, verifying the origin didn't rewrite anything at or before
/// that point (see the `tail_hash` fingerprint in the plan/schema).
///
/// Returns `Err` on any transport failure, or when the tail fingerprint does
/// not match — i.e. whenever the caller should fall back to a full download.
fn try_trailing_refresh(
    plain_url: &str,
    parsed_len: i64,
    tail_hash: &str,
) -> Result<TrailingOutcome, Box<dyn Error>> {
    let window_len = tail_window_len(parsed_len);
    let from = parsed_len as u64 - window_len as u64;

    match fetch_range_suffix_(plain_url, from, None)? {
        RangeFetch::OutOfRange => Ok(TrailingOutcome::Unchanged),
        RangeFetch::Full(bytes) => Ok(TrailingOutcome::Full(bytes)),
        RangeFetch::Partial(data) => {
            if data.len() < window_len || hash_bytes(&data[..window_len]) != tail_hash {
                bail!(
                    "Metadata at {} was rewritten, not just appended to",
                    plain_url
                );
            }
            Ok(TrailingOutcome::Appended(data))
        }
    }
}

/// The full-download path: (re)download `candidate_urls[0]` (or a fallback),
/// parse it, and store it, replacing whatever was there before.
///
/// `use_etag`: whether to send the repo's stored etag (a 304 then means
/// "already cached, nothing to do"). Set to `false` to force a full response
/// when recovering from a database that lost its rows despite a fresh-looking
/// cached download — in that case a failed download is a hard error, not a
/// cache hit.
#[allow(clippy::too_many_arguments)]
fn force_full_download(
    candidate_urls: &[&str],
    repo_local: &PathBuf,
    repo_db: &PathBuf,
    repo_url_key: &str,
    r_version: Option<&str>,
    pkg_type: &str,
    path: &str,
    feed: Feed,
    use_etag: bool,
) -> Result<CacheState, Box<dyn Error>> {
    create_parent_dir_if_needed(repo_local)?;
    debug!(
        "Checking for repo metadata updates from {}",
        candidate_urls[0]
    );

    let existing_etag = if use_etag {
        get_repo_etag(repo_db, repo_url_key, pkg_type).ok()
    } else {
        // Drop the stale download file so it is not treated as cached.
        let _ = std::fs::remove_file(repo_local);
        None
    };

    // No age check of the download file: the database records how fresh
    // the metadata is, and the file is deleted once its rows are stored. A
    // file that is still there was left by a run that was interrupted
    // before storing it, so it is not a cache hit. Only the etag is.
    let (dl_status, new_etag) = download_first_available_(
        candidate_urls,
        repo_local,
        Some(std::time::Duration::ZERO),
        None,
        existing_etag.as_deref(),
    )?;

    if !dl_status {
        if use_etag {
            return Ok(CacheState::Cached);
        }
        bail!(
            "Failed to refresh package metadata from {}, database is corrupt?",
            candidate_urls[0]
        );
    }

    parse_store_and_cleanup(
        repo_local,
        repo_db,
        repo_url_key,
        r_version,
        pkg_type,
        path,
        new_etag.as_deref(),
        feed,
    )?;
    Ok(CacheState::FreshlyParsed)
}

/// Ensure a cranlike metadata file is present and fresh in the SQLite database,
/// downloading and parsing it if the 24h / etag cache is stale. Does **not**
/// load the stored rows back into memory when the cache is already fresh, so
/// callers that query the database lazily avoid materializing everything.
///
/// For feeds that only ever grow by appending (ALLPACKAGES, ARCHIVEDPACKAGES),
/// a stale cache first tries a trailing-only refresh — fetching just the bytes
/// appended since the last parse from the plain-text mirror of `candidate_urls
/// [0]` (its `.zst` counterpart can't be range-fetched: zstd is a single
/// compressed frame) — before falling back to a full re-download.
#[allow(clippy::too_many_arguments)]
fn ensure_packages_cached(
    candidate_urls: &[&str],
    cache_key: &str,
    repo_url_key: &str,
    pkg_type: &str,
    r_version: Option<&str>,
    path: &str,
    feed: Feed,
    display_name: &str,
) -> Result<CacheState, Box<dyn Error>> {
    // Use a temporary file for downloads (will be deleted after parsing)
    let repo_local = repo_local_file(cache_key)?;
    let repo_db = repo_db_file(&repo_local)?;

    // Ensure database schema exists early
    ensure_db_schema(&repo_db)?;

    if is_repo_cache_recent(&repo_db, repo_url_key, pkg_type).unwrap_or(false)
        && is_feed_stored(&repo_db, repo_url_key, pkg_type, feed)?
    {
        debug!("Repo metadata is up to date (cached)");
        return Ok(CacheState::Cached);
    }

    // The metadata is stale. Another process may be updating it already, in
    // which case it is fresh once we get the lock, so check again.
    let _lock = lock_metadata_update(cache_key, display_name)?;
    let should_download = match is_repo_cache_recent(&repo_db, repo_url_key, pkg_type) {
        Ok(is_recent) => {
            if is_recent {
                debug!("Database cache is recent, skipping download");
            }
            !is_recent
        }
        Err(_) => {
            // No database entry, need to download
            debug!("No database cache found, will download");
            true
        }
    };

    if !should_download {
        debug!("Repo metadata is up to date (cached)");
        // The database should hold the rows. It may not if a previous run
        // downloaded the metadata but was interrupted (or aborted) before
        // storing it: the cached download file then looks fresh while the
        // database is empty. Recover by forcing a fresh download rather than
        // dead-ending on a "database is corrupt" error.
        if is_feed_stored(&repo_db, repo_url_key, pkg_type, feed)? {
            return Ok(CacheState::Cached);
        }
        debug!("Cached metadata missing from database, forcing a fresh download");
        announce_update(display_name);
        return force_full_download(
            candidate_urls,
            &repo_local,
            &repo_db,
            repo_url_key,
            r_version,
            pkg_type,
            path,
            feed,
            false,
        );
    }

    announce_update(display_name);
    let progress = get_repo_progress(&repo_db, repo_url_key, pkg_type)
        .filter(|_| is_append_only(candidate_urls[0]));
    if let Some((parsed_len, tail_hash)) = progress {
        let plain_url = candidate_urls[0].trim_end_matches(".zst");
        match try_trailing_refresh(plain_url, parsed_len, &tail_hash) {
            Ok(TrailingOutcome::Unchanged) => {
                touch_repo_last_updated(&repo_db, repo_url_key, pkg_type)?;
                return Ok(CacheState::Cached);
            }
            Ok(TrailingOutcome::Appended(data)) => {
                let window_len = tail_window_len(parsed_len);
                let new_suffix = &data[window_len..];
                let packages = parse_dcf_bytes(new_suffix)?;
                let new_parsed_len = parsed_len + new_suffix.len() as i64;
                let new_tail_hash = hash_bytes(tail_slice(&data));
                debug!(
                    "Appended {} new package record(s) from {}",
                    packages.len(),
                    plain_url
                );
                store_packages(
                    &packages,
                    &repo_db,
                    repo_url_key,
                    r_version,
                    pkg_type,
                    path,
                    feed,
                    None,
                    false,
                    Some((new_parsed_len, &new_tail_hash)),
                )?;
                return Ok(CacheState::FreshlyParsed);
            }
            Ok(TrailingOutcome::Full(data)) => {
                check_feed_version(&data, plain_url)?;
                let packages = parse_dcf_bytes(&data)?;
                let new_tail_hash = hash_bytes(tail_slice(&data));
                store_packages(
                    &packages,
                    &repo_db,
                    repo_url_key,
                    r_version,
                    pkg_type,
                    path,
                    feed,
                    None,
                    true,
                    Some((data.len() as i64, &new_tail_hash)),
                )?;
                return Ok(CacheState::FreshlyParsed);
            }
            Err(e) => {
                // Hidden: the full download below gives the same result.
                debug!(
                    "Trailing refresh of {} failed, falling back to a full download: {}",
                    plain_url, e
                );
            }
        }
    }

    force_full_download(
        candidate_urls,
        &repo_local,
        &repo_db,
        repo_url_key,
        r_version,
        pkg_type,
        path,
        feed,
        true,
    )
}

/// Whether the database holds the metadata of the given repo.
fn is_feed_stored(
    db_path: &PathBuf,
    repo_url: &str,
    pkg_type: &str,
    feed: Feed,
) -> Result<bool, Box<dyn Error>> {
    Ok(repo_has_packages(db_path, repo_url, pkg_type, feed)?
        || get_repo_progress(db_path, repo_url, pkg_type).is_some())
}

/// Whether the database holds at least one row for the given repo, in the table
/// the feed stores its rows in.
fn repo_has_packages(
    db_path: &PathBuf,
    repo_url: &str,
    pkg_type: &str,
    feed: Feed,
) -> Result<bool, Box<dyn Error>> {
    let conn = open_db(db_path)?;
    let repo_url = repo_url.trim_end_matches('/');
    let query = match feed {
        Feed::Cranlike => {
            "SELECT COUNT(*) FROM packages p
             JOIN repos r ON p.repo_id = r.id
             WHERE r.url = ?1 AND r.pkg_type = ?2"
        }
        Feed::Archived => {
            "SELECT COUNT(*) FROM archived_packages p
             JOIN repos r ON p.repo_id = r.id
             WHERE r.url = ?1 AND r.pkg_type = ?2"
        }
    };
    let count: i64 = conn.query_row(query, params![repo_url, pkg_type], |row| row.get(0))?;
    Ok(count > 0)
}

/// Fail unless `data`, a whole ALLPACKAGES or ARCHIVEDPACKAGES file from
/// `url`, starts with a format version rig reads. The DCF parser skips
/// comment lines, so the version comment has to be checked on its own. A
/// trailing-only refresh does not see the start of the file, and does not
/// need to: the file was checked when it was first downloaded, and a new
/// major version is served under a new URL.
fn check_feed_version(data: &[u8], url: &str) -> Result<(), Box<dyn Error>> {
    crate::repos::format_version::check(
        crate::repos::format_version::FormatVersion::from_first_line(data),
        url,
    )
}

/// Parse a freshly downloaded metadata file, store it in the database, delete
/// the temporary download, and return the parsed packages.
///
/// [`Feed::Archived`] stores its rows in the `archived_packages` table and
/// returns an empty vector: those rows are only ever queried per package.
#[allow(clippy::too_many_arguments)]
fn parse_store_and_cleanup(
    repo_local: &PathBuf,
    repo_db: &PathBuf,
    repo_url_key: &str,
    r_version: Option<&str>,
    pkg_type: &str,
    path: &str,
    etag: Option<&str>,
    feed: Feed,
) -> Result<Vec<Package>, Box<dyn Error>> {
    debug!("Downloaded new repo metadata to {}", repo_local.display());
    // Parse DCF/RDS file and save to database
    let (packages, data) = parse_packages(repo_local)?;
    if let Err(e) = check_feed_version(&data, repo_url_key) {
        let _ = std::fs::remove_file(repo_local);
        return Err(e);
    }
    let tail_hash = hash_bytes(tail_slice(&data));

    // Save to database with the etag from the download, recording how much of
    // the (decompressed) feed has now been parsed, for a trailing-only
    // refresh next time.
    store_packages(
        &packages,
        repo_db,
        repo_url_key,
        r_version,
        pkg_type,
        path,
        feed,
        etag,
        true,
        Some((data.len() as i64, &tail_hash)),
    )?;

    // Delete the temporary data file after saving to database
    if let Err(e) = std::fs::remove_file(repo_local) {
        // Hidden: a leftover file is harmless, it is not used as a cache.
        debug!(
            "Could not delete temporary file {}: {}",
            repo_local.display(),
            e
        );
    }

    debug!("Saved {} packages to database cache", packages.len());
    match feed {
        Feed::Cranlike => Ok(packages),
        Feed::Archived => Ok(vec![]),
    }
}

fn parse_packages(dcf_path: &PathBuf) -> Result<(Vec<Package>, Vec<u8>), Box<dyn Error>> {
    let mut file = File::open(dcf_path)?;

    // Peek at first 6 bytes to check for compression magic numbers
    // gzip: 0x1f, 0x8b (2 bytes)
    // xz: 0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00 (6 bytes: 0xFD, '7', 'z', 'X', 'Z', 0x00)
    // zstd: 0x28, 0xB5, 0x2F, 0xFD (4 bytes)
    let mut magic = [0u8; 6];
    let bytes_read = file.read(&mut magic)?;

    // Rewind to start
    file.seek(SeekFrom::Start(0))?;

    debug!("Parsing repo metadata from {}", dcf_path.display());

    // Decompress if needed and read into memory to check format
    let data: Vec<u8> = if bytes_read >= 2 && magic[0..2] == [0x1f, 0x8b] {
        // Gzip compressed
        let mut decoder = GzDecoder::new(file);
        let mut data = Vec::new();
        decoder.read_to_end(&mut data)?;
        data
    } else if bytes_read >= 6 && magic == [0xFD, 0x37, 0x7A, 0x58, 0x5A, 0x00] {
        // XZ compressed
        let mut decoder = XzDecoder::new(file);
        let mut data = Vec::new();
        decoder.read_to_end(&mut data)?;
        data
    } else if bytes_read >= 4 && magic[0..4] == [0x28, 0xB5, 0x2F, 0xFD] {
        // Zstandard compressed (e.g. ALLPACKAGES.zst)
        let mut decoder = ZstdDecoder::new(file)?;
        let mut data = Vec::new();
        decoder.read_to_end(&mut data)?;
        data
    } else {
        // Uncompressed - read entire file
        let mut data = Vec::new();
        file.read_to_end(&mut data)?;
        data
    };

    // Check if decompressed data is RDS format
    // RDS files start with: 0x58 0x00 (X), 0x41 0x00 (A), or 0x42 0x00 (B)
    if data.len() >= 2 {
        // X (0x58), A (0x41) or B (0x42) format, each followed by 0x00
        let is_rds = (data[0] == 0x58 || data[0] == 0x41 || data[0] == 0x42) && data[1] == 0x00;

        if is_rds {
            debug!("Detected RDS format, parsing as RDS");
            let robj = read_rds(&data)?;
            let packages = parse_packages_from_rds_object(robj)
                .context("Failed to parse PACKAGES.rds file")?;
            return Ok((packages, data));
        }
    }

    let packages = parse_dcf_bytes(&data)?;
    Ok((packages, data))
}

/// Parse `data` as a standalone DCF paragraph stream (no decompression, no
/// RDS detection — for feeds known to be plain DCF text, such as a
/// trailing-only refresh's fetched suffix).
pub(crate) fn parse_dcf_bytes(data: &[u8]) -> Result<Vec<Package>, Box<dyn Error>> {
    debug!("Parsing as DCF format");
    let desc = parse_dcf_reader(data)?;
    debug!("Parsed {} packages from repo metadata", desc.len());

    let mut packages: Vec<Package> = vec![];

    // Historical metadata (e.g. ALLPACKAGES) contains a handful of very old
    // packages with malformed dependency fields (stray URLs, junk version
    // constraints, ...). Skip those individual paragraphs with a warning
    // rather than aborting the whole file.
    let mut skipped = 0usize;
    for pkg in desc.iter() {
        match Package::from_dcf_paragraph(pkg) {
            Ok(p) => packages.push(p),
            Err(e) => {
                skipped += 1;
                let ident = pkg
                    .get("Package")
                    .map(|name| match pkg.get("Version") {
                        Some(ver) => format!("{} {}", name, ver),
                        None => name.to_string(),
                    })
                    .unwrap_or_else(|| "<unknown package>".to_string());
                debug!("Skipping unparseable package metadata for {}: {}", ident, e);
            }
        }
    }
    if skipped > 0 {
        // Hidden: expected for some repositories, and not actionable.
        debug!("Skipped {} package(s) with unparseable metadata", skipped);
    }

    Ok(packages)
}

fn parse_packages_from_rds_object(robj: RObject) -> Result<Vec<Package>, Box<dyn Error>> {
    let (data, attr) = match robj {
        WithAttributes { object, attributes } => (object, attributes),
        _ => {
            bail!("Expected R object with attributes when reading PACKAGES.rds.")
        }
    };

    let data = match *data {
        Character(vd) => {
            if let VectorData::Owned(v) = vd {
                v
            } else {
                bail!("Expected data to be owned character vector in PACKAGES.rds.");
            }
        }
        _ => {
            bail!("Expected data to be a character vector in PACKAGES.rds.");
        }
    };

    let dim = attr
        .get("dim")
        .ok_or("Missing 'dim' attribute in PACKAGES.rds")?;
    let dim = match dim {
        Integer(vd) => {
            if let VectorData::Owned(v) = vd {
                if let [nrow, ncol] = &v[..] {
                    (*nrow as usize, *ncol as usize)
                } else {
                    bail!("Expected 'dim' to have length 2 in PACKAGES.rds.");
                }
            } else {
                bail!("Expected 'dim' to be owned integer vector in PACKAGES.rds.");
            }
        }
        _ => {
            bail!("Expected 'dim' to be an integer vector in PACKAGES.rds.");
        }
    };
    let dimnames = attr
        .get("dimnames")
        .ok_or("Missing 'dimnames' attribute in PACKAGES.rds")?;
    let names = match dimnames {
        RObject::List(dn) => {
            if dn.len() != 2 {
                bail!("Expected 'dimnames' to have length 2 in PACKAGES.rds.");
            }
            if let Character(vd) = &dn[1] {
                if let VectorData::Owned(v) = vd {
                    v
                } else {
                    bail!("Expected 'dimnames' second element to be owned character vector in PACKAGES.rds.");
                }
            } else {
                bail!("Expected 'dimnames' second element to be character vector in PACKAGES.rds.");
            }
        }
        _ => {
            bail!("Expected 'dimnames' to be a list in PACKAGES.rds.");
        }
    };
    let mut col_idx = HashMap::new();
    for (idx, nm) in names.iter().enumerate() {
        col_idx.insert(nm.clone(), idx);
    }
    let selected_col_names = vec![
        "Package",
        "Version",
        "Depends",
        "Imports",
        "Suggests",
        "Enhances",
        "LinkingTo",
        "File",
        "Path",
        "DownloadURL",
        "Built",
        "License",
        "Platform",
        "Arch",
        "GraphicsAPIVersion",
        "InternalsID",
        "Filesize",
        "SHA256Original",
        "SystemRequirements",
        "OS_type",
    ];
    let mut cols: HashMap<&str, Vec<Arc<str>>> = HashMap::new();
    let nacol: Vec<Arc<str>> = vec!["NA".into(); dim.0];
    for nm in selected_col_names.iter() {
        let idx = col_idx.get(*nm);
        let col = match idx {
            Some(i) => {
                let start = i * dim.0;
                let end = start + dim.0;
                data[start..end].to_vec()
            }
            None => nacol.clone(),
        };
        cols.insert(*nm, col);
    }

    fn na_to_none(s: &str) -> Option<String> {
        if s == "NA" {
            None
        } else {
            Some(s.to_string())
        }
    }

    let mut packages: Vec<Package> = vec![];
    for i in 0..dim.0 {
        let mut dependencies = PackageDependencies::new();
        for dep_type in RDepType::all() {
            let dep_type_str = dep_type.to_string();
            let dep_str = cols.get(dep_type_str.as_str()).unwrap()[i].clone();
            if dep_str != "NA".into() {
                dependencies.append(&mut PackageDependencies::from_str(&dep_str, &dep_type_str)?);
            }
        }
        let name = cols.get("Package").unwrap()[i].clone();
        let version = RPackageVersion::from_str(&cols.get("Version").unwrap()[i])?;
        let file = cols.get("File").unwrap()[i].clone();
        let path = cols.get("Path").unwrap()[i].clone();
        let download_url = cols.get("DownloadURL").unwrap()[i].clone();
        let built = cols.get("Built").unwrap()[i].clone();
        let license = cols.get("License").unwrap()[i].clone();
        let platform = cols.get("Platform").unwrap()[i].clone();
        let arch = cols.get("Arch").unwrap()[i].clone();
        let graphics_api_version = cols.get("GraphicsAPIVersion").unwrap()[i].clone();
        let internals_id = cols.get("InternalsID").unwrap()[i].clone();
        let filesize = cols.get("Filesize").unwrap()[i].clone();
        let sha256sum = cols.get("SHA256Original").unwrap()[i].clone();
        let system_requirements = cols.get("SystemRequirements").unwrap()[i].clone();
        let os_type = cols.get("OS_type").unwrap()[i].clone();

        let pkg = Package {
            name: name.to_string(),
            version,
            dependencies,
            file: na_to_none(&file),
            path: na_to_none(&path),
            download_url: na_to_none(&download_url),
            built: na_to_none(&built)
                .map(|b| DCFBuilt::from_str(&b))
                .transpose()?,
            license: na_to_none(&license),
            platform: na_to_none(&platform),
            arch: na_to_none(&arch),
            graphics_api_version: na_to_none(&graphics_api_version),
            internals_id: na_to_none(&internals_id),
            filesize: na_to_none(&filesize).and_then(|s| s.parse::<u64>().ok()),
            sha256sum: na_to_none(&sha256sum),
            // Only the extended metadata DCF feeds have these, no RDS repo
            // does.
            snapshot: None,
            archived: None,
            repository: None,
            system_requirements: normalize_system_requirements(&system_requirements),
            os_type: normalize_os_type(&os_type),
            // Only a repository's extended metadata has these.
            policy: None,
            ppm_source: None,
        };
        packages.push(pkg);
    }

    Ok(packages)
}

pub fn parse_packages_from_rds(rds_path: &PathBuf) -> Result<Vec<Package>, Box<dyn Error>> {
    let robj = read_rds_file(rds_path)?;
    parse_packages_from_rds_object(robj)
        .with_context(|| format!("Failed to parse {}", rds_path.display()))
}

pub(crate) fn ensure_db_schema(db_path: &PathBuf) -> Result<(), Box<dyn Error>> {
    let conn = open_db(db_path)?;

    // Create repos table
    conn.execute(
        "CREATE TABLE IF NOT EXISTS repos (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            url TEXT NOT NULL,
            pkg_type TEXT NOT NULL,
            r_version TEXT,
            path TEXT NOT NULL,
            etag TEXT,
            last_updated TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
            parsed_len INTEGER,
            tail_hash TEXT
        )",
        [],
    )?;

    // Databases created before trailing-only refreshes lack these columns.
    for stmt in [
        "ALTER TABLE repos ADD COLUMN parsed_len INTEGER",
        "ALTER TABLE repos ADD COLUMN tail_hash TEXT",
    ] {
        if let Err(e) = conn.execute(stmt, []) {
            if !e.to_string().contains("duplicate column") {
                return Err(e.into());
            }
        }
    }

    conn.execute(
        "CREATE TABLE IF NOT EXISTS packages (
            name TEXT NOT NULL,
            version TEXT NOT NULL,
            dependencies TEXT NOT NULL,
            download_url TEXT,
            file TEXT,
            path TEXT,
            built TEXT,
            license TEXT,
            platform TEXT,
            arch TEXT,
            graphics_api_version TEXT,
            internals_id TEXT,
            filesize INTEGER,
            sha256sum TEXT,
            repo_id INTEGER NOT NULL,
            system_requirements TEXT,
            os_type TEXT,
            policy TEXT,
            snapshot TEXT,
            ppm_source TEXT,
            FOREIGN KEY (repo_id) REFERENCES repos(id)
        )",
        [],
    )?;

    // Databases created before rig stored `SystemRequirements`, `OS_type`,
    // the repository policy fields (`Blocked`, `Vulnerabilities`, etc.,
    // as JSON, see [`crate::repos::policy::VersionPolicy`]), the
    // ALLPACKAGES `Snapshot` field or `PPMSource` lack the column. Their rows have no value for it, so after adding it,
    // forget every repo's cache state: the next lookup then downloads and
    // parses each feed again, in full, instead of a trailing-only refresh
    // that would only fill in the new rows.
    for column in [
        "system_requirements",
        "os_type",
        "policy",
        "snapshot",
        "ppm_source",
    ] {
        match conn.execute(
            &format!("ALTER TABLE packages ADD COLUMN {} TEXT", column),
            [],
        ) {
            Ok(_) => {
                debug!("Added {} column, invalidating cached metadata", column);
                conn.execute(
                    "UPDATE repos SET etag = NULL, parsed_len = NULL, tail_hash = NULL,
                     last_updated = '1970-01-01 00:00:00'",
                    [],
                )?;
            }
            Err(e) => {
                if !e.to_string().contains("duplicate column") {
                    return Err(e.into());
                }
            }
        }
    }

    // Create index for fast lookups by name, version, platform, arch
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_packages_lookup
         ON packages (name, version, platform, arch)",
        [],
    )?;

    // Create index for fast lookups by repo_id
    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_packages_repo_id
         ON packages (repo_id)",
        [],
    )?;

    // The packages CRAN has archived (ARCHIVEDPACKAGES), one row per package
    // with the date it was archived.
    conn.execute(
        "CREATE TABLE IF NOT EXISTS archived_packages (
            name TEXT NOT NULL,
            archived TEXT NOT NULL,
            repo_id INTEGER NOT NULL,
            FOREIGN KEY (repo_id) REFERENCES repos(id)
        )",
        [],
    )?;

    conn.execute(
        "CREATE INDEX IF NOT EXISTS idx_archived_packages_name
         ON archived_packages (name)",
        [],
    )?;

    // Whether the `__linux__` URL of a version of a Package Manager Git
    // repository serves a binary, see
    // [`crate::repos::binaries::loader::PpmGitBinaryLoader`].
    conn.execute(
        "CREATE TABLE IF NOT EXISTS ppm_git_linux_binaries (
            url TEXT PRIMARY KEY,
            is_binary INTEGER NOT NULL,
            checked TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP
        )",
        [],
    )?;

    Ok(())
}

/// Get the stored etag for a repository from the database
fn get_repo_etag(
    db_path: &PathBuf,
    repo_url: &str,
    pkg_type: &str,
) -> Result<String, Box<dyn Error>> {
    let conn = open_db(db_path)?;

    // Normalize repo_url by removing trailing slashes
    let repo_url = repo_url.trim_end_matches('/');

    let etag: String = conn.query_row(
        "SELECT etag FROM repos WHERE url = ?1 AND pkg_type = ?2 AND etag IS NOT NULL",
        params![repo_url, pkg_type],
        |row| row.get(0),
    )?;

    Ok(etag)
}

pub(crate) fn is_repo_cache_recent(
    db_path: &PathBuf,
    repo_url: &str,
    pkg_type: &str,
) -> Result<bool, Box<dyn Error>> {
    is_repo_cache_recent_(db_path, repo_url, pkg_type, 24.0)
}

/// Whether the index of `repo_url` was updated in the last `hours`.
fn is_repo_cache_recent_(
    db_path: &PathBuf,
    repo_url: &str,
    pkg_type: &str,
    hours: f64,
) -> Result<bool, Box<dyn Error>> {
    let conn = open_db(db_path)?;

    // Normalize repo_url by removing trailing slashes
    let repo_url = repo_url.trim_end_matches('/');

    // Check if last_updated is within the last `hours` using SQLite's datetime functions
    let is_recent: bool = conn.query_row(
        "SELECT
            CASE
                WHEN (julianday('now') - julianday(last_updated)) * 24 < ?3 THEN 1
                ELSE 0
            END as is_recent
         FROM repos
         WHERE url = ?1 AND pkg_type = ?2",
        params![repo_url, pkg_type, hours],
        |row| row.get(0),
    )?;

    Ok(is_recent)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn save_packages_to_db(
    packages: &[Package],
    db_path: &PathBuf,
    repo_url: &str,
    r_version: Option<&str>,
    pkg_type: &str,
    path: &str,
    etag: Option<&str>,
    replace: bool,
    progress: Option<(i64, &str)>,
) -> Result<(), Box<dyn Error>> {
    let mut conn = open_db(db_path)?;

    // Normalize repo_url by removing trailing slashes
    let repo_url = repo_url.trim_end_matches('/');

    // For source packages, we don't store r_version (use NULL)
    let r_version_to_store = if pkg_type == "source" {
        None
    } else {
        r_version
    };

    // Use a single transaction for all inserts - much faster!
    let tx = conn.transaction()?;

    // Insert or get the repo_id
    tx.execute(
        "INSERT OR IGNORE INTO repos (url, pkg_type, r_version, path, etag) VALUES (?1, ?2, ?3, ?4, ?5)",
        params![repo_url, pkg_type, r_version_to_store, path, etag],
    )?;

    // Update last_updated always; only overwrite etag when we actually have a
    // new one (a trailing-only refresh has no `.zst` etag of its own).
    tx.execute(
        "UPDATE repos SET etag = COALESCE(?1, etag), last_updated = CURRENT_TIMESTAMP
         WHERE url = ?2 AND pkg_type = ?3 AND r_version IS ?4 AND path = ?5",
        params![etag, repo_url, pkg_type, r_version_to_store, path],
    )?;

    let repo_id: i64 = tx.query_row(
        "SELECT id FROM repos WHERE url = ?1 AND pkg_type = ?2 AND r_version IS ?3 AND path = ?4",
        params![repo_url, pkg_type, r_version_to_store, path],
        |row| row.get(0),
    )?;

    // A trailing-only refresh only ever adds rows; a full (re)download
    // replaces everything for this repo.
    if replace {
        tx.execute("DELETE FROM packages WHERE repo_id = ?1", params![repo_id])?;
    }

    insert_packages(&tx, repo_id, packages)?;

    if let Some((parsed_len, tail_hash)) = progress {
        tx.execute(
            "UPDATE repos SET parsed_len = ?1, tail_hash = ?2 WHERE id = ?3",
            params![parsed_len, tail_hash, repo_id],
        )?;
    }

    tx.commit()?;

    Ok(())
}

/// Insert `packages` into the `packages` table, as rows of the index with
/// id `repo_id`.
pub(crate) fn insert_packages(
    conn: &Connection,
    repo_id: i64,
    packages: &[Package],
) -> Result<(), Box<dyn Error>> {
    let mut stmt = conn.prepare(
        "INSERT INTO packages
         (name, version, dependencies, download_url, file, path, built,
          license, platform, arch, graphics_api_version, internals_id, filesize,
          sha256sum, repo_id, system_requirements, os_type, policy, snapshot, ppm_source)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18,
                 ?19, ?20)",
    )?;

    for pkg in packages {
        let deps_json = serde_json::to_string(&pkg.dependencies)?;
        let built_json = pkg
            .built
            .as_ref()
            .and_then(|b| serde_json::to_string(b).ok());
        let policy_json = pkg
            .policy
            .as_ref()
            .and_then(|p| serde_json::to_string(p).ok());

        stmt.execute(params![
            &pkg.name,
            pkg.version.to_string(),
            deps_json,
            &pkg.download_url,
            &pkg.file,
            &pkg.path,
            built_json,
            &pkg.license,
            &pkg.platform,
            &pkg.arch,
            &pkg.graphics_api_version,
            &pkg.internals_id,
            pkg.filesize.and_then(|s| i64::try_from(s).ok()),
            &pkg.sha256sum,
            repo_id,
            &pkg.system_requirements,
            &pkg.os_type,
            policy_json,
            &pkg.snapshot,
            &pkg.ppm_source,
        ])?;
    }
    Ok(())
}

/// Store the ARCHIVEDPACKAGES records in the `archived_packages` table.
#[allow(clippy::too_many_arguments)]
fn save_archived_to_db(
    packages: &[Package],
    db_path: &PathBuf,
    repo_url: &str,
    pkg_type: &str,
    path: &str,
    etag: Option<&str>,
    replace: bool,
    progress: Option<(i64, &str)>,
) -> Result<(), Box<dyn Error>> {
    let mut conn = open_db(db_path)?;
    let repo_url = repo_url.trim_end_matches('/');

    let tx = conn.transaction()?;

    // The repo row is what carries the etag and the `last_updated` timestamp
    // the 24h cache checks, so it is written the same way as for `packages`.
    tx.execute(
        "INSERT OR IGNORE INTO repos (url, pkg_type, r_version, path, etag) VALUES (?1, ?2, NULL, ?3, ?4)",
        params![repo_url, pkg_type, path, etag],
    )?;

    // Update last_updated always; only overwrite etag when we actually have a
    // new one (a trailing-only refresh has no `.zst` etag of its own).
    tx.execute(
        "UPDATE repos SET etag = COALESCE(?1, etag), last_updated = CURRENT_TIMESTAMP
         WHERE url = ?2 AND pkg_type = ?3 AND r_version IS NULL AND path = ?4",
        params![etag, repo_url, pkg_type, path],
    )?;

    let repo_id: i64 = tx.query_row(
        "SELECT id FROM repos WHERE url = ?1 AND pkg_type = ?2 AND r_version IS NULL AND path = ?3",
        params![repo_url, pkg_type, path],
        |row| row.get(0),
    )?;

    // A trailing-only refresh only ever adds rows; a full (re)download
    // replaces everything for this repo.
    if replace {
        tx.execute(
            "DELETE FROM archived_packages WHERE repo_id = ?1",
            params![repo_id],
        )?;
    }

    let mut stmt = tx.prepare(
        "INSERT INTO archived_packages (name, archived, repo_id)
         VALUES (?1, ?2, ?3)",
    )?;

    let mut stored = 0usize;
    for pkg in packages {
        // Every record of this feed has an `Archived` field; a record without
        // one carries no information we could store.
        let archived = match &pkg.archived {
            Some(archived) => archived,
            None => continue,
        };
        stmt.execute(params![&pkg.name, archived, repo_id])?;
        stored += 1;
    }

    if let Some((parsed_len, tail_hash)) = progress {
        tx.execute(
            "UPDATE repos SET parsed_len = ?1, tail_hash = ?2 WHERE id = ?3",
            params![parsed_len, tail_hash, repo_id],
        )?;
    }

    drop(stmt); // Drop statement before committing
    tx.commit()?;

    debug!("Saved {} archived packages to database cache", stored);
    Ok(())
}

fn repo_db_file(dcf_path: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let parent = dcf_path
        .parent()
        .ok_or("Cannot determine parent directory for database file")?;
    // The version is bumped when the stored data changes, e.g. version 2
    // keeps the download URLs as they are in the metadata.
    let db_path = parent.join("packages-v2.db");
    Ok(db_path)
}

fn repo_local_file(url: &str) -> Result<PathBuf, Box<dyn Error>> {
    let mut cache = get_cache_dir()?;
    let urlhash = "repo-".to_string() + &calculate_hash(url) + ".data";

    cache.push("metadata");
    cache.push(urlhash);

    Ok(cache)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lock_metadata_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("sub").join("repo-x.lock");
        let short = std::time::Duration::from_millis(500);

        // A free lock is taken at once, creating its directory.
        let held = lock_metadata_file(&path, "test", short).unwrap();
        assert!(held.is_some());

        // A held lock times out after about `short`, and returns no lock.
        let start = std::time::Instant::now();
        let waited = lock_metadata_file(&path, "test", short).unwrap();
        assert!(waited.is_none());
        assert!(start.elapsed() >= short);

        // Once released, it can be taken again.
        drop(held);
        assert!(lock_metadata_file(&path, "test", short).unwrap().is_some());
    }

    #[test]
    fn test_lock_metadata_file_removed_while_waiting() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("repo-x.lock");
        let short = std::time::Duration::from_millis(500);

        // A process opened the lock file and waits for it, then the file is
        // deleted (by `rig cache clean --category locks`) and released.
        let stale = open_lock_file(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(!lock_file_is_current(&stale, &path));

        // The lock is taken on a new file at the path, so a later process
        // that opens the path waits for it.
        let held = lock_metadata_file(&path, "test", short).unwrap().unwrap();
        assert!(lock_file_is_current(&held, &path));
        assert!(lock_metadata_file(&path, "test", short).unwrap().is_none());
    }

    #[test]
    fn test_parse_packages_zstd() {
        use std::io::Write;

        // A small DCF PACKAGES file with two versions of pkgA (as ALLPACKAGES
        // would carry) plus pkgB.
        let dcf = "\
Package: pkgA
Version: 1.0.0
Imports: pkgB

Package: pkgA
Version: 0.9.0

Package: pkgB
Version: 2.1.0
Depends: R (>= 3.5.0)
";
        let compressed = zstd::stream::encode_all(dcf.as_bytes(), 0).unwrap();
        // Sanity check: the zstd magic bytes parse_packages sniffs for.
        assert_eq!(&compressed[0..4], &[0x28, 0xB5, 0x2F, 0xFD]);

        let mut path = std::env::temp_dir();
        path.push(format!("rig-test-allpackages-{}.zst", std::process::id()));
        File::create(&path).unwrap().write_all(&compressed).unwrap();

        let result = parse_packages(&path);
        let _ = std::fs::remove_file(&path);

        let (packages, _data) = result.expect("parse zstd-compressed PACKAGES");
        assert_eq!(packages.len(), 3);
        let mut vers: Vec<_> = packages
            .iter()
            .filter(|p| p.name == "pkgA")
            .map(|p| p.version.to_string())
            .collect();
        vers.sort();
        assert_eq!(vers, vec!["0.9.0".to_string(), "1.0.0".to_string()]);
    }

    #[test]
    fn test_parse_packages_reads_archived() {
        use std::io::Write;

        // ARCHIVEDPACKAGES has the same shape as ALLPACKAGES, with one extra
        // field: the date CRAN archived the package.
        let dcf = "\
Package: gpclib
Version: 1.5-6
Depends: R (>= 3.0.0), methods
License: GPL-2
Snapshot: 2020-03-02
DownloadURL: https://p3m.dev/cran/2020-03-02/src/contrib/gpclib_1.5-6.tar.gz
Archived: 2020-03-08

Package: pkgB
Version: 2.1.0
";
        let compressed = zstd::stream::encode_all(dcf.as_bytes(), 0).unwrap();
        let mut path = std::env::temp_dir();
        path.push(format!(
            "rig-test-archivedpackages-{}.zst",
            std::process::id()
        ));
        File::create(&path).unwrap().write_all(&compressed).unwrap();

        let result = parse_packages(&path);
        let _ = std::fs::remove_file(&path);

        let (packages, _data) = result.expect("parse zstd-compressed ARCHIVEDPACKAGES");
        let a = packages.iter().find(|p| p.name == "gpclib").unwrap();
        assert_eq!(a.archived.as_deref(), Some("2020-03-08"));
        // A record without the field, as every other repo's records are.
        let b = packages.iter().find(|p| p.name == "pkgB").unwrap();
        assert_eq!(b.archived, None);
    }

    /// A minimal ARCHIVEDPACKAGES record, as `save_archived_to_db` sees it.
    fn archived_record(name: &str, archived: Option<&str>) -> Package {
        let mut pkg = Package::from_crandb(
            name.to_string(),
            RPackageVersion::from_str("1.0.0").unwrap(),
            vec![],
        );
        pkg.archived = archived.map(|a| a.to_string());
        pkg
    }

    #[test]
    fn test_archived_packages_round_trip() {
        let url = "https://example.com/ARCHIVEDPACKAGES.zst";
        let mut db = std::env::temp_dir();
        db.push(format!("rig-test-archived-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        ensure_db_schema(&db).unwrap();

        let packages = vec![
            archived_record("gpclib", Some("2020-03-08")),
            archived_record("zipcode", Some("2018-05-14")),
            // Not from this feed, so there is nothing to record about it.
            archived_record("pkgB", None),
        ];
        save_archived_to_db(
            &packages,
            &db,
            url,
            "source",
            "ARCHIVEDPACKAGES",
            None,
            true,
            None,
        )
        .unwrap();

        let found = archived_package_in_db(&db, url, "gpclib").unwrap();
        assert_eq!(found.map(|a| a.archived), Some("2020-03-08".to_string()));
        assert!(archived_package_in_db(&db, url, "pkgB").unwrap().is_none());
        assert!(archived_package_in_db(&db, url, "nosuch")
            .unwrap()
            .is_none());

        // A refreshed feed replaces the old rows: CRAN un-archives packages,
        // and such a package has to stop being reported as archived.
        save_archived_to_db(
            &[archived_record("gpclib", Some("2020-03-08"))],
            &db,
            url,
            "source",
            "ARCHIVEDPACKAGES",
            None,
            true,
            None,
        )
        .unwrap();
        assert!(archived_package_in_db(&db, url, "gpclib")
            .unwrap()
            .is_some());
        assert!(archived_package_in_db(&db, url, "zipcode")
            .unwrap()
            .is_none());

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn published_by_compares_the_snapshot_date_to_the_cutoff() {
        let snapshot = Some("2020-01-09");
        assert!(published_by(snapshot, None));
        assert!(published_by(snapshot, Some("2020-01-09")));
        assert!(published_by(snapshot, Some("2020-01-10")));
        assert!(!published_by(snapshot, Some("2020-01-08")));
        // No snapshot date to go by: kept.
        assert!(published_by(None, Some("2020-01-08")));
    }

    #[test]
    fn exclude_newer_hides_versions_published_after_the_cutoff() {
        use std::io::Write;

        let url = "https://example.com/ALLPACKAGES.zst";
        // The date in the URL does not matter, only `Snapshot`.
        let dcf = "\
# Format-Version: 1.0

Package: cli
Version: 2.0.0
Snapshot: 2019-12-10
DownloadURL: 2019-12-11/src/contrib/cli_2.0.0.tar.gz

Package: cli
Version: 2.0.1
Snapshot: 2020-01-09
DownloadURL: 2019-12-11/src/contrib/cli_2.0.1.tar.gz
";
        let compressed = zstd::stream::encode_all(dcf.as_bytes(), 0).unwrap();
        let mut path = std::env::temp_dir();
        path.push(format!("rig-test-exclude-newer-{}.zst", std::process::id()));
        File::create(&path).unwrap().write_all(&compressed).unwrap();
        let (packages, _data) = parse_packages(&path).unwrap();
        let _ = std::fs::remove_file(&path);

        let mut db = std::env::temp_dir();
        db.push(format!("rig-test-exclude-newer-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        ensure_db_schema(&db).unwrap();
        save_packages_to_db(
            &packages,
            &db,
            url,
            None,
            "source",
            "ALLPACKAGES",
            None,
            true,
            None,
        )
        .unwrap();

        let loader = |cutoff: Option<&str>| {
            let conn = open_db(&db).unwrap();
            DbSourcePackageLoader::from_conn(conn, &[(url, RepoId::Cran)])
                .with_exclude_newer(cutoff.map(|c| c.to_string()))
        };
        let versions = |cutoff: Option<&str>| {
            let mut vers: Vec<String> = loader(cutoff)
                .load_versions("cli")
                .unwrap()
                .iter()
                .map(|p| p.version.to_string())
                .collect();
            vers.sort();
            vers
        };

        assert_eq!(versions(None), vec!["2.0.0", "2.0.1"]);
        assert_eq!(versions(Some("2020-01-09")), vec!["2.0.0", "2.0.1"]);
        assert_eq!(versions(Some("2020-01-01")), vec!["2.0.0"]);
        assert!(versions(Some("2019-01-01")).is_empty());

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn mixed_repository_history_candidates() {
        let mut db = std::env::temp_dir();
        db.push(format!("rig-test-ppm-mixed-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        ensure_db_schema(&db).unwrap();

        let repo = CranlikeRepo::ppm_mixed(
            "all",
            "http://ppm.test/all/latest",
            "http://ppm.test",
            "all",
        );
        assert!(repo.ppm.as_ref().unwrap().is_mixed());
        assert!(ppm_git_history_key(&PkgRepo::Cranlike(repo.clone())).is_some());
        let save = |key: &str, text: &[u8]| {
            let pkgs = parse_cranlike_packages(text, &repo, "src/contrib", ".tar.gz").unwrap();
            save_packages_to_db(&pkgs, &db, key, None, "source", "test", None, true, None).unwrap();
        };
        // CRAN has `rlang` 1.3.0 and `cli` 3.6.5. The repository has `cli`
        // from Git, `rlang` from CRAN, `uncovr` from Git, and `new`, a CRAN
        // release that the feed does not have yet.
        let cran_key = "http://cran.test/ALLPACKAGES.zst";
        save(
            cran_key,
            b"Package: rlang\nVersion: 1.3.0\n\nPackage: cli\nVersion: 3.6.5\n\n\
              Package: new\nVersion: 1.0\n",
        );
        let packages_key = cranlike_key(&repo, "src/contrib");
        save(
            &packages_key,
            b"Package: cli\nVersion: 3.6.6.9000.1\n\nPackage: rlang\nVersion: 1.3.0\n\n\
              Package: uncovr\nVersion: 0.0.1\n\nPackage: new\nVersion: 1.1\n",
        );

        let conn = open_db(&db).unwrap();
        let mut got: Vec<String> = versions_not_in(&conn, &packages_key, cran_key)
            .unwrap()
            .into_iter()
            .collect();
        got.sort();
        // Only these are asked about in the API, which tells that `new` comes
        // from CRAN.
        assert_eq!(got, vec!["cli", "new", "uncovr"]);
        drop(conn);
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn ppm_git_history_wins_over_packages() {
        let mut db = std::env::temp_dir();
        db.push(format!("rig-test-ppm-git-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        ensure_db_schema(&db).unwrap();

        let repo = CranlikeRepo::ppm_git(
            "git",
            "http://ppm.test/git/latest",
            "http://ppm.test",
            "git",
        );
        let packages_key = cranlike_key(&repo, "src/contrib");
        let history_key = ppm_git_history_key(&PkgRepo::Cranlike(repo.clone())).unwrap();
        let ppm = repo.ppm.clone().unwrap();

        // `PACKAGES` has the current version only, with a `latest` URL.
        let current = parse_cranlike_packages(
            b"Package: pkg\nVersion: 3.0\n",
            &repo,
            "src/contrib",
            ".tar.gz",
        )
        .unwrap();
        save_packages_to_db(
            &current,
            &db,
            &packages_key,
            None,
            "source",
            "src/contrib",
            None,
            true,
            None,
        )
        .unwrap();
        // The history has every version, with snapshot URLs and hashes.
        let rec = |v: &str, tran: i64, date: &str| crate::repos::ppm_git::ApiRecord {
            name: "pkg".to_string(),
            version: v.to_string(),
            tran_create: tran,
            checksum: format!("sha-{}", v),
            occurred: Some(format!("{}T10:00:00Z", date)),
            ..Default::default()
        };
        let history: Vec<Package> = [rec("1.0", 10, "2026-01-01"), rec("3.0", 30, "2026-03-01")]
            .iter()
            .map(|r| r.to_package(&ppm).unwrap())
            .collect();
        save_packages_to_db(
            &history,
            &db,
            &history_key,
            None,
            "source",
            "ppm-git-history",
            None,
            false,
            None,
        )
        .unwrap();

        let loader = |cutoff: Option<&str>| {
            let id = RepoId::Cranlike {
                name: "git".to_string(),
                url: repo.url.clone(),
            };
            let conn = open_db(&db).unwrap();
            let mut l = DbSourcePackageLoader::from_conn(
                conn,
                &[(&history_key, id.clone()), (&packages_key, id)],
            );
            // Both indices are of the same repository, `PACKAGES` is the
            // fallback, as in `new_for_repos`.
            for r in l.repo_ids.iter_mut() {
                if r.1 == 1 {
                    *r = (r.0, 0, true);
                }
            }
            l.with_exclude_newer(cutoff.map(|c| c.to_string()))
        };
        let versions = |cutoff: Option<&str>| {
            let mut out: Vec<(String, Option<String>, Option<String>)> = loader(cutoff)
                .load_versions("pkg")
                .unwrap()
                .into_iter()
                .map(|p| (p.version.to_string(), p.download_url, p.sha256sum))
                .collect();
            out.sort();
            out
        };

        let all = versions(None);
        assert_eq!(all.len(), 2);
        assert_eq!(
            all[1],
            (
                "3.0".to_string(),
                Some("http://ppm.test/git/30/src/contrib/pkg_3.0.tar.gz".to_string()),
                Some("sha-3.0".to_string())
            )
        );
        // The `PACKAGES` row does not bring back a version that the
        // history hides.
        let old = versions(Some("2026-02-01"));
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].0, "1.0");

        let _ = std::fs::remove_file(&db);
    }

    /// Store `dcf` as the ALLPACKAGES feed at `url` in the database `db`.
    fn store_feed(db: &PathBuf, url: &str, dcf: &str) {
        let packages = parse_dcf_bytes(dcf.as_bytes()).unwrap();
        save_packages_to_db(
            &packages,
            db,
            url,
            None,
            "source",
            "ALLPACKAGES",
            None,
            true,
            None,
        )
        .unwrap();
    }

    /// The cache keeps the download URLs as they are in the metadata, and
    /// the loader resolves them against the index, and the files of the P3M
    /// feeds against the configured repository that serves them.
    #[test]
    fn loader_resolves_download_urls() {
        let url = "https://ppm.r-pkg.org/v1/ALLPACKAGES.zst";
        let mut db = std::env::temp_dir();
        db.push(format!("rig-test-download-urls-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        ensure_db_schema(&db).unwrap();
        store_feed(
            &db,
            url,
            "\
Package: a
Version: 1.0
DownloadURL: https://example.com/cran/a_1.0.tar.gz

Package: a
Version: 2.0
DownloadURL: 2026-04-10/src/contrib/a_2.0.tar.gz

Package: a
Version: 3.0
DownloadURL: /other/a_3.0.tar.gz

Package: a
Version: 4.0
",
        );
        let stored: Vec<Option<String>> = open_db(&db)
            .unwrap()
            .prepare("SELECT download_url FROM packages ORDER BY version")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            stored[1].as_deref(),
            Some("2026-04-10/src/contrib/a_2.0.tar.gz")
        );

        let mut loader =
            DbSourcePackageLoader::from_conn(open_db(&db).unwrap(), &[(url, RepoId::Cran)]);
        loader.download_bases[0].1 = Some("http://localhost:4242/cran-mirror".to_string());
        let mut versions: Vec<Package> = loader.load_versions("a").unwrap();
        versions.sort_by(|a, b| a.version.cmp(&b.version));
        let urls: Vec<Option<String>> = versions.iter().map(|p| p.download_url.clone()).collect();
        assert_eq!(
            urls,
            vec![
                Some("https://example.com/cran/a_1.0.tar.gz".to_string()),
                Some(
                    "http://localhost:4242/cran-mirror/2026-04-10/src/contrib/a_2.0.tar.gz"
                        .to_string()
                ),
                Some("https://p3m.dev/other/a_3.0.tar.gz".to_string()),
                None,
            ]
        );
        let _ = std::fs::remove_file(&db);
    }

    /// The feed of a curated repository only has the curated versions, and
    /// they download from the curated repository.
    #[test]
    fn loader_filters_curated_versions() {
        let url = "https://ppm.r-pkg.org/v1/ALLPACKAGES.zst";
        let mut db = std::env::temp_dir();
        db.push(format!("rig-test-curated-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        ensure_db_schema(&db).unwrap();
        store_feed(
            &db,
            url,
            "Package: cli
Version: 3.6.3
DownloadURL: 2024-06-21/src/contrib/cli_3.6.3.tar.gz

Package: cli
Version: 3.6.5
DownloadURL: 2025-04-23/src/contrib/cli_3.6.5.tar.gz

Package: cli
Version: 3.6.6
DownloadURL: 2026-04-10/src/contrib/cli_3.6.6.tar.gz

Package: zoo
Version: 1.8-12
DownloadURL: 2023-04-13/src/contrib/zoo_1.8-12.tar.gz
",
        );
        let mut set = CuratedSet::new("http://localhost:4242/curated-cran", 22);
        let archive = std::collections::BTreeMap::from([(
            "cli".to_string(),
            vec![super::super::offline::ArchivedVersion {
                version: "3.6.5".to_string(),
                published: 0,
            }],
        )]);
        set.add(
            "http://localhost:4242/curated-cran/22/src/contrib",
            b"Package: cli\nVersion: 3.6.6\n",
            &archive,
        )
        .unwrap();
        let loader =
            DbSourcePackageLoader::from_conn(open_db(&db).unwrap(), &[(url, RepoId::Cran)])
                .with_curated(0, set);
        let mut versions = loader.load_versions("cli").unwrap();
        versions.sort_by(|a, b| a.version.cmp(&b.version));
        let got: Vec<(String, Option<String>)> = versions
            .iter()
            .map(|p| (p.version.to_string(), p.download_url.clone()))
            .collect();
        let base = "http://localhost:4242/curated-cran/22/src/contrib";
        assert_eq!(
            got,
            vec![
                (
                    "3.6.5".to_string(),
                    Some(format!("{}/Archive/cli/cli_3.6.5.tar.gz", base))
                ),
                (
                    "3.6.6".to_string(),
                    Some(format!("{}/cli_3.6.6.tar.gz", base))
                ),
            ]
        );
        assert!(loader.load_versions("zoo").unwrap().is_empty());
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn loader_keeps_ppm_source() {
        let url = "https://example.com/all/ALLPACKAGES.zst";
        let mut db = std::env::temp_dir();
        db.push(format!("rig-test-ppm-source-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        ensure_db_schema(&db).unwrap();
        store_feed(
            &db,
            url,
            "\
Package: cli
Version: 3.6.6
PPMSource: cran::cran

Package: cli
Version: 3.6.6.9000
PPMSource: git::github

Package: cli
Version: 3.6.5
",
        );

        let loader =
            DbSourcePackageLoader::from_conn(open_db(&db).unwrap(), &[(url, RepoId::Cran)]);
        let mut versions: Vec<Package> = loader.load_versions("cli").unwrap();
        versions.sort_by(|a, b| a.version.cmp(&b.version));
        let sources: Vec<(String, Option<String>)> = versions
            .iter()
            .map(|p| (p.version.to_string(), p.ppm_source.clone()))
            .collect();
        assert_eq!(
            sources,
            vec![
                ("3.6.5".to_string(), None),
                ("3.6.6".to_string(), Some("cran::cran".to_string())),
                ("3.6.6.9000".to_string(), Some("git::github".to_string())),
            ]
        );
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn loader_hides_blocked_versions() {
        let url = "https://example.com/cran/ALLPACKAGES.zst";
        let mut db = std::env::temp_dir();
        db.push(format!("rig-test-blocked-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        ensure_db_schema(&db).unwrap();
        store_feed(
            &db,
            url,
            "\
Package: otel
Version: 0.2.0
Vulnerabilities: RSEC-2026-9 (7.5)

Package: otel
Version: 0.3.0
Blocked: package
BlockedRule: 9
BlockedReason: Block otel 0.3.0

Package: otel
Version: 0.4.0
BlockedUntil: 2999-01-01T00:00:00Z

Package: otel
Version: 0.1.0
BlockedUntil: 2000-01-01T00:00:00Z
",
        );

        let loader =
            DbSourcePackageLoader::from_conn(open_db(&db).unwrap(), &[(url, RepoId::Cran)]);
        let mut versions: Vec<Package> = loader.load_versions("otel").unwrap();
        versions.sort_by(|a, b| a.version.cmp(&b.version));
        let found: Vec<String> = versions.iter().map(|p| p.version.to_string()).collect();
        assert_eq!(found, vec!["0.1.0", "0.2.0"]);

        // The vulnerabilities come along, for the warnings after the solve.
        let policy = versions[1].policy.as_ref().unwrap();
        assert_eq!(policy.vulnerabilities[0].id, "RSEC-2026-9");
        assert_eq!(policy.vulnerabilities[0].score, Some(7.5));

        let hidden: Vec<(String, String)> = loader
            .blocked_hidden("otel")
            .into_iter()
            .map(|(v, r)| (v.to_string(), r))
            .collect();
        assert_eq!(
            hidden,
            vec![
                (
                    "0.3.0".to_string(),
                    "package rule 9: Block otel 0.3.0".to_string()
                ),
                (
                    "0.4.0".to_string(),
                    "too new, available from 2999-01-01T00:00:00Z".to_string()
                ),
            ]
        );
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn loader_adds_vulns_from_the_ppm_api() {
        let url = "https://example.com/cran/ALLPACKAGES.zst";
        let mut db = std::env::temp_dir();
        db.push(format!("rig-test-api-vulns-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        ensure_db_schema(&db).unwrap();
        store_feed(
            &db,
            url,
            "\
Package: jsonlite
Version: 1.8.7
Vulnerabilities: RSEC-2023-3 (5.0)

Package: jsonlite
Version: 1.8.6

Package: jsonlite
Version: 1.8.8

Package: png
Version: 0.1-8

Package: png
Version: 0.1-9

Package: cli
Version: 3.6.0
Vulnerabilities: RSEC-2099-1
",
        );
        // A Git repository with a different package of the same name, in
        // the range of the vulnerability, without a source of its own.
        let git = "https://ppm.example.com/git/latest/src/contrib";
        store_feed(
            &db,
            git,
            "\
Package: jsonlite
Version: 1.8.5
",
        );
        let conn = open_db(&db).unwrap();
        vulns::ensure_schema(&conn).unwrap();
        let src = VulnSource::new("https://ppm.example.com", "cran", None);
        let other = VulnSource::new("https://ppm.example.com", "other", None);
        let add = |key: &str, pkg: &str, json: serde_json::Value| {
            conn.execute(
                "INSERT INTO vulns (source, package, id, data) VALUES (?1, ?2, ?3, ?4)",
                params![key, pkg, json["id"].as_str().unwrap(), json.to_string()],
            )
            .unwrap();
        };
        add(
            &src.key(),
            "jsonlite",
            serde_json::json!({"id": "RSEC-2023-3", "versions": {"1.8.6": {}},
                "ranges": [{"events": [{"introduced": "0.9.12"}, {"fixed": "1.8.8"}]}]}),
        );
        add(
            &src.key(),
            "png",
            serde_json::json!({"id": "RSEC-2026-1",
                "ranges": [{"events": [{"introduced": "0.1-3"}, {"fixed": "0.1-9"}]}]}),
        );
        // A source that is not one of the loader's does not count.
        add(
            &other.key(),
            "png",
            serde_json::json!({"id": "RSEC-OTHER", "versions": {"0.1-9": {}}}),
        );

        let git_repo = RepoId::Cranlike {
            name: "git".to_string(),
            url: "https://ppm.example.com/git/latest".to_string(),
        };
        let loader =
            DbSourcePackageLoader::from_conn(conn, &[(url, RepoId::Cran), (git, git_repo)])
                .with_vuln_key(0, src.key());
        let ids = |pkg: &Package| -> Vec<String> {
            pkg.policy
                .as_ref()
                .map(|p| p.vulnerabilities.iter().map(|v| v.id.clone()).collect())
                .unwrap_or_default()
        };

        // Vulnerable versions are not hidden, the others have no policy.
        let mut versions = loader.load_versions("jsonlite").unwrap();
        versions.sort_by(|a, b| a.version.cmp(&b.version));
        let found: Vec<(String, Vec<String>)> = versions
            .iter()
            .map(|p| (p.version.to_string(), ids(p)))
            .collect();
        // The version of the Git repository is not affected.
        assert_eq!(
            found,
            vec![
                ("1.8.5".to_string(), vec![]),
                ("1.8.6".to_string(), vec!["RSEC-2023-3".to_string()]),
                ("1.8.7".to_string(), vec!["RSEC-2023-3".to_string()]),
                ("1.8.8".to_string(), vec![]),
            ]
        );
        // The score of the repository's own metadata stays.
        assert_eq!(
            versions[2].policy.as_ref().unwrap().vulnerabilities[0].score,
            Some(5.0)
        );

        let audit: Vec<(String, bool)> = loader
            .audit_versions("png")
            .unwrap()
            .into_iter()
            .map(|v| {
                let vulnerable = v.policy.is_some_and(|p| p.is_vulnerable());
                (v.version.to_string(), vulnerable)
            })
            .collect();
        assert_eq!(
            audit,
            vec![("0.1-8".to_string(), true), ("0.1-9".to_string(), false)]
        );
        let audit: Vec<(String, bool)> = loader
            .audit_versions("jsonlite")
            .unwrap()
            .into_iter()
            .map(|v| {
                let vulnerable = v.policy.is_some_and(|p| p.is_vulnerable());
                (v.version.to_string(), vulnerable)
            })
            .collect();
        assert_eq!(audit[0], ("1.8.5".to_string(), false));

        let mut summary: Vec<(String, String)> = loader
            .policy_versions()
            .unwrap()
            .into_iter()
            .map(|p| (p.package, p.version))
            .collect();
        summary.sort();
        assert_eq!(
            summary,
            vec![
                ("cli".to_string(), "3.6.0".to_string()),
                ("jsonlite".to_string(), "1.8.6".to_string()),
                ("jsonlite".to_string(), "1.8.7".to_string()),
                ("png".to_string(), "0.1-8".to_string()),
            ]
        );
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn loader_hides_versions_blocked_by_the_ppm_api() {
        let url = "https://ppm.example.com/cran/ALLPACKAGES.zst";
        let mut db = std::env::temp_dir();
        db.push(format!("rig-test-api-blocks-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        ensure_db_schema(&db).unwrap();
        store_feed(
            &db,
            url,
            "\
Package: cli
Version: 2.5.0

Package: cli
Version: 3.0.0

Package: cli
Version: 3.0.1

Package: qgraph
Version: 1.10.1
",
        );
        // A Git repository with a package of the same name, and the same
        // version, without blocks of its own.
        let git = "https://ppm.example.com/git/latest/src/contrib";
        store_feed(
            &db,
            git,
            "\
Package: cli
Version: 2.5.0
",
        );
        let conn = open_db(&db).unwrap();
        blocks::ensure_schema(&conn).unwrap();
        let src = blocks::BlockSource::new("https://ppm.example.com", "cran", None);
        let block = |pkg: &str, ver: &str, rule: &str| {
            let policy = VersionPolicy {
                blocked: Some(blocks::BLOCKLIST_KIND.to_string()),
                blocked_rule: Some(rule.to_string()),
                blocked_reason: Some(format!("Block {}", pkg)),
                ..VersionPolicy::default()
            };
            conn.execute(
                "INSERT INTO blocks (source, package, version, policy) VALUES (?1, ?2, ?3, ?4)",
                params![src.key(), pkg, ver, serde_json::to_string(&policy).unwrap()],
            )
            .unwrap();
        };
        block("cli", "2.5.0", "2");
        block("cli", "3.0.0", "2");
        block("qgraph", "1.10.1", "1");

        let git_repo = RepoId::Cranlike {
            name: "git".to_string(),
            url: "https://ppm.example.com/git/latest".to_string(),
        };
        let loader =
            DbSourcePackageLoader::from_conn(conn, &[(url, RepoId::Cran), (git, git_repo)])
                .with_block_key(0, src.key());

        // The blocked versions are hidden, the version of the Git
        // repository is not.
        let mut versions: Vec<String> = loader
            .load_versions("cli")
            .unwrap()
            .iter()
            .map(|p| p.version.to_string())
            .collect();
        versions.sort();
        assert_eq!(versions, vec!["2.5.0".to_string(), "3.0.1".to_string()]);
        assert!(loader.load_versions("qgraph").unwrap().is_empty());
        let hidden = loader.blocked_hidden("qgraph");
        assert_eq!(hidden.len(), 1);
        assert_eq!(hidden[0].1, "blocklist rule 1: Block qgraph");

        // `rig audit` sees them.
        let audit: Vec<(String, bool)> = loader
            .audit_versions("cli")
            .unwrap()
            .into_iter()
            .map(|v| {
                let blocked = v.policy.is_some_and(|p| p.is_blocked());
                (v.version.to_string(), blocked)
            })
            .collect();
        assert!(audit.contains(&("3.0.0".to_string(), true)));
        assert!(audit.contains(&("3.0.1".to_string(), false)));
        let mut summary: Vec<(String, String)> = loader
            .policy_versions()
            .unwrap()
            .into_iter()
            .map(|p| (p.package, p.version))
            .collect();
        summary.sort();
        assert_eq!(
            summary,
            vec![
                ("cli".to_string(), "2.5.0".to_string()),
                ("cli".to_string(), "3.0.0".to_string()),
                ("qgraph".to_string(), "1.10.1".to_string()),
            ]
        );
        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn loader_filters_by_os_type() {
        let url = "https://example.com/cran/ALLPACKAGES.zst";
        let mut db = std::env::temp_dir();
        db.push(format!("rig-test-os-type-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        ensure_db_schema(&db).unwrap();
        store_feed(
            &db,
            url,
            "\
Package: unixonly
Version: 1.0.0
OS_type: unix

Package: winonly
Version: 1.0.0
OS_type: windows

Package: plain
Version: 1.0.0
",
        );

        let names = |os_type: Option<OsType>| {
            let loader =
                DbSourcePackageLoader::from_conn(open_db(&db).unwrap(), &[(url, RepoId::Cran)])
                    .with_os_type(os_type);
            ["unixonly", "winonly", "plain"]
                .into_iter()
                .filter(|name| !loader.load_versions(name).unwrap().is_empty())
                .collect::<Vec<_>>()
        };
        assert_eq!(names(None), vec!["unixonly", "winonly", "plain"]);
        assert_eq!(names(Some(OsType::Unix)), vec!["unixonly", "plain"]);
        assert_eq!(names(Some(OsType::Windows)), vec!["winonly", "plain"]);

        // The loader remembers why a package has no versions, for the error.
        let loader =
            DbSourcePackageLoader::from_conn(open_db(&db).unwrap(), &[(url, RepoId::Cran)])
                .with_os_type(Some(OsType::Unix));
        assert!(loader.load_versions("winonly").unwrap().is_empty());
        assert!(loader.load_versions("nosuch").unwrap().is_empty());
        assert_eq!(loader.os_type_hidden("winonly").as_deref(), Some("windows"));
        assert_eq!(loader.os_type_hidden("nosuch"), None);
        assert_eq!(loader.os_type_hidden("plain"), None);

        // The loaded version keeps its `OS_type`, for the lockfile.
        let loader =
            DbSourcePackageLoader::from_conn(open_db(&db).unwrap(), &[(url, RepoId::Cran)]);
        let pkg = loader.load_versions("winonly").unwrap().remove(0);
        assert_eq!(pkg.os_type.as_deref(), Some("windows"));

        let conn = open_db(&db).unwrap();
        let latest = |os_type| {
            let mut names: Vec<String> = feed_latest_packages(&conn, url, os_type, None)
                .unwrap()
                .into_keys()
                .collect();
            names.sort();
            names
        };
        assert_eq!(latest(None), vec!["plain", "unixonly", "winonly"]);
        assert_eq!(latest(Some(OsType::Unix)), vec!["plain", "unixonly"]);
        assert_eq!(latest(Some(OsType::Windows)), vec!["plain", "winonly"]);

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn adding_os_type_column_invalidates_cached_metadata() {
        let mut db = std::env::temp_dir();
        db.push(format!(
            "rig-test-os-type-migration-{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&db);
        // A database from before rig stored `OS_type`.
        {
            let conn = open_db(&db).unwrap();
            conn.execute_batch(
                "CREATE TABLE repos (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    url TEXT NOT NULL,
                    pkg_type TEXT NOT NULL,
                    r_version TEXT,
                    path TEXT NOT NULL,
                    etag TEXT,
                    last_updated TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                    parsed_len INTEGER,
                    tail_hash TEXT
                );
                CREATE TABLE packages (
                    name TEXT NOT NULL,
                    version TEXT NOT NULL,
                    dependencies TEXT NOT NULL,
                    download_url TEXT,
                    file TEXT,
                    path TEXT,
                    built TEXT,
                    license TEXT,
                    platform TEXT,
                    arch TEXT,
                    graphics_api_version TEXT,
                    internals_id TEXT,
                    filesize INTEGER,
                    sha256sum TEXT,
                    repo_id INTEGER NOT NULL,
                    system_requirements TEXT
                );
                INSERT INTO repos (url, pkg_type, path, etag, parsed_len, tail_hash)
                VALUES ('https://example.com', 'source', 'ALLPACKAGES', 'abc', 10, 'h');",
            )
            .unwrap();
        }
        ensure_db_schema(&db).unwrap();

        let conn = open_db(&db).unwrap();
        let (etag, parsed_len): (Option<String>, Option<i64>) = conn
            .query_row("SELECT etag, parsed_len FROM repos", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(etag, None);
        assert_eq!(parsed_len, None);
        conn.prepare("SELECT os_type FROM packages").unwrap();

        // A second run finds the column and keeps the cache state.
        conn.execute("UPDATE repos SET etag = 'def'", []).unwrap();
        ensure_db_schema(&db).unwrap();
        let etag: Option<String> = conn
            .query_row("SELECT etag FROM repos", [], |row| row.get(0))
            .unwrap();
        assert_eq!(etag.as_deref(), Some("def"));

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn cran_and_bioc_versions_are_merged() {
        let cran_url = "https://example.com/cran/ALLPACKAGES.zst";
        let bioc_url = "https://example.com/bioc/3.22/ALLPACKAGES.zst";
        let mut db = std::env::temp_dir();
        db.push(format!("rig-test-cran-bioc-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        ensure_db_schema(&db).unwrap();
        store_feed(
            &db,
            cran_url,
            "\
Package: RBGL
Version: 1.0.0
DownloadURL: https://p3m.dev/cran/2020-01-01/src/contrib/RBGL_1.0.0.tar.gz

Package: RBGL
Version: 1.86.0
DownloadURL: https://p3m.dev/cran/2025-11-01/src/contrib/RBGL_1.86.0.tar.gz

Package: cli
Version: 3.6.0
",
        );
        store_feed(
            &db,
            bioc_url,
            "\
Package: RBGL
Version: 1.86.0
DownloadURL: https://p3m.dev/bioconductor/2025-11-04/packages/3.22/bioc/src/contrib/RBGL_1.86.0.tar.gz

Package: limma
Version: 3.66.0
DownloadURL: https://p3m.dev/bioconductor/2025-10-30/packages/3.22/bioc/src/contrib/limma_3.66.0.tar.gz
",
        );

        let conn = open_db(&db).unwrap();
        let bioc = RepoId::Bioc("3.22".to_string());
        // Bioconductor first, the way `MetadataFeed::for_target` orders them.
        let loader = DbSourcePackageLoader::from_conn(
            conn,
            &[(bioc_url, bioc.clone()), (cran_url, RepoId::Cran)],
        );

        let versions = |name: &str| {
            let mut out: Vec<(String, RepoId, String)> = loader
                .load_versions(name)
                .unwrap()
                .into_iter()
                .map(|p| {
                    (
                        p.version.to_string(),
                        p.repository.unwrap(),
                        p.download_url.unwrap_or_default(),
                    )
                })
                .collect();
            out.sort();
            out
        };

        // In both: the versions of both, the Bioconductor one on a tie.
        let rbgl = versions("RBGL");
        assert_eq!(rbgl.len(), 2);
        assert_eq!(rbgl[0].0, "1.0.0");
        assert_eq!(rbgl[0].1, RepoId::Cran);
        assert_eq!(rbgl[1].0, "1.86.0");
        assert_eq!(rbgl[1].1, bioc);
        assert!(rbgl[1].2.contains("/bioconductor/"));

        assert_eq!(versions("limma")[0].1, bioc);
        assert_eq!(versions("cli")[0].1, RepoId::Cran);
        assert!(versions("nope").is_empty());

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn the_first_repository_wins_a_tie() {
        let cran_url = "https://example.com/cran/ALLPACKAGES.zst";
        let acme = CranlikeRepo::new("acme", "https://cran.acme.com/");
        let acme_key = cranlike_key(&acme, "src/contrib");
        let mut db = std::env::temp_dir();
        db.push(format!("rig-test-repo-rank-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db);
        ensure_db_schema(&db).unwrap();
        store_feed(
            &db,
            cran_url,
            "Package: cli\nVersion: 3.6.0\nSystemRequirements: libfoo\n\n\
             Package: cli\nVersion: 3.5.0\n",
        );
        let packages = parse_cranlike_packages(
            b"Package: cli\nVersion: 3.6.0\nMD5sum: abc\n",
            &acme,
            "src/contrib",
            ".tar.gz",
        )
        .unwrap();
        save_packages_to_db(
            &packages,
            &db,
            &acme_key,
            None,
            "source",
            "src/contrib",
            None,
            true,
            None,
        )
        .unwrap();

        let versions = |keys: &[(&str, RepoId)]| {
            let loader = DbSourcePackageLoader::from_conn(open_db(&db).unwrap(), keys);
            let mut out: Vec<(String, RepoId)> = loader
                .load_versions("cli")
                .unwrap()
                .into_iter()
                .map(|p| (p.version.to_string(), p.repository.unwrap()))
                .collect();
            out.sort();
            out
        };

        let acme_first = versions(&[(&acme_key, acme.repo_id()), (cran_url, RepoId::Cran)]);
        assert_eq!(acme_first[0], ("3.5.0".to_string(), RepoId::Cran));
        assert_eq!(acme_first[1], ("3.6.0".to_string(), acme.repo_id()));

        // acme's `PACKAGES` has no `SystemRequirements`, CRAN's metadata does.
        let loader = DbSourcePackageLoader::from_conn(
            open_db(&db).unwrap(),
            &[(&acme_key, acme.repo_id()), (cran_url, RepoId::Cran)],
        );
        let cli = loader.load_versions("cli").unwrap();
        let v360 = cli.iter().find(|p| p.version.original == "3.6.0").unwrap();
        assert_eq!(v360.repository, Some(acme.repo_id()));
        assert_eq!(v360.system_requirements.as_deref(), Some("libfoo"));

        let cran_first = versions(&[(cran_url, RepoId::Cran), (&acme_key, acme.repo_id())]);
        assert_eq!(cran_first[1], ("3.6.0".to_string(), RepoId::Cran));

        // A package pinned to a repository only comes from there, an
        // explicit repository serves only the packages pinned to it.
        let filtered = |filter: RepoFilter| {
            let loader = DbSourcePackageLoader::from_conn(
                open_db(&db).unwrap(),
                &[(cran_url, RepoId::Cran), (&acme_key, acme.repo_id())],
            )
            .with_repo_filter(filter);
            let mut out: Vec<(String, RepoId)> = loader
                .load_versions("cli")
                .unwrap()
                .into_iter()
                .map(|p| (p.version.to_string(), p.repository.unwrap()))
                .collect();
            out.sort();
            out
        };
        let mut pinned = RepoFilter::default();
        pinned.pins.insert("cli".to_string(), vec![acme.repo_id()]);
        assert_eq!(
            filtered(pinned),
            vec![("3.6.0".to_string(), acme.repo_id())]
        );
        let mut nowhere = RepoFilter::default();
        nowhere.pins.insert("cli".to_string(), vec![]);
        assert!(filtered(nowhere).is_empty());
        let mut explicit = RepoFilter::default();
        explicit.explicit.insert(RepoId::Cran);
        assert_eq!(
            filtered(explicit.clone()),
            vec![("3.6.0".to_string(), acme.repo_id())]
        );
        explicit.pins.insert("cli".to_string(), vec![RepoId::Cran]);
        assert_eq!(filtered(explicit).len(), 2);

        let _ = std::fs::remove_file(&db);
    }

    #[test]
    fn cranlike_packages_get_download_urls_and_checksums() {
        let repo = CranlikeRepo::new("acme", "https://cran.acme.com/");
        let dcf = "\
Package: pkgA
Version: 1.0.0
Imports: pkgB
MD5sum: 0123

Package: pkgB
Version: 2.1-3
SHA256: abcd
MD5sum: 0123
Path: old

Package: pkgC
Version: 0.1
File: pkgC-custom.tar.gz

Package: pkgD
Version: 0.2
DownloadURL: https://elsewhere.com/pkgD.tar.gz
";
        let pkgs =
            parse_cranlike_packages(dcf.as_bytes(), &repo, "src/contrib", ".tar.gz").unwrap();
        let url = |i: usize| pkgs[i].download_url.clone().unwrap();
        assert_eq!(
            url(0),
            "https://cran.acme.com/src/contrib/pkgA_1.0.0.tar.gz"
        );
        assert_eq!(
            url(1),
            "https://cran.acme.com/src/contrib/old/pkgB_2.1-3.tar.gz"
        );
        assert_eq!(
            url(2),
            "https://cran.acme.com/src/contrib/pkgC-custom.tar.gz"
        );
        assert_eq!(url(3), "https://elsewhere.com/pkgD.tar.gz");
        assert_eq!(pkgs[0].sha256sum.as_deref(), Some("0123"));
        assert_eq!(pkgs[1].sha256sum.as_deref(), Some("abcd"));
        assert_eq!(pkgs[2].sha256sum, None);

        let gz = {
            use std::io::Write;
            let mut enc = flate2::write::GzEncoder::new(vec![], flate2::Compression::default());
            enc.write_all(dcf.as_bytes()).unwrap();
            enc.finish().unwrap()
        };
        assert_eq!(decompress_gzip_maybe(gz).unwrap(), dcf.as_bytes());
        assert_eq!(
            decompress_gzip_maybe(dcf.as_bytes().to_vec()).unwrap(),
            dcf.as_bytes()
        );
    }

    #[test]
    fn test_parse_packages_reads_id() {
        use std::io::Write;

        // ALLPACKAGES carries a hash and an id: `Id` is the identity of the
        // source tarball, for P3M the upstream CRAN tarball's hash (what we
        // keep as `sha256sum`), `SHA256` is P3M's rewritten tarball (ignored).
        let dcf = "\
# Format-Version: 1.0

Package: pkgA
Version: 1.0.0
SHA256: a03ad0480203b160eea4dab532ceec78e924c9d4c6f793fe9d4e9ca3666697f3
Id: 43901f7baa265b0262b708dd4c09072768cbb1f8e32123bb07824e0ebfadda5a
Snapshot: 2026-04-10

Package: pkgB
Version: 2.1.0
";
        let mut path = std::env::temp_dir();
        path.push(format!("rig-test-sha256-{}.PACKAGES", std::process::id()));
        File::create(&path)
            .unwrap()
            .write_all(dcf.as_bytes())
            .unwrap();

        let result = parse_packages(&path);
        let _ = std::fs::remove_file(&path);

        let (packages, _data) = result.expect("parse ALLPACKAGES with Id");
        let a = packages.iter().find(|p| p.name == "pkgA").unwrap();
        assert_eq!(
            a.sha256sum.as_deref(),
            Some("43901f7baa265b0262b708dd4c09072768cbb1f8e32123bb07824e0ebfadda5a")
        );
        assert_eq!(a.snapshot.as_deref(), Some("2026-04-10"));
        let b = packages.iter().find(|p| p.name == "pkgB").unwrap();
        assert_eq!(b.sha256sum, None);
    }

    #[test]
    fn test_parse_packages_skips_malformed_paragraphs() {
        use std::io::Write;

        // pkgBad has a stray URL where a version constraint should be, mirroring
        // the malformed historical CRAN metadata in ALLPACKAGES. It must be
        // skipped without aborting the parse of the good packages.
        let dcf = "\
Package: pkgGood
Version: 1.0.0

Package: pkgBad
Version: 0.1.0
Depends: methods (http://www.example.com)

Package: pkgAlsoGood
Version: 2.0.0
Imports: pkgGood
";
        let mut path = std::env::temp_dir();
        path.push(format!(
            "rig-test-malformed-{}.PACKAGES",
            std::process::id()
        ));
        File::create(&path)
            .unwrap()
            .write_all(dcf.as_bytes())
            .unwrap();

        let result = parse_packages(&path);
        let _ = std::fs::remove_file(&path);

        let (packages, _data) = result.expect("parse must not abort on a malformed paragraph");
        let mut names: Vec<_> = packages.iter().map(|p| p.name.as_str()).collect();
        names.sort();
        assert_eq!(names, vec!["pkgAlsoGood", "pkgGood"]);
    }

    #[test]
    fn test_parse_packages_from_rds_src() {
        let path = PathBuf::from("tests/fixtures/cran-metadata/src/PACKAGES.rds");
        let result = parse_packages_from_rds(&path);

        assert!(
            result.is_ok(),
            "Failed to parse PACKAGES.rds: {:?}",
            result.err()
        );

        let packages = result.unwrap();
        assert!(!packages.is_empty(), "Expected at least one package");

        // Snapshot test the parsed packages
        insta::assert_debug_snapshot!(packages);
    }

    #[test]
    fn test_parse_packages_from_rds_binary() {
        let path =
            PathBuf::from("tests/fixtures/cran-metadata/bin/macosx/sonoma-arm64/PACKAGES.rds");
        let result = parse_packages_from_rds(&path);

        assert!(
            result.is_ok(),
            "Failed to parse binary PACKAGES.rds: {:?}",
            result.err()
        );

        let packages = result.unwrap();
        assert!(!packages.is_empty(), "Expected at least one package");

        // Snapshot test the parsed binary packages
        insta::assert_debug_snapshot!(packages);
    }

    #[test]
    fn test_parse_packages_from_rds_validates_structure() {
        let path = PathBuf::from("tests/fixtures/cran-metadata/src/PACKAGES.rds");
        let result = parse_packages_from_rds(&path);

        assert!(result.is_ok());
        let packages = result.unwrap();

        // Validate structure and snapshot the first package
        let first_pkg = &packages[0];

        // Name and version are required
        assert!(!first_pkg.name.is_empty());
        assert!(!first_pkg.version.to_string().is_empty());

        // Snapshot the first package to validate its structure
        insta::assert_debug_snapshot!(first_pkg);
    }

    #[test]
    fn test_package_type_to_path_source() {
        let result = package_type_to_path("source", "4.3").unwrap();
        assert_eq!(result, "src/contrib");
    }

    #[test]
    fn test_package_type_to_path_mac_binary() {
        let result = package_type_to_path("mac.binary", "4.3").unwrap();
        assert_eq!(result, "bin/macosx/contrib/4.3");
    }

    #[test]
    fn test_package_type_to_path_mac_binary_with_subtype() {
        let result = package_type_to_path("mac.binary.big-sur-arm64", "4.3").unwrap();
        assert_eq!(result, "bin/macosx/big-sur-arm64/contrib/4.3");
    }

    #[test]
    fn test_package_type_to_path_mac_binary_el_capitan() {
        let result = package_type_to_path("mac.binary.el-capitan", "3.6").unwrap();
        assert_eq!(result, "bin/macosx/el-capitan/contrib/3.6");
    }

    #[test]
    fn test_package_type_to_path_macos_binary_arm64() {
        // R >= 4.7.0 arm64 dropped the "macosx"/codename layout
        let result = package_type_to_path("macos.binary.arm64", "4.7").unwrap();
        assert_eq!(result, "bin/macos/arm64/contrib/4.7");
    }

    #[test]
    fn test_package_type_to_path_win_binary() {
        let result = package_type_to_path("win.binary", "4.3").unwrap();
        assert_eq!(result, "bin/windows/contrib/4.3");
    }

    #[test]
    fn test_package_type_to_path_different_versions() {
        let result1 = package_type_to_path("mac.binary", "4.1").unwrap();
        assert_eq!(result1, "bin/macosx/contrib/4.1");

        let result2 = package_type_to_path("mac.binary", "3.5").unwrap();
        assert_eq!(result2, "bin/macosx/contrib/3.5");
    }

    #[test]
    fn test_package_type_to_path_invalid() {
        let result = package_type_to_path("invalid", "4.3");
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Invalid package type:"));
    }

    #[test]
    fn test_package_type_to_path_no_version_in_source() {
        // Source should work with any version string (it's ignored)
        let result1 = package_type_to_path("source", "4.3").unwrap();
        let result2 = package_type_to_path("source", "3.0").unwrap();
        assert_eq!(result1, result2);
    }

    // Tests for minor_r_version

    #[test]
    fn test_minor_r_version_basic() {
        let result = minor_r_version("4.3.2").unwrap();
        assert_eq!(result, "4.3");
    }

    #[test]
    fn test_minor_r_version_patch_zero() {
        let result = minor_r_version("3.6.0").unwrap();
        assert_eq!(result, "3.6");
    }

    #[test]
    fn test_minor_r_version_different_versions() {
        assert_eq!(minor_r_version("4.1.3").unwrap(), "4.1");
        assert_eq!(minor_r_version("3.5.1").unwrap(), "3.5");
        assert_eq!(minor_r_version("4.0.0").unwrap(), "4.0");
    }

    #[test]
    fn test_minor_r_version_two_parts() {
        // Two-part versions should work (we append .0 internally)
        let result = minor_r_version("4.3").unwrap();
        assert_eq!(result, "4.3");

        // Test multiple two-part versions
        assert_eq!(minor_r_version("3.5").unwrap(), "3.5");
        assert_eq!(minor_r_version("4.0").unwrap(), "4.0");
    }

    #[test]
    fn test_minor_r_version_invalid() {
        let result = minor_r_version("invalid");
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Invalid R version format"));
    }

    #[test]
    fn test_minor_r_version_empty() {
        let result = minor_r_version("");
        assert!(result.is_err());
    }

    #[test]
    fn test_try_trailing_refresh_appends_when_tail_matches() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let old_text = "Package: pkgA\nVersion: 1.0.0\n\n";
        let new_paragraph = "Package: pkgB\nVersion: 2.0.0\n";
        let parsed_len = old_text.len() as i64;
        let tail_hash = hash_bytes(tail_slice(old_text.as_bytes()));

        // `parsed_len` is well under `TAIL_WINDOW`, so the overlap the real
        // server would be asked for is the whole of `old_text`: a correctly
        // behaving server's response is exactly `old_text` + the new bytes.
        let mut response_body = old_text.to_string();
        response_body.push_str(new_paragraph);

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mock_server = rt.block_on(MockServer::start());
        rt.block_on(
            Mock::given(method("GET"))
                .and(path("/ALLPACKAGES"))
                .respond_with(ResponseTemplate::new(206).set_body_string(response_body))
                .mount(&mock_server),
        );

        let url = format!("{}/ALLPACKAGES", mock_server.uri());
        let outcome = try_trailing_refresh(&url, parsed_len, &tail_hash).unwrap();

        let TrailingOutcome::Appended(data) = outcome else {
            panic!("expected an Appended outcome");
        };
        let window_len = tail_window_len(parsed_len);
        assert_eq!(&data[..window_len], old_text.as_bytes());
        assert_eq!(&data[window_len..], new_paragraph.as_bytes());
    }

    #[test]
    fn test_try_trailing_refresh_detects_rewrite() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let old_text = "Package: pkgA\nVersion: 1.0.0\n\n";
        let parsed_len = old_text.len() as i64;
        let tail_hash = hash_bytes(tail_slice(old_text.as_bytes()));

        // The origin rewrote history: same length, different content, so a
        // naive offset-only fetch would silently look plausible.
        let rewritten = "Package: pkgA\nVersion: 9.9.9\n\n";
        assert_eq!(rewritten.len(), old_text.len());

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mock_server = rt.block_on(MockServer::start());
        rt.block_on(
            Mock::given(method("GET"))
                .and(path("/ALLPACKAGES"))
                .respond_with(ResponseTemplate::new(206).set_body_string(rewritten))
                .mount(&mock_server),
        );

        let url = format!("{}/ALLPACKAGES", mock_server.uri());
        let result = try_trailing_refresh(&url, parsed_len, &tail_hash);
        assert!(result.is_err(), "a tail-hash mismatch must be rejected");
    }

    #[test]
    fn test_try_trailing_refresh_out_of_range_is_unchanged() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let mock_server = rt.block_on(MockServer::start());
        rt.block_on(
            Mock::given(method("GET"))
                .and(path("/ALLPACKAGES"))
                .respond_with(ResponseTemplate::new(416))
                .mount(&mock_server),
        );

        let url = format!("{}/ALLPACKAGES", mock_server.uri());
        let outcome = try_trailing_refresh(&url, 100, "irrelevant").unwrap();
        assert!(matches!(outcome, TrailingOutcome::Unchanged));
    }

    /// Simulates two refresh cycles at the DB layer (independent of the
    /// network): a full download followed by a trailing-only append, then a
    /// full-replace fallback as would follow a detected rewrite.
    #[test]
    fn test_store_packages_incremental_append_and_replace_fallback() {
        let mut db = std::env::temp_dir();
        db.push(format!(
            "rig-test-trailing-append-{}.db",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&db);
        ensure_db_schema(&db).unwrap();

        let url = "https://example.com/ALLPACKAGES.zst";

        // Run 1: full download and parse.
        let first = vec![Package::from_crandb(
            "pkgA".to_string(),
            RPackageVersion::from_str("1.0.0").unwrap(),
            vec![],
        )];
        store_packages(
            &first,
            &db,
            url,
            None,
            "source",
            "ALLPACKAGES",
            Feed::Cranlike,
            None,
            true,
            Some((100, "hash-v1")),
        )
        .unwrap();

        // Run 2: trailing-only append of a newly published package.
        let second = vec![Package::from_crandb(
            "pkgB".to_string(),
            RPackageVersion::from_str("2.0.0").unwrap(),
            vec![],
        )];
        store_packages(
            &second,
            &db,
            url,
            None,
            "source",
            "ALLPACKAGES",
            Feed::Cranlike,
            None,
            false,
            Some((150, "hash-v2")),
        )
        .unwrap();

        let conn = open_db(&db).unwrap();
        let mut stmt = conn
            .prepare("SELECT name FROM packages ORDER BY name")
            .unwrap();
        let names: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(names, vec!["pkgA".to_string(), "pkgB".to_string()]);

        let (parsed_len, tail_hash): (i64, String) = conn
            .query_row(
                "SELECT parsed_len, tail_hash FROM repos WHERE url = ?1 AND pkg_type = 'source'",
                params![url],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(parsed_len, 150);
        assert_eq!(tail_hash, "hash-v2");
        drop(stmt);
        drop(conn);

        // Run 3: a rewrite was detected, so the caller falls back to a full
        // replace rather than trusting the (now invalid) appended state.
        let replacement = vec![Package::from_crandb(
            "pkgC".to_string(),
            RPackageVersion::from_str("3.0.0").unwrap(),
            vec![],
        )];
        store_packages(
            &replacement,
            &db,
            url,
            None,
            "source",
            "ALLPACKAGES",
            Feed::Cranlike,
            None,
            true,
            Some((90, "hash-v3")),
        )
        .unwrap();

        let conn = open_db(&db).unwrap();
        let mut stmt = conn
            .prepare("SELECT name FROM packages ORDER BY name")
            .unwrap();
        let names: Vec<String> = stmt
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(names, vec!["pkgC".to_string()]);

        let _ = std::fs::remove_file(&db);
    }
}
