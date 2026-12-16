//! The snapshots of the package versions of a mixed Package Manager
//! repository, a `ppm-mixed-cran-external` or
//! `ppm-mixed-cran-extended-offline` repository, with a CRAN or curated CRAN
//! source and Git or local sources.
//!
//! A mixed repository has no plain dated snapshots: `<repo>/2026-04-07` does
//! not exist, and the snapshot of a transaction, `<repo>/<tran>`, only has
//! the packages of the Git and local sources. But the history of a package,
//! `__api__/repos/<repo>/packages/<pkg>/history`, has a snapshot URL for
//! each of its versions, the snapshot where it was the current version, e.g.
//! `<repo>/2026-11-22+NTo5LGNyYW47OTA4MDlCRUY`. Its token is the state of
//! every source of the repository, here `5:9,cran;90809BEF`: transaction 9
//! of source 5, and a state of the CRAN source. The source and binary
//! packages of the version are at that snapshot, at the usual paths.
//!
//! A snapshot for a date comes from the Package Manager API too:
//! `POST __api__/url` with `{"repo": "<repo>", "snapshot":
//! "<date>T00:00:00Z"}` pins every source of the repository to its state at
//! the start of that day, and the `upsi` field of the answer is the
//! snapshot, e.g. `2026-04-05+F9Hm1JIM`, see [`dated_snapshots`].
//!
//! rig locks every version of a mixed repository at a snapshot, see
//! [`pin_lock`]. Not at `latest`, which stops working when a version is
//! archived, and not at `src/contrib/Archive`, which only has one build of a
//! version, while Package Manager may have several, with different
//! `LinkingTo` versions. A build of a CRAN version has a date, from CRAN's
//! binary index, or from the offline candidates, see
//! [`crate::repos::binaries::offline`], and it is locked at the snapshot of
//! that date. Any other file is locked at the snapshot of its version from
//! the history API. This happens after the solve, for the versions in the
//! lock file only, so that the lock file is the same with and without CRAN's
//! extended metadata. The offline feed of a mixed repository also uses the
//! snapshots, to look up the dependencies of the versions that are not
//! embedded in rig, see [`crate::repos::offline`].
//!
//! The history also says which source of the repository a version comes
//! from. [`pin_lock`] records the versions that do not come from CRAN under
//! the name of the repository, the same way online and offline.
//!
//! The snapshot of a version, and the snapshot of a past date, never change,
//! so rig keeps them for good, in files per repository, see [`Snapshots`]
//! and [`DatedSnapshots`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::path::PathBuf;
use std::sync::Mutex;

use futures::stream::{self, StreamExt};
use log::debug;
use serde::{Deserialize, Serialize};

use crate::ppm::api::{api_url, query};
use crate::repos::detect::{describe, RepoType};
use crate::rproj::RprojLock;
use crate::utils::{calculate_hash, http_client};

/// How many history requests to send at the same time.
const CONCURRENCY: usize = 8;

/// How many pages of history to read at most, 100 snapshots each.
const MAX_HISTORY_PAGES: usize = 10;

/// The snapshots of the versions of a package, or why they are not known.
type Found = Result<HashMap<String, Pin>, String>;

/// Where a version of a mixed repository is: its snapshot, and whether it
/// comes from the CRAN or curated CRAN source of the repository. `cran` is
/// `None` if the history does not say.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pin {
    pub snapshot: String,
    #[serde(default)]
    pub cran: Option<bool>,
}

/// A mixed repository: repository `repo` of the Package Manager at `base`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MixedRepo {
    /// Without a trailing `/`.
    pub base: String,
    pub repo: String,
}

impl MixedRepo {
    pub fn new(base: &str, repo: &str) -> MixedRepo {
        MixedRepo {
            base: base.trim_end_matches('/').to_string(),
            repo: repo.to_string(),
        }
    }

