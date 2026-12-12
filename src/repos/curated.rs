//! The packages of a curated CRAN or Bioconductor repository of a Package
//! Manager (PPM) instance, a `ppm-curated-cran-external` or
//! `ppm-curated-bioc-external` repository.
//!
//! The metadata of these repositories comes from an external source, the
//! extended metadata of CRAN (`https://ppm.r-pkg.org/v1`) or of a
//! Bioconductor release (`https://ppm-bioc.r-pkg.org/v1/<version>`), which
//! has every package and version, not only the curated ones. This module
//! works out the curated packages and versions, from the repository itself,
//! and where to download them from:
//!
//! * The current state of the repository is its last transaction, `T`, from
//!   `<ppm>/__api__/repos/<repo>/transaction-dates`. A curated repository
//!   has no dated snapshots, only `latest`, transaction ids and pinned
//!   snapshots. A repository URL at a fixed transaction id `N` (a global
//!   id of the PPM instance) is at the last transaction of the repository
//!   up to `N`; this is what PPM serves for `N`. A pinned snapshot from the
//!   Setup page of PPM, `<date>+<base64>`, names the transaction of the
//!   source; a short alias of one, `<date>+<alias>`, is matched by its
//!   `PACKAGES` file. See [`transaction`].
//! * The current packages are in `<repo>/<T>/src/contrib/PACKAGES`, the
//!   archived ones in `<repo>/<T>/src/contrib/Meta/archive.rds`. For
//!   Bioconductor these are below `<repo>/<T>/packages/<version>/<subrepo>`,
//!   for each repository of the release. The curated versions are the ones
//!   in either. Both files are at a fixed transaction, so they are cached
//!   for good.
//! * The current versions download from `<repo>/<T>/<path>`, where `<path>`
//!   is the path of the extended metadata, with its date replaced by `T`.
//!   Archived source packages are in `src/contrib/Archive/<pkg>/`, archived
//!   CRAN Linux binaries in `bin/linux/<distro>-<arch>/<R version>/src/contrib/Archive/<pkg>/`.
//!   There are no archived macOS, Windows or Bioconductor binaries.
//!
//! A mixed repository, `ppm-mixed-cran-external`, with a CRAN or curated
//! CRAN source and Git or local sources, uses the same filter: Package
//! Manager serves each package from one source only, so the CRAN versions
//! of a package that comes from a Git source are not in the repository.
//! But a transaction of a mixed repository only has the packages of its Git
//! and local sources, and it has no plain dated snapshots, so the set is
//! read at `latest`, see [`CuratedRepo::latest`], and its files are cached
//! for [`TRANSACTION_TTL`]. A binary keeps the date of its build from the
//! extended metadata, which [`crate::repos::mixed::pin_lock`] turns into a
//! snapshot of the repository.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use log::debug;
use serde::{Deserialize, Serialize};

use crate::cache::get_cache_dir;
use crate::repos::cranlike_metadata::decompress_gzip_maybe;
use crate::repos::feed::CuratedRepo;
use crate::repos::offline::{fetch_optional, parse_archive_rds};
use crate::repos::protocol::BIOC_SUBREPOS;
use crate::utils::calculate_hash;

/// How long the last transaction of a curated repository is cached.
const TRANSACTION_TTL: Duration = Duration::from_secs(60 * 60);

impl CuratedRepo {
    /// The URL of the repository, without a snapshot.
    pub fn url(&self) -> String {
        format!("{}/{}", self.base, self.repo)
    }

    /// The display name of the repository.
    pub fn display_name(&self) -> String {
        match &self.bioc_version {
            Some(v) => format!("{} (Bioconductor {})", self.url(), v),
            None => self.url(),
        }
    }
}

/// The curated packages and versions of a repository, see the module
/// documentation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CuratedSet {
    /// The transaction the set is at, see [`transaction`], 0 for
    /// `latest`, see [`CuratedRepo::latest`].
    pub tran: i64,
    /// The URL of the repository, `<base>/<repo>`.
    url: String,
    /// The current versions, by package, with the URL of the `src/contrib`
    /// directory they are in.
    current: HashMap<String, HashMap<String, String>>,
    /// The archived versions, by package, with the URL of the `src/contrib`
    /// directory whose `Archive` they are in.
    archived: HashMap<String, HashMap<String, String>>,
}

impl CuratedSet {
    /// The set of repository `url` at transaction `tran`, from the
    /// `PACKAGES` and `archive.rds` files of its repositories, see
    /// [`CuratedSet::add`].
    pub fn new(url: &str, tran: i64) -> CuratedSet {
        CuratedSet {
            tran,
            url: url.trim_end_matches('/').to_string(),
            ..Default::default()
        }
    }