    /// The URL of the repository, without a snapshot.
    pub fn url(&self) -> String {
        format!("{}/{}", self.base, self.repo)
    }
}

// ------------------------------------------------------------------------
// History
// ------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct History {
    #[serde(default)]
    snapshots: Vec<HistorySnapshot>,
}

#[derive(Debug, Deserialize)]
struct HistorySnapshot {
    #[serde(default)]
    snapshot_url: String,
    latest_version: Option<HistoryVersion>,
}

#[derive(Debug, Deserialize)]
struct HistoryVersion {
    version: String,
    sources: Option<Vec<HistorySource>>,
}

#[derive(Debug, Deserialize)]
struct HistorySource {
    #[serde(default)]
    source_type: String,
}

impl HistoryVersion {
    /// Whether the version comes from a CRAN or curated CRAN source, if the
    /// history says.
    fn is_cran(&self) -> Option<bool> {
        let sources = self.sources.as_ref().filter(|s| !s.is_empty())?;
        Some(
            sources
                .iter()
                .any(|s| matches!(s.source_type.as_str(), "CRAN" | "Curated CRAN")),
        )
    }
}

/// The snapshot in a snapshot URL of the history API: its last path
/// segment, e.g. `2026-11-22+NTo5LGNyYW47OTA4MDlCRUY`.
fn snapshot_of_url(url: &str) -> Option<String> {
    let seg = url.trim_end_matches('/').rsplit('/').next()?;
    if seg.is_empty() {
        None
    } else {
        Some(seg.to_string())
    }
}

/// The snapshot and source of each version of `package` in `repo`, from
/// the history API. If `wanted` is given, it stops reading pages when it
/// has all of these.
async fn fetch_history(
    client: &reqwest::Client,
    repo: &MixedRepo,
    package: &str,
    wanted: &[String],
) -> Result<HashMap<String, Pin>, Box<dyn Error>> {
    let mut out: HashMap<String, Pin> = HashMap::new();
    for page in 1..=MAX_HISTORY_PAGES {
        let q = query(&[("_page", page.to_string()), ("_limit", "100".to_string())]);
        let url = api_url(
            &repo.base,
            &["repos", &repo.repo, "packages", package, "history"],
            &q,
        )?;
        let req = crate::auth::api_request(client, reqwest::Method::GET, url.as_str());
        let (_, body) = crate::ppm::api::send(req).await?;
        let history: History = serde_json::from_slice(&body)
            .map_err(|e| format!("Cannot parse Package Manager response from {}: {}", url, e))?;
        let n = history.snapshots.len();
        for s in history.snapshots {
            let (Some(v), Some(snapshot)) = (s.latest_version, snapshot_of_url(&s.snapshot_url))
            else {
                continue;
            };
            let cran = v.is_cran();
            out.entry(v.version).or_insert(Pin { snapshot, cran });
        }
        if n < 100 || (!wanted.is_empty() && wanted.iter().all(|v| out.contains_key(v))) {
            break;
        }
    }
    Ok(out)
}

// ------------------------------------------------------------------------
// Cache
// ------------------------------------------------------------------------

/// The known snapshots of the versions of a mixed repository, by package
/// and version. They never change, so they are kept for good.
#[derive(Debug, Default)]
struct Snapshots {
    versions: BTreeMap<String, BTreeMap<String, Pin>>,
    changed: bool,
}

lazy_static::lazy_static! {
    /// The snapshots loaded in this process, by repository.
    static ref LOADED: Mutex<HashMap<MixedRepo, Snapshots>> = Mutex::new(HashMap::new());
}

fn cache_path(repo: &MixedRepo) -> Option<PathBuf> {
    let dir = crate::cache::get_cache_dir().ok()?;
    Some(
        dir.join("p3m")
            .join("mixed")
            .join(format!("pins-{}.json", calculate_hash(&repo.url()))),
    )
}