    /// Add the packages of the repository whose `src/contrib` is at
    /// `contrib`: `packages` is its `PACKAGES` file, `archive` its parsed
    /// `archive.rds`.
    pub fn add(
        &mut self,
        contrib: &str,
        packages: &[u8],
        archive: &std::collections::BTreeMap<String, Vec<crate::repos::offline::ArchivedVersion>>,
    ) -> Result<(), Box<dyn Error>> {
        let contrib = contrib.trim_end_matches('/');
        for para in crate::dcf::parse_dcf_reader(packages)?.iter() {
            let (Some(name), Some(version)) = (para.get("Package"), para.get("Version")) else {
                continue;
            };
            self.current
                .entry(name.trim().to_string())
                .or_default()
                .entry(version.trim().to_string())
                .or_insert_with(|| contrib.to_string());
        }
        for (name, versions) in archive {
            let entry = self.archived.entry(name.clone()).or_default();
            for v in versions {
                entry
                    .entry(v.version.clone())
                    .or_insert_with(|| contrib.to_string());
            }
        }
        Ok(())
    }

    /// Whether the repository has `version` of `package`, current or
    /// archived.
    pub fn allows(&self, package: &str, version: &str) -> bool {
        let has = |m: &HashMap<String, HashMap<String, String>>| {
            m.get(package).is_some_and(|v| v.contains_key(version))
        };
        has(&self.current) || has(&self.archived)
    }

    /// Whether `package` is a current package of the repository.
    pub fn is_current(&self, package: &str) -> bool {
        self.current.contains_key(package)
    }

    /// The names of all packages of the repository, current or archived.
    pub fn names(&self) -> HashSet<String> {
        self.current
            .keys()
            .chain(self.archived.keys())
            .cloned()
            .collect()
    }

    /// The download URL of the source package of `version` of `package`.
    pub fn source_url(&self, package: &str, version: &str) -> Option<String> {
        let file = format!("{}_{}.tar.gz", package, version);
        if let Some(contrib) = self.current.get(package).and_then(|v| v.get(version)) {
            return Some(format!("{}/{}", contrib, file));
        }
        let contrib = self.archived.get(package)?.get(version)?;
        Some(format!("{}/Archive/{}/{}", contrib, package, file))
    }

    /// The download URL of a binary package of `version` of `package`, from
    /// `url`, its URL in the extended metadata, resolved to this repository,
    /// see [`crate::repos::feed::resolve_download_url`]. `None` if the
    /// repository does not serve it.
    pub fn binary_url(&self, package: &str, version: &str, url: &str) -> Option<String> {
        let (url, query) = match url.split_once('?') {
            Some((u, q)) => (u, Some(q)),
            None => (url, None),
        };
        let rest = url.strip_prefix(&format!("{}/", self.url))?;
        let segs: Vec<&str> = rest.split('/').collect();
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
        // At `latest`, i.e. a mixed repository: keep the date of the build,
        // see `crate::repos::mixed::pin_lock`.
        if self.tran == 0 {
            if !self.allows(package, version) {
                return None;
            }
            let query = query.map(|q| format!("?{}", q)).unwrap_or_default();
            return Some(format!("{}/{}{}", self.url, segs.join("/"), query));
        }
        let tran = snapshot_name(self.tran);
        let query = query.map(|q| format!("?{}", q)).unwrap_or_default();

        let is_current = self
            .current
            .get(package)
            .is_some_and(|v| v.contains_key(version));
        if is_current {
            let mut segs = segs.clone();
            segs[pos] = &tran;
            return Some(format!("{}/{}{}", self.url, segs.join("/"), query));
        }
        if !self
            .archived
            .get(package)
            .is_some_and(|v| v.contains_key(version))
        {
            return None;
        }
        // Archived: only CRAN Linux binaries, at
        // `bin/linux/<distro>-<arch>/<R version>/src/contrib/<file>`.
        match &segs[pos..] {
            [_, "bin", "linux", platform, rver, "src", "contrib", file] if pos == 0 => {
                Some(format!(
                    "{}/{}/bin/linux/{}/{}/src/contrib/Archive/{}/{}{}",
                    self.url, tran, platform, rver, package, file, query
                ))
            }
            _ => None,
        }
    }
}

/// Whether `s` is a PPM snapshot in a URL: `latest`, a date or a
/// transaction id.
fn is_snapshot(s: &str) -> bool {
    s == "latest" || crate::repos::detect::is_fixed_snapshot(s)
}

// ------------------------------------------------------------------------
// Loading
// ------------------------------------------------------------------------

lazy_static::lazy_static! {
    /// The curated sets loaded in this process.
    static ref SETS: Mutex<HashMap<CuratedRepo, Arc<CuratedSet>>> = Mutex::new(HashMap::new());
}

/// The curated set of `repo`, loaded once per process.
pub fn load(repo: &CuratedRepo) -> Result<Arc<CuratedSet>, Box<dyn Error>> {
    if let Some(set) = SETS.lock().unwrap().get(repo) {
        return Ok(set.clone());
    }
    let tran = if repo.latest { 0 } else { transaction(repo)? };
    let set = Arc::new(load_at(repo, tran)?);
    SETS.lock().unwrap().insert(repo.clone(), set.clone());
    Ok(set)
}