impl Snapshots {
    fn load(repo: &MixedRepo) -> Snapshots {
        let versions = cache_path(repo)
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Snapshots {
            versions,
            changed: false,
        }
    }

    fn get(&self, package: &str, version: &str) -> Option<&Pin> {
        self.versions.get(package)?.get(version)
    }

    fn add(&mut self, package: &str, found: HashMap<String, Pin>) {
        let entry = self.versions.entry(package.to_string()).or_default();
        for (version, pin) in found {
            if entry.get(&version) != Some(&pin) {
                entry.insert(version, pin);
                self.changed = true;
            }
        }
    }

    fn save(&mut self, repo: &MixedRepo) {
        if !self.changed {
            return;
        }
        let Some(path) = cache_path(repo) else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        match serde_json::to_vec(&self.versions) {
            Ok(json) => {
                let tmp = path.with_extension("tmp");
                if std::fs::write(&tmp, json).is_ok() {
                    let _ = std::fs::rename(&tmp, &path);
                }
                self.changed = false;
            }
            Err(e) => debug!("Cannot serialize the snapshots of {}: {}", repo.url(), e),
        }
    }
}

/// The snapshots of the versions `wanted` of the packages of `repo`, from
/// the cache, or from the history API for the packages that have a version
/// that is not in the cache yet. A version without a snapshot is left out:
/// the history API does not know it, or it cannot be reached.
pub fn snapshots(
    repo: &MixedRepo,
    wanted: &BTreeMap<String, Vec<String>>,
) -> HashMap<(String, String), Pin> {
    let mut loaded = LOADED.lock().unwrap_or_else(|e| e.into_inner());
    let snaps = loaded
        .entry(repo.clone())
        .or_insert_with(|| Snapshots::load(repo));
    let missing: Vec<(&String, &Vec<String>)> = wanted
        .iter()
        .filter(|(p, vs)| vs.iter().any(|v| snaps.get(p, v).is_none()))
        .collect();
    if !missing.is_empty() {
        debug!(
            "Looking up the snapshots of {} package(s) of {}",
            missing.len(),
            repo.url()
        );
        let client = http_client();
        let fetched: Vec<(String, Found)> = crate::utils::block_on(
            stream::iter(missing.iter())
                .map(|(package, versions)| {
                    let client = &client;
                    async move {
                        let res = fetch_history(client, repo, package, versions)
                            .await
                            .map_err(|e| e.to_string());
                        (package.to_string(), res)
                    }
                })
                .buffer_unordered(CONCURRENCY)
                .collect(),
        );
        for (package, res) in fetched {
            match res {
                Ok(found) => snaps.add(&package, found),
                Err(e) => debug!(
                    "Cannot get the history of {} from {}: {}",
                    package,
                    repo.url(),
                    e
                ),
            }
        }
        snaps.save(repo);
    }
    let mut out = HashMap::new();
    for (package, versions) in wanted {
        for version in versions {
            if let Some(s) = snaps.get(package, version) {
                out.insert((package.clone(), version.clone()), s.clone());
            }
        }
    }
    out
}

// ------------------------------------------------------------------------
// Snapshots of dates
// ------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct UrlAnswer {
    #[serde(default)]
    upsi: String,
}

/// The snapshot of `repo` at the start of `date`, `YYYY-MM-DD`, from the
/// `__api__/url` endpoint.
async fn fetch_dated(
    client: &reqwest::Client,
    repo: &MixedRepo,
    date: &str,
) -> Result<String, Box<dyn Error>> {
    let url = api_url(&repo.base, &["url"], &vec![])?;
    let body = serde_json::json!({
        "repo": repo.repo,
        "snapshot": format!("{}T00:00:00Z", date),
    });
    let req = crate::auth::api_request(client, reqwest::Method::POST, url.as_str()).json(&body);
    let (_, body) = crate::ppm::api::send(req).await?;
    let answer: UrlAnswer = serde_json::from_slice(&body)
        .map_err(|e| format!("Cannot parse Package Manager response from {}: {}", url, e))?;
    if !is_snapshot(&answer.upsi) || !answer.upsi.starts_with(date) {
        return Err(format!("Unexpected snapshot from {}: '{}'", url, answer.upsi).into());
    }
    Ok(answer.upsi)
}