/// The curated set of `repo` at transaction `tran`, or at `latest` if
/// `tran` is 0.
fn load_at(repo: &CuratedRepo, tran: i64) -> Result<CuratedSet, Box<dyn Error>> {
    let mut set = CuratedSet::new(&repo.url(), tran);
    let fetch = |url: &str| {
        if tran == 0 {
            fetch_recent(url)
        } else {
            fetch_cached(url)
        }
    };
    for (i, contrib) in contrib_urls(repo, tran).iter().enumerate() {
        // Only the first repository must have a `PACKAGES` file: the
        // other repositories of a Bioconductor release are often missing.
        let packages = match fetch(&format!("{}/PACKAGES.gz", contrib))? {
            Some(p) => Some(p),
            None => fetch(&format!("{}/PACKAGES", contrib))?,
        };
        let packages = match packages {
            Some(p) => decompress_gzip_maybe(p)?,
            None if i == 0 => bail!("Cannot download {}/PACKAGES", contrib),
            None => {
                debug!("No PACKAGES at {}", contrib);
                continue;
            }
        };
        let archive_url = format!("{}/Meta/archive.rds", contrib);
        let archive = match fetch(&archive_url)? {
            Some(bytes) => parse_archive_rds(&bytes)?,
            None => {
                debug!("No archived packages at {}", archive_url);
                Default::default()
            }
        };
        set.add(contrib, &packages, &archive)?;
    }
    debug!(
        "Curated repository {} at {}: {} current and {} archived packages",
        repo.display_name(),
        snapshot_name(tran),
        set.current.len(),
        set.archived.len()
    );
    Ok(set)
}

/// The URLs of the `src/contrib` directories of `repo` at transaction
/// `tran`, or at `latest` if `tran` is 0: one for CRAN, one per repository
/// of the release for Bioconductor, `bioc` first.
fn contrib_urls(repo: &CuratedRepo, tran: i64) -> Vec<String> {
    contrib_urls_at(repo, &format!("{}/{}", repo.url(), snapshot_name(tran)))
}

/// The same as [`contrib_urls`], below `root`, the URL of the repository
/// at a snapshot.
fn contrib_urls_at(repo: &CuratedRepo, root: &str) -> Vec<String> {
    match &repo.bioc_version {
        None => vec![format!("{}/src/contrib", root)],
        Some(v) => BIOC_SUBREPOS
            .iter()
            .map(|(_, sub)| format!("{}/packages/{}/{}/src/contrib", root, v, sub))
            .collect(),
    }
}

/// The snapshot of transaction `tran` in a URL: `latest` for 0.
fn snapshot_name(tran: i64) -> String {
    if tran == 0 {
        "latest".to_string()
    } else {
        tran.to_string()
    }
}

/// `url`, a file at `latest`, from the cache if it is younger than
/// [`TRANSACTION_TTL`], or downloaded and cached. If it cannot be
/// downloaded, an older cached copy is used. `None` if it does not exist.
fn fetch_recent(url: &str) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
    let path = cache_file(url)?;
    let age = std::fs::metadata(&path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|m| SystemTime::now().duration_since(m).ok());
    if age.is_some_and(|a| a < TRANSACTION_TTL) {
        if let Ok(bytes) = std::fs::read(&path) {
            debug!("{} from the cache", url);
            return Ok(Some(bytes).filter(|b| !b.is_empty()));
        }
    }
    let bytes = match fetch_optional(url) {
        Ok(b) => b,
        Err(e) => match std::fs::read(&path) {
            Ok(bytes) => {
                debug!("Using the cached copy of {}: {}", url, e);
                return Ok(Some(bytes).filter(|b| !b.is_empty()));
            }
            Err(_) => return Err(e),
        },
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, bytes.as_deref().unwrap_or(&[])).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
    Ok(bytes)
}

/// The cache file of `url`, a file at a fixed transaction.
fn cache_file(url: &str) -> Result<PathBuf, Box<dyn Error>> {
    let name = format!("{}-{}", calculate_hash(url), file_name(url));
    Ok(get_cache_dir()?.join("p3m").join("curated").join(name))
}

fn file_name(url: &str) -> &str {
    url.rsplit('/').next().unwrap_or("file")
}

/// `url`, a file at a fixed transaction, from the cache, or downloaded and
/// cached for good. `None` if it does not exist; this is cached as an empty
/// file.
pub(crate) fn fetch_cached(url: &str) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
    let path = cache_file(url)?;
    if let Ok(bytes) = std::fs::read(&path) {
        debug!("{} from the cache", url);
        return Ok(Some(bytes).filter(|b| !b.is_empty()));
    }
    let bytes = fetch_optional(url)?;
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp = path.with_extension("tmp");
    if std::fs::write(&tmp, bytes.as_deref().unwrap_or(&[])).is_ok() {
        let _ = std::fs::rename(&tmp, &path);
    }
    Ok(bytes)
}