/// The known snapshots of the dates of a mixed repository. Only past
/// dates are kept: the snapshot of today may still change.
#[derive(Debug, Default)]
struct DatedSnapshots {
    dates: BTreeMap<String, String>,
    changed: bool,
}

lazy_static::lazy_static! {
    /// The dated snapshots loaded in this process, by repository.
    static ref DATED: Mutex<HashMap<MixedRepo, DatedSnapshots>> = Mutex::new(HashMap::new());
}

fn dated_cache_path(repo: &MixedRepo) -> Option<PathBuf> {
    let dir = crate::cache::get_cache_dir().ok()?;
    Some(
        dir.join("p3m")
            .join("mixed")
            .join(format!("dates-{}.json", calculate_hash(&repo.url()))),
    )
}

/// Today, in UTC, `YYYY-MM-DD`.
fn today() -> String {
    jiff::Timestamp::now()
        .to_zoned(jiff::tz::TimeZone::UTC)
        .date()
        .to_string()
}

impl DatedSnapshots {
    fn load(repo: &MixedRepo) -> DatedSnapshots {
        let dates = dated_cache_path(repo)
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        DatedSnapshots {
            dates,
            changed: false,
        }
    }

    fn save(&mut self, repo: &MixedRepo) {
        if !self.changed {
            return;
        }
        let Some(path) = dated_cache_path(repo) else {
            return;
        };
        match serde_json::to_vec(&self.dates) {
            Ok(json) => {
                if let Err(e) = crate::utils::write_atomically(&path, &json) {
                    debug!("Cannot save the dated snapshots of {}: {}", repo.url(), e);
                }
                self.changed = false;
            }
            Err(e) => debug!(
                "Cannot serialize the dated snapshots of {}: {}",
                repo.url(),
                e
            ),
        }
    }
}

/// The snapshots of `repo` at the start of the days `dates`, `YYYY-MM-DD`,
/// see the module documentation. A date whose snapshot cannot be had is
/// left out.
pub fn dated_snapshots(repo: &MixedRepo, dates: &BTreeSet<String>) -> HashMap<String, String> {
    let mut loaded = DATED.lock().unwrap_or_else(|e| e.into_inner());
    let known = loaded
        .entry(repo.clone())
        .or_insert_with(|| DatedSnapshots::load(repo));
    let mut out: HashMap<String, String> = HashMap::new();
    let mut missing: Vec<&String> = vec![];
    for date in dates {
        match known.dates.get(date) {
            Some(s) => {
                out.insert(date.clone(), s.clone());
            }
            None => missing.push(date),
        }
    }
    if missing.is_empty() {
        return out;
    }
    debug!(
        "Looking up the snapshots of {} date(s) of {}",
        missing.len(),
        repo.url()
    );
    let client = http_client();
    let fetched: Vec<(String, Result<String, String>)> = crate::utils::block_on(
        stream::iter(missing)
            .map(|date| {
                let client = &client;
                async move {
                    let res = fetch_dated(client, repo, date)
                        .await
                        .map_err(|e| e.to_string());
                    (date.clone(), res)
                }
            })
            .buffer_unordered(CONCURRENCY)
            .collect(),
    );
    let today = today();
    for (date, res) in fetched {
        match res {
            Ok(snapshot) => {
                if date < today {
                    known.dates.insert(date.clone(), snapshot.clone());
                    known.changed = true;
                }
                out.insert(date, snapshot);
            }
            Err(e) => debug!(
                "Cannot get the snapshot of {} of {}: {}",
                date,
                repo.url(),
                e
            ),
        }
    }
    known.save(repo);
    out
}