/// The cached transactions of a repository.
#[derive(Debug, Serialize, Deserialize)]
struct CachedTransactions {
    transactions: Vec<Transaction>,
    /// Seconds since the epoch.
    checked: u64,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// The last transaction of `repo`, from the PPM API, cached for
/// [`TRANSACTION_TTL`]. If the API cannot be reached, an older cached value
/// is used.
pub fn latest_transaction(repo: &CuratedRepo) -> Result<i64, Box<dyn Error>> {
    match transactions(repo)?.iter().map(|t| t.transaction_id).max() {
        Some(t) if t > 0 => Ok(t),
        _ => bail!("Repository {} has no transactions", repo.display_name()),
    }
}

/// The transaction `repo` is at: its last transaction at `latest`,
/// otherwise the transaction of its fixed snapshot, see the module
/// documentation.
pub fn transaction(repo: &CuratedRepo) -> Result<i64, Box<dyn Error>> {
    let Some(snapshot) = repo.snapshot.as_deref().filter(|s| *s != "latest") else {
        return latest_transaction(repo);
    };
    let trans = transactions(repo)?;
    let n = match snapshot.parse::<i64>() {
        Ok(n) => n,
        Err(_) => match pinned_transaction(snapshot, &trans) {
            Some(n) => n,
            None => return alias_transaction(repo, snapshot, &trans),
        },
    };
    match at_or_before(&trans, n) {
        Some(t) => Ok(t),
        None => bail!(
            "Repository {} has no transaction at or before {}. If the lock file has \
             this transaction, run `rig proj lock --upgrade`",
            repo.display_name(),
            n
        ),
    }
}

/// The transaction to lock a curated Bioconductor repository `repo` of the
/// PPM instance at `base` at: the newest transaction of all of its
/// Bioconductor releases. Each release has its own source, with its own
/// transactions, and the transaction ids are global to the instance, so at
/// this transaction each release is at its own last transaction, see
/// [`transaction`]. This is also what PPM serves at `<repo>/<transaction>`.
pub fn bioc_lock_transaction(base: &str, repo: &str) -> Result<i64, Box<dyn Error>> {
    let mut last = None;
    for version in bioc_versions(base, repo)? {
        let curated = CuratedRepo {
            base: base.to_string(),
            repo: repo.to_string(),
            bioc_version: Some(version),
            ..Default::default()
        };
        let t = latest_transaction(&curated)?;
        last = last.max(Some(t));
    }
    match last {
        Some(t) => Ok(t),
        None => bail!("Repository {}/{} has no Bioconductor releases", base, repo),
    }
}

/// A source of a PPM repository, for [`bioc_versions`].
#[derive(Debug, Deserialize)]
struct BiocSource {
    #[serde(default)]
    bioc_version: String,
}

/// The cached Bioconductor releases of a repository.
#[derive(Debug, Serialize, Deserialize)]
struct CachedBiocVersions {
    versions: Vec<String>,
    /// Seconds since the epoch.
    checked: u64,
}

/// The Bioconductor releases of the curated Bioconductor repository `repo`
/// at `base`, one per source, from the PPM API, cached for
/// [`TRANSACTION_TTL`]. If the API cannot be reached, an older cached value
/// is used.
fn bioc_versions(base: &str, repo: &str) -> Result<Vec<String>, Box<dyn Error>> {
    let path = get_cache_dir()?.join("p3m").join("curated").join(format!(
        "bioc-versions-{}.json",
        calculate_hash(&format!("{}/{}", base, repo))
    ));
    let cached: Option<CachedBiocVersions> = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    if let Some(c) = &cached {
        if now().saturating_sub(c.checked) < TRANSACTION_TTL.as_secs() {
            return Ok(c.versions.clone());
        }
    }
    let fetched: Result<Vec<BiocSource>, Box<dyn Error>> = crate::utils::block_on(
        crate::ppm::api::get_at(base, &["repos", repo, "sources"], &vec![]),
    );
    match fetched {
        Ok(sources) => {
            let mut versions: Vec<String> = sources
                .into_iter()
                .map(|s| s.bioc_version)
                .filter(|v| !v.is_empty())
                .collect();
            versions.sort();
            versions.dedup();
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let c = CachedBiocVersions {
                versions,
                checked: now(),
            };
            if let Ok(json) = serde_json::to_vec(&c) {
                let _ = std::fs::write(&path, json);
            }
            Ok(c.versions)
        }
        Err(e) => match cached {
            Some(c) => {
                debug!("Using the cached Bioconductor releases of {}: {}", repo, e);
                Ok(c.versions)
            }
            None => Err(e),
        },
    }
}

/// The last of `transactions` up to transaction id `n`.
fn at_or_before(transactions: &[Transaction], n: i64) -> Option<i64> {
    transactions
        .iter()
        .map(|t| t.transaction_id)
        .filter(|&t| t > 0 && t <= n)
        .max()
}

/// The transaction of a pinned snapshot, `<date>+<base64>`, where the
/// base64 part (URL alphabet, no padding) is
/// `<source>:<transaction>[,<source>:<transaction>...];<CRC>`. The pin of
/// the source of `transactions`, or the only pin if the source ids are
/// not known. `None` for a short alias, that is not base64 of this form.
fn pinned_transaction(snapshot: &str, transactions: &[Transaction]) -> Option<i64> {
    use base64::Engine;
    let (_, encoded) = snapshot.split_once('+')?;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(encoded.trim_end_matches('='))
        .ok()?;
    let decoded = String::from_utf8(bytes).ok()?;
    let (pins, _crc) = decoded.split_once(';')?;
    let pins: Vec<(i64, i64)> = pins
        .split(',')
        .map(|p| {
            let (src, tran) = p.split_once(':')?;
            Some((src.parse().ok()?, tran.parse().ok()?))
        })
        .collect::<Option<_>>()?;
    let sources: HashSet<i64> = transactions
        .iter()
        .map(|t| t.source_id)
        .filter(|&s| s > 0)
        .collect();
    let mine: Vec<i64> = pins
        .iter()
        .filter(|(src, _)| sources.contains(src))
        .map(|(_, t)| *t)
        .collect();
    match (mine.as_slice(), pins.as_slice()) {
        ([t], _) => Some(*t),
        ([], [(_, t)]) => Some(*t),
        _ => None,
    }
}

/// How many transactions to compare the `PACKAGES` file of a snapshot
/// alias with.
const MAX_ALIAS_TRANSACTIONS: usize = 50;

/// The transaction of a short alias of a pinned snapshot, `<date>+<alias>`.
/// The alias cannot be decoded without admin access to PPM, so it is the
/// newest transaction whose `PACKAGES` file is the same as the alias's.
fn alias_transaction(
    repo: &CuratedRepo,
    snapshot: &str,
    transactions: &[Transaction],
) -> Result<i64, Box<dyn Error>> {
    let first = |root: &str| {
        let contrib = &contrib_urls_at(repo, root)[0];
        format!("{}/PACKAGES", contrib)
    };
    let url = first(&format!("{}/{}", repo.url(), snapshot));
    let Some(want) = fetch_cached(&url)? else {
        bail!("Cannot download {}", url);
    };
    for t in transactions
        .iter()
        .rev()
        .filter(|t| t.transaction_id > 0)
        .take(MAX_ALIAS_TRANSACTIONS)
    {
        let url = first(&format!("{}/{}", repo.url(), t.transaction_id));
        if fetch_cached(&url)?.as_deref() == Some(want.as_slice()) {
            debug!(
                "Snapshot {} of {} is transaction {}",
                snapshot,
                repo.display_name(),
                t.transaction_id
            );
            return Ok(t.transaction_id);
        }
    }
    bail!(
        "Cannot find the transaction of snapshot {} of repository {}",
        snapshot,
        repo.display_name()
    )
}

/// The transactions of `repo`, from the PPM API, oldest first, cached for
/// [`TRANSACTION_TTL`]. If the API cannot be reached, an older cached value
/// is used.
pub fn transactions(repo: &CuratedRepo) -> Result<Vec<Transaction>, Box<dyn Error>> {
    let path = get_cache_dir()?.join("p3m").join("curated").join(format!(
        "transactions-{}.json",
        calculate_hash(&repo.display_name())
    ));
    let cached: Option<CachedTransactions> = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok());
    if let Some(c) = &cached {
        if now().saturating_sub(c.checked) < TRANSACTION_TTL.as_secs() {
            return Ok(c.transactions.clone());
        }
    }
    match fetch_transactions(repo) {
        Ok(transactions) => {
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let c = CachedTransactions {
                transactions,
                checked: now(),
            };
            if let Ok(json) = serde_json::to_vec(&c) {
                let _ = std::fs::write(&path, json);
            }
            Ok(c.transactions)
        }
        Err(e) => match cached {
            Some(c) => {
                debug!(
                    "Using the cached transactions of {}: {}",
                    repo.display_name(),
                    e
                );
                Ok(c.transactions)
            }
            None => Err(e),
        },
    }
}