// ------------------------------------------------------------------------
// URLs
// ------------------------------------------------------------------------

/// Whether `s` is a plain date, `YYYY-MM-DD`, which is not a snapshot of a
/// mixed repository: [`pin_lock`] replaces it with the snapshot of the date.
pub fn is_plain_date(s: &str) -> bool {
    lazy_static::lazy_static! {
        static ref RE: regex::Regex = regex::Regex::new(r"^\d{4}-\d{2}-\d{2}$").unwrap();
    }
    RE.is_match(s)
}

/// The snapshot segment of `url`, a URL of `repo`: the first segment after
/// the repository, or the one after `__linux__/<distro>`.
fn snapshot_of(repo: &MixedRepo, url: &str) -> Option<String> {
    let path = url.split('?').next()?;
    let rest = path.strip_prefix(&format!("{}/", repo.url()))?;
    let segs: Vec<&str> = rest.split('/').collect();
    let pos = if segs.first() == Some(&"__linux__") {
        2
    } else {
        0
    };
    segs.get(pos)
        .filter(|s| segs.len() > pos + 1 && is_snapshot(s))
        .map(|s| s.to_string())
}

/// Whether `s` is a snapshot in a URL of a mixed repository: `latest`, a
/// transaction id, a date, or a snapshot of the history API.
fn is_snapshot(s: &str) -> bool {
    lazy_static::lazy_static! {
        static ref RE: regex::Regex =
            regex::Regex::new(r"^(latest|\d+|\d{4}-\d{2}-\d{2}(\+[A-Za-z0-9_=-]+)?)$").unwrap();
    }
    RE.is_match(s)
}

/// `url`, a URL of the file of `version` of `package` in `repo`, at the
/// snapshot `snapshot`, see the module documentation. `url` may be at any
/// snapshot, and in `src/contrib/Archive/<package>`. `None` if `url` is not
/// a URL of `repo`.
pub fn pin_url(repo: &MixedRepo, url: &str, package: &str, snapshot: &str) -> Option<String> {
    let (path, query) = match url.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (url, None),
    };
    let rest = path.strip_prefix(&format!("{}/", repo.url()))?;
    let mut segs: Vec<&str> = rest.split('/').collect();
    // The snapshot is the first segment, or the one after
    // `__linux__/<distro>`.
    let pos = if segs.first() == Some(&"__linux__") {
        2
    } else {
        0
    };
    if segs.len() <= pos + 1 || !is_snapshot(segs[pos]) {
        return None;
    }
    segs[pos] = snapshot;
    // At its snapshot the version is current, so it is not archived.
    let n = segs.len();
    if n >= 3 && segs[n - 3] == "Archive" && segs[n - 2] == package {
        segs.drain(n - 3..n - 1);
    }
    let query = query.map(|q| format!("?{}", q)).unwrap_or_default();
    Some(format!("{}/{}{}", repo.url(), segs.join("/"), query))
}