/// One transaction of a repository, from the PPM API.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Transaction {
    #[serde(default)]
    pub transaction_id: i64,
    /// The id of the source of the transaction.
    #[serde(default)]
    pub source_id: i64,
    /// The time of the transaction, e.g. `2026-04-27T00:00:00Z`.
    #[serde(default)]
    pub date: String,
}

impl Transaction {
    /// The UTC date of the transaction, `YYYY-MM-DD`.
    pub fn day(&self) -> &str {
        self.date.get(..10).unwrap_or(&self.date)
    }
}

/// The transactions of `repo`, from the PPM API, oldest first.
fn fetch_transactions(repo: &CuratedRepo) -> Result<Vec<Transaction>, Box<dyn Error>> {
    let q = match &repo.bioc_version {
        Some(v) => crate::ppm::api::query(&[("bioc_version", v.as_str())]),
        None => vec![],
    };
    let mut trans: Vec<Transaction> = crate::utils::block_on(crate::ppm::api::get_at(
        &repo.base,
        &["repos", &repo.repo, "transaction-dates"],
        &q,
    ))?;
    trans.retain(|t| t.transaction_id > 0);
    trans.sort_by_key(|t| t.transaction_id);
    Ok(trans)
}

/// The transactions of `transactions` (oldest first) to look for a version
/// published on `published` (`YYYY-MM-DD`) in, at most `max` of them: the
/// ones on or after that day, up to and including `last`, the transaction
/// the feed is built at. A version is added to a curated repository after
/// it was published.
pub fn transactions_after(
    transactions: &[Transaction],
    published: &str,
    last: i64,
    max: usize,
) -> Vec<i64> {
    transactions
        .iter()
        .filter(|t| t.transaction_id <= last && t.day() >= published)
        .take(max)
        .map(|t| t.transaction_id)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repos::offline::ArchivedVersion;
    use std::collections::BTreeMap;

    const PACKAGES: &str = "Package: cli\nVersion: 3.6.6\n\n\
        Package: Matrix\nVersion: 1.7-4\n\n\
        Package: Matrix\nVersion: 1.7-4\n\n";

    fn archive(x: &[(&str, &[&str])]) -> BTreeMap<String, Vec<ArchivedVersion>> {
        x.iter()
            .map(|(name, vers)| {
                (
                    name.to_string(),
                    vers.iter()
                        .map(|v| ArchivedVersion {
                            version: v.to_string(),
                            published: 0,
                        })
                        .collect(),
                )
            })
            .collect()
    }

    fn cran_set() -> CuratedSet {
        let mut set = CuratedSet::new("http://localhost:4242/curated-cran", 22);
        set.add(
            "http://localhost:4242/curated-cran/22/src/contrib",
            PACKAGES.as_bytes(),
            &archive(&[("cli", &["3.6.4", "3.6.5"]), ("Matrix", &["1.7-3"])]),
        )
        .unwrap();
        set
    }

    #[test]
    fn allows_current_and_archived_versions() {
        let set = cran_set();
        assert!(set.allows("cli", "3.6.6"));
        assert!(set.allows("cli", "3.6.5"));
        assert!(set.allows("Matrix", "1.7-4"));
        assert!(set.allows("Matrix", "1.7-3"));
        // A gap, and a package that is not curated.
        assert!(!set.allows("cli", "3.6.3"));
        assert!(!set.allows("zoo", "1.8-12"));
        assert!(set.is_current("cli"));
        assert!(!set.is_current("zoo"));
        let mut names: Vec<String> = set.names().into_iter().collect();
        names.sort();
        assert_eq!(names, vec!["Matrix".to_string(), "cli".to_string()]);
    }

    #[test]
    fn archived_only_package() {
        let mut set = CuratedSet::new("http://x/r", 3);
        set.add(
            "http://x/r/3/src/contrib",
            b"",
            &archive(&[("old", &["1.0"])]),
        )
        .unwrap();
        assert!(set.allows("old", "1.0"));
        assert!(!set.is_current("old"));
        assert_eq!(
            set.source_url("old", "1.0").as_deref(),
            Some("http://x/r/3/src/contrib/Archive/old/old_1.0.tar.gz")
        );
    }

    #[test]
    fn source_urls() {
        let set = cran_set();
        assert_eq!(
            set.source_url("cli", "3.6.6").as_deref(),
            Some("http://localhost:4242/curated-cran/22/src/contrib/cli_3.6.6.tar.gz")
        );
        assert_eq!(
            set.source_url("cli", "3.6.5").as_deref(),
            Some("http://localhost:4242/curated-cran/22/src/contrib/Archive/cli/cli_3.6.5.tar.gz")
        );
        assert_eq!(set.source_url("cli", "3.6.3"), None);
    }

    #[test]
    fn binary_urls_of_current_versions() {
        let set = cran_set();
        let base = "http://localhost:4242/curated-cran";
        for (path, want) in [
            (
                "2026-04-27/bin/macosx/big-sur-arm64/contrib/4.5/cli_3.6.6.tgz",
                "22/bin/macosx/big-sur-arm64/contrib/4.5/cli_3.6.6.tgz",
            ),
            (
                "2026-04-27/bin/windows/contrib/4.5/cli_3.6.6.zip",
                "22/bin/windows/contrib/4.5/cli_3.6.6.zip",
            ),
            (
                "2026-04-27/bin/linux/jammy-x86_64/4.5/src/contrib/cli_3.6.6.tar.gz",
                "22/bin/linux/jammy-x86_64/4.5/src/contrib/cli_3.6.6.tar.gz",
            ),
            (
                "__linux__/noble/2026-04-27/src/contrib/cli_3.6.6.tar.gz?r_version=4.5&arch=x86_64",
                "__linux__/noble/22/src/contrib/cli_3.6.6.tar.gz?r_version=4.5&arch=x86_64",
            ),
        ] {
            assert_eq!(
                set.binary_url("cli", "3.6.6", &format!("{}/{}", base, path)),
                Some(format!("{}/{}", base, want)),
                "{}",
                path
            );
        }
        // Another repository, or no snapshot in the path.
        assert_eq!(
            set.binary_url(
                "cli",
                "3.6.6",
                "https://p3m.dev/cran/2026-04-27/bin/windows/contrib/4.5/cli_3.6.6.zip"
            ),
            None
        );
        assert_eq!(
            set.binary_url("cli", "3.6.6", &format!("{}/bin/x.zip", base)),
            None
        );
    }

    #[test]
    fn binary_urls_of_archived_versions() {
        let set = cran_set();
        let base = "http://localhost:4242/curated-cran";
        assert_eq!(
            set.binary_url(
                "cli",
                "3.6.5",
                &format!(
                    "{}/2025-04-23/bin/linux/jammy-x86_64/4.5/src/contrib/cli_3.6.5.tar.gz",
                    base
                )
            ),
            Some(format!(
                "{}/22/bin/linux/jammy-x86_64/4.5/src/contrib/Archive/cli/cli_3.6.5.tar.gz",
                base
            ))
        );
        // No archived macOS, Windows, or `__linux__` binaries.
        for path in [
            "2025-04-23/bin/macosx/big-sur-arm64/contrib/4.5/cli_3.6.5.tgz",
            "2025-04-23/bin/windows/contrib/4.5/cli_3.6.5.zip",
            "__linux__/noble/2025-04-23/src/contrib/cli_3.6.5.tar.gz?r_version=4.5",
        ] {
            assert_eq!(
                set.binary_url("cli", "3.6.5", &format!("{}/{}", base, path)),
                None,
                "{}",
                path
            );
        }
        // Not curated at all.
        assert_eq!(
            set.binary_url(
                "cli",
                "3.6.3",
                &format!("{}/2025-01-01/bin/windows/contrib/4.5/cli_3.6.3.zip", base)
            ),
            None
        );
    }

    #[test]
    fn bioc_urls() {
        let repo = CuratedRepo {
            base: "http://localhost:4242".to_string(),
            repo: "curated-bioc".to_string(),
            bioc_version: Some("3.23".to_string()),
            ..Default::default()
        };
        let contribs = contrib_urls(&repo, 25);
        assert_eq!(
            contribs[0],
            "http://localhost:4242/curated-bioc/25/packages/3.23/bioc/src/contrib"
        );
        assert_eq!(contribs.len(), BIOC_SUBREPOS.len());

        let mut set = CuratedSet::new(&repo.url(), 25);
        set.add(
            &contribs[0],
            b"Package: limma\nVersion: 3.68.5\n",
            &archive(&[("limma", &["3.68.4"])]),
        )
        .unwrap();
        assert_eq!(
            set.source_url("limma", "3.68.4").as_deref(),
            Some(
                "http://localhost:4242/curated-bioc/25/packages/3.23/bioc/src/contrib/Archive/limma/limma_3.68.4.tar.gz"
            )
        );
        let base = "http://localhost:4242/curated-bioc";
        assert_eq!(
            set.binary_url(
                "limma",
                "3.68.5",
                &format!(
                    "{}/__linux__/noble/2026-04-27/packages/3.23/bioc/src/contrib/limma_3.68.5.tar.gz?r_version=4.6",
                    base
                )
            ),
            Some(format!(
                "{}/__linux__/noble/25/packages/3.23/bioc/src/contrib/limma_3.68.5.tar.gz?r_version=4.6",
                base
            ))
        );
        // No archived Bioconductor binaries.
        assert_eq!(
            set.binary_url(
                "limma",
                "3.68.4",
                &format!(
                    "{}/2026-01-01/packages/3.23/bioc/bin/windows/contrib/4.6/limma_3.68.4.zip",
                    base
                )
            ),
            None
        );
    }

    #[test]
    fn parses_archive_rds_fixture() {
        let data = std::fs::read("tests/fixtures/offline/archive.rds").unwrap();
        let archive = parse_archive_rds(&data).unwrap();
        let mut set = CuratedSet::new("http://x/r", 1);
        set.add("http://x/r/1/src/contrib", b"", &archive).unwrap();
        let (name, versions) = archive.iter().next().unwrap();
        assert!(set.allows(name, &versions[0].version));
    }

    #[test]
    fn latest_transaction_from_the_api() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());
        rt.block_on(
            Mock::given(method("GET"))
                .and(path("/__api__/repos/curated-bioc/transaction-dates"))
                .and(query_param("bioc_version", "3.23"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"transaction_id": 25, "date": "2026-04-27T00:00:00Z"},
                    {"transaction_id": 7, "date": "2026-01-01T00:00:00Z"}
                ])))
                .mount(&server),
        );
        let repo = CuratedRepo {
            base: server.uri(),
            repo: "curated-bioc".to_string(),
            bioc_version: Some("3.23".to_string()),
            ..Default::default()
        };
        let trans = fetch_transactions(&repo).unwrap();
        assert_eq!(
            trans.iter().map(|t| t.transaction_id).collect::<Vec<_>>(),
            vec![7, 25]
        );
        assert_eq!(trans[1].day(), "2026-04-27");
    }

    #[test]
    fn transactions_after_publication() {
        let t = |id: i64, date: &str| Transaction {
            transaction_id: id,
            date: format!("{}T10:00:00Z", date),
            ..Default::default()
        };
        let trans = vec![
            t(3, "2025-01-10"),
            t(5, "2025-03-01"),
            t(9, "2025-03-01"),
            t(12, "2025-06-30"),
            t(20, "2026-01-01"),
        ];
        assert_eq!(
            transactions_after(&trans, "2025-03-01", 20, 10),
            vec![5, 9, 12, 20]
        );
        // Not after the transaction of the feed, and at most `max`.
        assert_eq!(
            transactions_after(&trans, "2025-03-01", 12, 10),
            vec![5, 9, 12]
        );
        assert_eq!(transactions_after(&trans, "2025-01-01", 20, 2), vec![3, 5]);
        assert!(transactions_after(&trans, "2026-02-01", 20, 10).is_empty());
    }

    #[test]
    fn transaction_at_or_before() {
        let t = |id: i64| Transaction {
            transaction_id: id,
            source_id: 16,
            ..Default::default()
        };
        let trans = vec![t(60), t(63), t(66), t(69)];
        assert_eq!(at_or_before(&trans, 69), Some(69));
        assert_eq!(at_or_before(&trans, 65), Some(63));
        assert_eq!(at_or_before(&trans, 1000), Some(69));
        assert_eq!(at_or_before(&trans, 59), None);
    }

    #[test]
    fn pinned_snapshot_transaction() {
        use base64::Engine;
        let enc = |s: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(s);
        let t = |id: i64, source_id: i64| Transaction {
            transaction_id: id,
            source_id,
            ..Default::default()
        };
        let trans = vec![t(60, 16), t(69, 16)];
        // From a real PPM: `16:69;541A7C59`.
        assert_eq!(
            pinned_transaction("2026-12-11+MTY6Njk7NTQxQTdDNTk", &trans),
            Some(69)
        );
        // The pin of our source, among others.
        let s = format!("2026-12-11+{}", enc("3:100,16:63;ABCD"));
        assert_eq!(pinned_transaction(&s, &trans), Some(63));
        // The only pin, if the sources are not known.
        let unknown = vec![t(60, 0)];
        let s = format!("2026-12-11+{}", enc("16:63;ABCD"));
        assert_eq!(pinned_transaction(&s, &unknown), Some(63));
        // Several pins, none of ours.
        let s = format!("2026-12-11+{}", enc("3:100,4:63;ABCD"));
        assert_eq!(pinned_transaction(&s, &trans), None);
        // A short alias.
        assert_eq!(pinned_transaction("2026-11-21+qpaS1KXL", &trans), None);
        assert_eq!(pinned_transaction("63", &trans), None);
    }

    #[test]
    fn snapshot_segments() {
        assert!(is_snapshot("latest"));
        assert!(is_snapshot("63"));
        assert!(is_snapshot("2026-04-27"));
        assert!(is_snapshot("2026-12-11+MTY6Njk7NTQxQTdDNTk"));
        assert!(!is_snapshot("src"));
    }

    #[test]
    fn bioc_lock_transaction_is_the_newest_of_all_releases() {
        use wiremock::matchers::{method, path, query_param};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());
        rt.block_on(
            Mock::given(method("GET"))
                .and(path("/__api__/repos/cb/sources"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                    {"id": 7, "type": 15, "bioc_version": "3.23"},
                    {"id": 9, "type": 15, "bioc_version": "3.22"}
                ])))
                .mount(&server),
        );
        for (v, trans) in [("3.23", vec![25, 40]), ("3.22", vec![30])] {
            let body: Vec<serde_json::Value> = trans
                .iter()
                .map(|t| serde_json::json!({"transaction_id": t, "date": "2026-11-27T00:00:00Z"}))
                .collect();
            rt.block_on(
                Mock::given(method("GET"))
                    .and(path("/__api__/repos/cb/transaction-dates"))
                    .and(query_param("bioc_version", v))
                    .respond_with(ResponseTemplate::new(200).set_body_json(body))
                    .mount(&server),
            );
        }
        assert_eq!(bioc_lock_transaction(&server.uri(), "cb").unwrap(), 40);

        // Each release at its own last transaction up to it.
        let at = |v: &str, snapshot: &str| CuratedRepo {
            base: server.uri(),
            repo: "cb".to_string(),
            bioc_version: Some(v.to_string()),
            snapshot: Some(snapshot.to_string()),
            ..Default::default()
        };
        assert_eq!(transaction(&at("3.23", "40")).unwrap(), 40);
        assert_eq!(transaction(&at("3.22", "40")).unwrap(), 30);
        assert_eq!(transaction(&at("3.23", "35")).unwrap(), 25);
        assert!(transaction(&at("3.22", "29")).is_err());
    }
}