/// The mixed repositories of the lock file `lock`, with their names, from
/// the types of its repositories.
fn mixed_repos(lock: &RprojLock) -> Vec<(String, MixedRepo)> {
    let mut out: Vec<(String, MixedRepo)> = lock
        .tool
        .rig
        .repositories
        .iter()
        .filter(|r| {
            matches!(
                r.repo_type,
                Some(RepoType::PpmMixedCranExternal | RepoType::PpmMixedCranExtendedOffline)
            )
        })
        .filter_map(|r| {
            let d = describe(r.url.as_deref()?, r.repo_type?);
            let repo = MixedRepo::new(d.ppm_base.as_deref()?, d.ppm_repo.as_deref()?);
            Some((r.name.clone(), repo))
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Lock the versions of the mixed repositories of `lock` at their
/// snapshots, see the module documentation, and record a version that does
/// not come from CRAN under the name of its repository. A URL at a plain
/// date is locked at the snapshot of the date, a URL at a snapshot of the
/// repository is kept, and the other URLs, at `latest` or a transaction,
/// are locked at the snapshot of their version from the history API. A URL
/// whose snapshot is not known is kept.
pub fn pin_lock(lock: &mut RprojLock) {
    for (name, repo) in mixed_repos(lock) {
        let prefix = format!("{}/", repo.url());
        let mut wanted: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for pkg in lock.targets.iter().flat_map(|t| t.packages.iter()) {
            if pkg.sources.iter().any(|s| s.starts_with(&prefix)) {
                let versions = wanted.entry(pkg.package.clone()).or_default();
                if !versions.contains(&pkg.version) {
                    versions.push(pkg.version.clone());
                }
            }
        }
        if wanted.is_empty() {
            continue;
        }
        let found = snapshots(&repo, &wanted);
        let dates: BTreeSet<String> = lock
            .targets
            .iter()
            .flat_map(|t| t.packages.iter())
            .flat_map(|p| p.sources.iter())
            .filter_map(|s| snapshot_of(&repo, s))
            .filter(|s| is_plain_date(s))
            .collect();
        let dated = if dates.is_empty() {
            HashMap::new()
        } else {
            dated_snapshots(&repo, &dates)
        };
        let mut unknown: HashSet<String> = HashSet::new();
        for pkg in lock.targets.iter_mut().flat_map(|t| t.packages.iter_mut()) {
            if !pkg.sources.iter().any(|s| s.starts_with(&prefix)) {
                continue;
            }
            let pin = found.get(&(pkg.package.clone(), pkg.version.clone()));
            match pin.and_then(|p| p.cran) {
                Some(true) => pkg.repository = None,
                Some(false) => pkg.repository = Some(name.clone()),
                None => {}
            }
            let mut sources: Vec<String> = vec![];
            for s in &pkg.sources {
                let snapshot = match snapshot_of(&repo, s) {
                    Some(seg) if is_plain_date(&seg) => dated.get(&seg).cloned(),
                    Some(seg) if seg.contains('+') => Some(seg),
                    Some(_) => pin.map(|p| p.snapshot.clone()),
                    None => None,
                };
                let s = match snapshot {
                    Some(snap) => pin_url(&repo, s, &pkg.package, &snap),
                    None => {
                        if s.starts_with(&prefix) {
                            unknown.insert(format!("{} {}", pkg.package, pkg.version));
                        }
                        None
                    }
                }
                .unwrap_or_else(|| s.clone());
                if !sources.contains(&s) {
                    sources.push(s);
                }
            }
            pkg.sources = sources;
        }
        if !unknown.is_empty() {
            let mut unknown: Vec<String> = unknown.into_iter().collect();
            unknown.sort();
            debug!(
                "No snapshot of {} in {}, keeping their URLs",
                unknown.join(", "),
                repo.url()
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all() -> MixedRepo {
        MixedRepo::new("http://localhost:4242/", "all")
    }

    #[test]
    fn snapshot_urls() {
        assert_eq!(
            snapshot_of_url("http://localhost:4242/all/2026-11-22+NTo5LGNyYW47OTA4MDlCRUY"),
            Some("2026-11-22+NTo5LGNyYW47OTA4MDlCRUY".to_string())
        );
        assert!(is_snapshot("2026-11-22+NTo5LGNyYW47OTA4MDlCRUY"));
        assert!(is_snapshot("latest"));
        assert!(is_snapshot("42"));
        assert!(!is_snapshot("src"));
    }

    #[test]
    fn urls_are_pinned_at_the_snapshot() {
        let snap = "2026-04-07+Y3JhbjszRTcwNTk3Mg";
        let pin = |url: &str, pkg: &str| pin_url(&all(), url, pkg, snap);
        let b = "http://localhost:4242/all";
        // Current and archived source packages.
        assert_eq!(
            pin(
                &format!("{}/latest/src/contrib/rlang_1.2.0.tar.gz", b),
                "rlang"
            ),
            Some(format!("{}/{}/src/contrib/rlang_1.2.0.tar.gz", b, snap))
        );
        assert_eq!(
            pin(
                &format!("{}/latest/src/contrib/Archive/rlang/rlang_1.2.0.tar.gz", b),
                "rlang"
            ),
            Some(format!("{}/{}/src/contrib/rlang_1.2.0.tar.gz", b, snap))
        );
        // A Git version at a transaction.
        assert_eq!(
            pin(
                &format!("{}/42/src/contrib/Archive/cli/cli_1.0.tar.gz", b),
                "cli"
            ),
            Some(format!("{}/{}/src/contrib/cli_1.0.tar.gz", b, snap))
        );
        // Binaries.
        assert_eq!(
            pin(
                &format!(
                    "{}/latest/bin/macosx/sonoma-arm64/contrib/4.6/rlang_1.2.0.tgz",
                    b
                ),
                "rlang"
            ),
            Some(format!(
                "{}/{}/bin/macosx/sonoma-arm64/contrib/4.6/rlang_1.2.0.tgz",
                b, snap
            ))
        );
        assert_eq!(
            pin(
                &format!(
                    "{}/__linux__/noble/42/src/contrib/cli_1.0.tar.gz?r_version=4.6&arch=x86_64",
                    b
                ),
                "cli"
            ),
            Some(format!(
                "{}/__linux__/noble/{}/src/contrib/cli_1.0.tar.gz?r_version=4.6&arch=x86_64",
                b, snap
            ))
        );
        // A directory called `Archive` of another package is kept.
        assert_eq!(
            pin(
                &format!("{}/latest/src/contrib/Archive/x/cli_1.0.tar.gz", b),
                "cli"
            ),
            Some(format!(
                "{}/{}/src/contrib/Archive/x/cli_1.0.tar.gz",
                b, snap
            ))
        );
        // Other repositories and URLs are not touched.
        assert_eq!(
            pin(
                "http://localhost:4242/cran/latest/src/contrib/x_1.tar.gz",
                "x"
            ),
            None
        );
        assert_eq!(pin(&format!("{}/src/contrib/x_1.tar.gz", b), "x"), None);
    }

    #[test]
    fn history_from_the_api() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());
        let snap = |date: &str, token: &str, v: &str| {
            serde_json::json!({
                "date": date,
                "snapshot_url": format!("{}/all/{}+{}", server.uri(), date, token),
                "latest_version": {
                    "version": v,
                    "sources": [{"source_id": 5, "source_name": "github", "source_type": "Git"}]
                }
            })
        };
        rt.block_on(
            Mock::given(method("GET"))
                .and(path("/__api__/repos/all/packages/cli/history"))
                .and(query_param("_page", "1"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "name": "cli",
                    "snapshots": [
                        snap("2026-11-22", "NTo5", "3.6.6.9000"),
                        {
                            "date": "2026-04-10",
                            "snapshot_url": format!("{}/all/2026-04-10+Y3Jh", server.uri()),
                            "latest_version": {
                                "version": "3.6.6",
                                "sources": [{"source_id": 1, "source_name": "cran", "source_type": "CRAN"}]
                            }
                        },
                        {
                            "date": "2026-01-01",
                            "snapshot_url": format!("{}/all/2026-01-01+Y3Jh", server.uri()),
                            "latest_version": {"version": "3.6.5"}
                        },
                        {"date": "2020-01-01", "snapshot_url": "", "latest_version": null}
                    ]
                })))
                .mount(&server),
        );
        let repo = MixedRepo::new(&server.uri(), "all");
        let client = http_client();
        let got = rt
            .block_on(fetch_history(&client, &repo, "cli", &[]))
            .unwrap();
        let pin = |s: &str, cran| Pin {
            snapshot: s.to_string(),
            cran,
        };
        assert_eq!(got.len(), 3);
        assert_eq!(got["3.6.6.9000"], pin("2026-11-22+NTo5", Some(false)));
        assert_eq!(got["3.6.6"], pin("2026-04-10+Y3Jh", Some(true)));
        assert_eq!(got["3.6.5"], pin("2026-01-01+Y3Jh", None));
    }

    #[test]
    fn snapshot_segments_of_urls() {
        let b = "http://localhost:4242/all";
        let seg = |u: &str| snapshot_of(&all(), u);
        assert_eq!(
            seg(&format!("{}/2026-04-05/src/contrib/x_1.tar.gz", b)),
            Some("2026-04-05".to_string())
        );
        assert_eq!(
            seg(&format!(
                "{}/__linux__/noble/2026-04-05+F9Hm1JIM/src/contrib/x_1.tar.gz?r_version=4.6",
                b
            )),
            Some("2026-04-05+F9Hm1JIM".to_string())
        );
        assert_eq!(seg(&format!("{}/src/contrib/x_1.tar.gz", b)), None);
        assert_eq!(
            seg("http://localhost:4242/cran/latest/src/contrib/x_1.tar.gz"),
            None
        );
        assert!(is_plain_date("2026-04-05"));
        assert!(!is_plain_date("2026-04-05+F9Hm1JIM"));
        assert!(!is_plain_date("latest"));
    }

    #[test]
    fn dated_snapshots_from_the_api() {
        use wiremock::matchers::{body_json, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());
        rt.block_on(
            Mock::given(method("POST"))
                .and(path("/__api__/url"))
                .and(body_json(serde_json::json!({
                    "repo": "all",
                    "snapshot": "2026-04-05T00:00:00Z"
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "upsi": "2026-04-05+F9Hm1JIM",
                    "example": format!("{}/all/2026-04-05+F9Hm1JIM", server.uri()),
                    "pins": []
                })))
                .mount(&server),
        );
        rt.block_on(
            Mock::given(method("POST"))
                .and(path("/__api__/url"))
                .and(body_json(serde_json::json!({
                    "repo": "all",
                    "snapshot": "2026-04-06T00:00:00Z"
                })))
                .respond_with(
                    ResponseTemplate::new(200).set_body_json(serde_json::json!({"upsi": ""})),
                )
                .mount(&server),
        );
        let repo = MixedRepo::new(&server.uri(), "all");
        let client = http_client();
        assert_eq!(
            rt.block_on(fetch_dated(&client, &repo, "2026-04-05"))
                .unwrap(),
            "2026-04-05+F9Hm1JIM"
        );
        assert!(rt
            .block_on(fetch_dated(&client, &repo, "2026-04-06"))
            .is_err());
    }

    #[test]
    fn mixed_repositories_of_a_lock_file() {
        use crate::rproj::LockRepository;
        let mut lock = RprojLock {
            version: crate::rproj::RPROJ_LOCK_VERSION,
            tool: Default::default(),
            targets: vec![],
        };
        let repo = |name: &str, url: &str, t: RepoType| LockRepository {
            name: name.to_string(),
            url: Some(url.to_string()),
            repo_type: Some(t),
            ..Default::default()
        };
        lock.tool.rig.repositories = vec![
            repo(
                "cran",
                "http://localhost:4242/all/latest",
                RepoType::PpmMixedCranExternal,
            ),
            repo(
                "other",
                "http://localhost:4242/mix/__linux__/noble/latest",
                RepoType::PpmMixedCranExtendedOffline,
            ),
            repo("git", "http://localhost:4242/git/latest", RepoType::PpmGit),
        ];
        assert_eq!(
            mixed_repos(&lock),
            vec![
                (
                    "cran".to_string(),
                    MixedRepo::new("http://localhost:4242", "all")
                ),
                (
                    "other".to_string(),
                    MixedRepo::new("http://localhost:4242", "mix")
                ),
            ]
        );
    }
}
