//! Binary packages of a `ppm-cran-extended-offline` repository.
//!
//! Without CRAN's extended metadata there is no per-package binary index
//! (`binaries/<pkg>.tsv.zst`, see [`crate::repos::binaries`]), and PPM's API
//! only knows about the binaries of the current version of a package. But
//! PPM serves the binaries of older versions at snapshot URLs, e.g.
//! `<repo>/2023-02-01/bin/windows/contrib/4.5/cli_3.6.0.zip`, and every
//! response says whether it is a binary or not, in the `X-Package-Type`
//! header.
//!
//! The binary index lists one build per version, platform and R version
//! for every date when one of the `LinkingTo` dependencies (transitively)
//! of the package got a new version, because PPM builds the package again
//! then. A snapshot date picks the build: the one compiled against the
//! `LinkingTo` versions that were current on that date. This loader makes
//! the same list from the source metadata of the feed: for each version, it
//! splits the time the version was current at the dates a `LinkingTo`
//! dependency changed, and makes one candidate per part, at the last day of
//! the part, with the `LinkingTo` versions of that part. Then it asks PPM
//! about each candidate, with a `HEAD` request, and keeps the ones that are
//! binaries. The answers are kept in the metadata database.
//!
//! Only versions that were current after PPM's first snapshot have
//! candidates, because PPM has no binaries of older ones. Each candidate
//! costs one `HEAD` request, the first time.
//!
//! The same works for a `ppm-bioc-extended-offline` feed, for the
//! packages of its `bioc` repository, from Bioconductor 3.23: PPM has no
//! binaries of the data packages and of older releases. The Linux binaries
//! of Bioconductor are only at `__linux__/<distro>/<snapshot>/...` URLs,
//! see [`binary_url`].
//!
//! A curated repository, `ppm-curated-cran-extended-offline` or
//! `ppm-curated-bioc-extended-offline`, has no dated snapshots. Its feed is
//! built at its last transaction `T`, see [`crate::repos::offline`], and it
//! has the binaries of the current versions at `T`, and the Linux binaries
//! of the archived CRAN versions, in `src/contrib/Archive`, see
//! [`curated_candidates`] and [`curated_binary_url`]. There are no binaries
//! of archived macOS, Windows or Bioconductor versions.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::time::Duration;

use futures::stream::StreamExt;
use log::debug;
use rusqlite::{params, Connection, OptionalExtension};

use crate::dcf::{PackageDependencies, RDepType, RPackageVersion};
use crate::repos::binaries::loader::{cranlike_binary_layout, BinaryTarget};
use crate::repos::cranlike_metadata::open_metadata_db;
use crate::repos::feed::{MetadataFeed, OfflineSource};
use crate::repos::offline::{bioc_subrepo_of, feed_snapshot, is_build_dependency, FIRST_SNAPSHOT};
use crate::solver::{is_base_package, BinaryArtifact, BinaryIndexLoader, PackageArtifacts};
use crate::utils::{http_client, http_client_builder};

/// The first Bioconductor release that PPM has binaries of.
const FIRST_BIOC_BINARY_RELEASE: (u32, u32) = (3, 23);

/// The Bioconductor repository that PPM has binaries of.
const BIOC_BINARY_SUBREPO: &str = "bioc";

/// Whether PPM has binaries of the packages of `source`, see
/// [`FIRST_BIOC_BINARY_RELEASE`].
fn has_binaries(source: &OfflineSource) -> bool {
    let Some(v) = &source.bioc_version else {
        return true;
    };
    let mut parts = v.split('.').map(|p| p.parse::<u32>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(major), Some(minor)) => (major, minor) >= FIRST_BIOC_BINARY_RELEASE,
        _ => false,
    }
}

/// How deep the `LinkingTo` closure goes.
const MAX_DEPTH: usize = 8;

/// How many `HEAD` requests are in flight at once.
const CONCURRENCY: usize = 16;

/// How long the answer for a URL that is not a binary is kept. PPM may
/// build the binary later. A binary stays a binary.
const NEGATIVE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// One version of a package in the feed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FeedVersion {
    pub version: RPackageVersion,
    /// The first snapshot with this version, `YYYY-MM-DD`, if known.
    pub snapshot: Option<String>,
    /// The `LinkingTo` dependencies.
    pub linkingto: Vec<String>,
    /// The hash of the source package, the `Id` of ALLPACKAGES.
    pub id: Option<String>,
    /// For a Bioconductor feed, the repository of the version, e.g. `bioc`,
    /// see [`crate::repos::feed::OfflineSource::subrepos`].
    pub subrepo: Option<String>,
    /// Whether the version is archived, its source package is in
    /// `src/contrib/Archive`.
    pub archived: bool,
}

/// One candidate build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub version: RPackageVersion,
    /// `latest` or a date.
    pub snapshot: String,
    /// The first day of the build, `YYYY-MM-DD`: the day the version or a
    /// version of its `LinkingTo` closure was published, the date of the
    /// build in CRAN's binary index. A mixed repository locks a build at the
    /// snapshot of this date, see [`crate::repos::mixed`]. For a curated
    /// repository the same as `snapshot`.
    pub start: String,
    /// The `LinkingTo` closure, with the versions and their `Id`s.
    pub linkingto: Vec<(String, RPackageVersion, String)>,
}

/// The versions of the packages of the feed, sorted by first snapshot.
pub trait FeedVersions {
    fn versions(&self, package: &str) -> Vec<FeedVersion>;
}

/// The version of `versions` (sorted by snapshot) current on `date`, the
/// last one whose snapshot is on or before it. `None` for `date` means
/// today.
fn current_at<'a>(versions: &'a [FeedVersion], date: Option<&str>) -> Option<&'a FeedVersion> {
    match date {
        None => versions.last(),
        Some(d) => versions
            .iter()
            .rev()
            .find(|v| v.snapshot.as_deref().is_some_and(|s| s <= d)),
    }
}

/// The `LinkingTo` closure of `linkingto` on `date`: each package with the
/// version that was current then.
fn closure_at(
    feed: &dyn FeedVersions,
    cache: &mut HashMap<String, Vec<FeedVersion>>,
    linkingto: &[String],
    date: Option<&str>,
) -> Vec<(String, FeedVersion)> {
    let mut out: Vec<(String, FeedVersion)> = vec![];
    let mut todo: Vec<(String, usize)> = linkingto.iter().map(|p| (p.clone(), 0)).collect();
    while let Some((pkg, depth)) = todo.pop() {
        if is_base_package(&pkg) || out.iter().any(|(p, _)| *p == pkg) || depth > MAX_DEPTH {
            continue;
        }
        let versions = cache
            .entry(pkg.clone())
            .or_insert_with(|| feed.versions(&pkg));
        let Some(v) = current_at(versions, date).cloned() else {
            continue;
        };
        for lt in &v.linkingto {
            todo.push((lt.clone(), depth + 1));
        }
        out.push((pkg, v));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// The day before `date`.
fn day_before(date: &str) -> Option<String> {
    let d: jiff::civil::Date = date.parse().ok()?;
    d.yesterday().ok().map(|d| d.to_string())
}

/// The candidate builds of `package`, newest version first.
pub fn candidates(feed: &dyn FeedVersions, package: &str) -> Vec<Candidate> {
    let mut cache: HashMap<String, Vec<FeedVersion>> = HashMap::new();
    let versions = feed.versions(package);
    cache.insert(package.to_string(), versions.clone());
    let mut out = vec![];

    for (idx, v) in versions.iter().enumerate().rev() {
        // The version is current from its snapshot to the next version's.
        let start = v.snapshot.clone();
        let end = versions.get(idx + 1).and_then(|n| n.snapshot.clone());
        let is_current = idx + 1 == versions.len();
        if end.as_deref().is_some_and(|e| e <= FIRST_SNAPSHOT) {
            continue;
        }

        // The dates in the window when the closure may change.
        let in_window = |d: &str| {
            start.as_deref().is_none_or(|s| d > s) && end.as_deref().is_none_or(|e| d < e)
        };
        let mut dates: BTreeSet<String> = BTreeSet::new();
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut frontier: Vec<Option<String>> = vec![start.clone()];
        while let Some(at) = frontier.pop() {
            for (pkg, _) in closure_at(feed, &mut cache, &v.linkingto, at.as_deref()) {
                if !seen.insert(pkg.clone()) {
                    continue;
                }
                for fv in cache.get(&pkg).into_iter().flatten() {
                    if let Some(s) = fv.snapshot.as_deref().filter(|s| in_window(s)) {
                        if dates.insert(s.to_string()) {
                            frontier.push(Some(s.to_string()));
                        }
                    }
                }
            }
        }

        // The parts of the window, newest first, each with the snapshot of
        // its last day.
        let mut starts: Vec<Option<String>> = vec![start.clone()];
        starts.extend(dates.into_iter().map(Some));
        let mut builds: Vec<Candidate> = vec![];
        for (i, part_start) in starts.iter().enumerate().rev() {
            let next = starts.get(i + 1).cloned().flatten().or(end.clone());
            let snapshot = match &next {
                None if is_current => "latest".to_string(),
                None => continue,
                Some(n) => {
                    let last = day_before(n).unwrap_or_else(|| n.clone());
                    match part_start {
                        Some(s) if last.as_str() < s.as_str() => s.clone(),
                        _ => last,
                    }
                }
            };
            if snapshot != "latest" && snapshot.as_str() < FIRST_SNAPSHOT {
                continue;
            }
            let at = if snapshot == "latest" {
                None
            } else {
                Some(snapshot.as_str())
            };
            let linkingto: Vec<(String, RPackageVersion, String)> =
                closure_at(feed, &mut cache, &v.linkingto, at)
                    .into_iter()
                    .map(|(p, fv)| (p, fv.version, fv.id.unwrap_or_default()))
                    .collect();
            // Two parts with the same closure are the same build.
            if builds.iter().any(|b| b.linkingto == linkingto) {
                continue;
            }
            let start = match part_start {
                Some(s) if s.as_str() >= FIRST_SNAPSHOT => s.clone(),
                Some(_) => FIRST_SNAPSHOT.to_string(),
                None => snapshot.clone(),
            };
            builds.push(Candidate {
                version: v.version.clone(),
                snapshot,
                start,
                linkingto,
            });
        }
        out.extend(builds);
    }
    out
}

/// The candidate builds of `package` of a curated repository whose feed is
/// built at transaction `tran`, newest version first, each with whether the
/// version is archived. One build per version: the current versions at
/// `tran`, with the `LinkingTo` versions current now, and the archived ones,
/// whose `LinkingTo` versions are not known.
pub fn curated_candidates(
    feed: &dyn FeedVersions,
    package: &str,
    tran: &str,
) -> Vec<(Candidate, bool)> {
    let mut cache: HashMap<String, Vec<FeedVersion>> = HashMap::new();
    let mut versions = feed.versions(package);
    versions.sort_by(|a, b| b.version.cmp(&a.version));
    versions
        .into_iter()
        .map(|v| {
            let linkingto = if v.archived {
                vec![]
            } else {
                closure_at(feed, &mut cache, &v.linkingto, None)
                    .into_iter()
                    .map(|(p, fv)| (p, fv.version, fv.id.unwrap_or_default()))
                    .collect()
            };
            let c = Candidate {
                version: v.version,
                snapshot: tran.to_string(),
                start: tran.to_string(),
                linkingto,
            };
            (c, v.archived)
        })
        .collect()
}

/// The URL of the binary build of `version` of `package` of a curated
/// repository, at its transaction `tran`, see [`binary_url`]. An archived
/// version only has Linux binaries, and only for CRAN, at
/// `bin/linux/<distro>-<arch>/<R version>/src/contrib/Archive/<pkg>/`.
#[allow(clippy::too_many_arguments)]
pub fn curated_binary_url(
    source: &OfflineSource,
    target: &BinaryTarget,
    subrepo: Option<&str>,
    package: &str,
    version: &str,
    tran: &str,
    archived: bool,
) -> Option<String> {
    if !archived {
        return binary_url(source, target, subrepo, package, version, tran);
    }
    if source.bioc_version.is_some() {
        return None;
    }
    match target.platform.as_str() {
        "windows" | "macos" => None,
        linux => Some(format!(
            "{}/bin/linux/{}-{}/{}/src/contrib/Archive/{}/{}_{}.tar.gz",
            source.url_at(tran),
            linux,
            target.arch,
            target.r_version,
            package,
            package,
            version
        )),
    }
}

/// The URL of the binary build of `version` of `package`, at `snapshot`,
/// for `target`. `None` if PPM has no binaries for the target. For a
/// Bioconductor feed, `subrepo` is the repository of the package, and
/// only the `bioc` repository has binaries.
pub fn binary_url(
    source: &OfflineSource,
    target: &BinaryTarget,
    subrepo: Option<&str>,
    package: &str,
    version: &str,
    snapshot: &str,
) -> Option<String> {
    if let Some(release) = &source.bioc_version {
        return bioc_binary_url(
            source, release, target, subrepo?, package, version, snapshot,
        );
    }
    let base = source.url_at(snapshot);
    let path = match target.platform.as_str() {
        "windows" | "macos" => cranlike_binary_layout(target)?.1,
        linux => format!(
            "bin/linux/{}-{}/{}/src/contrib",
            linux, target.arch, target.r_version
        ),
    };
    let ext = match target.platform.as_str() {
        "windows" => "zip",
        "macos" => "tgz",
        _ => "tar.gz",
    };
    Some(format!("{}/{}/{}_{}.{}", base, path, package, version, ext))
}

/// [`binary_url`] for Bioconductor release `release`. The Linux binaries
/// are at the `__linux__` URLs, with the R version and the architecture in
/// the query; the `bin/linux` URLs of CRAN do not have them.
#[allow(clippy::too_many_arguments)]
fn bioc_binary_url(
    source: &OfflineSource,
    release: &str,
    target: &BinaryTarget,
    subrepo: &str,
    package: &str,
    version: &str,
    snapshot: &str,
) -> Option<String> {
    if subrepo != BIOC_BINARY_SUBREPO {
        return None;
    }
    match target.platform.as_str() {
        "windows" | "macos" => {
            let (_, path, ext) = cranlike_binary_layout(target)?;
            Some(format!(
                "{}/{}/{}/{}_{}{}",
                source.url_at(snapshot),
                subrepo,
                path,
                package,
                version,
                ext
            ))
        }
        distro => Some(format!(
            "{}/{}/__linux__/{}/{}/packages/{}/{}/src/contrib/{}_{}.tar.gz?r_version={}&arch={}",
            source.ppm_base,
            source.ppm_repo,
            distro,
            snapshot,
            release,
            subrepo,
            package,
            version,
            target.r_version,
            target.arch
        )),
    }
}

/// The versions of a feed, from the metadata database, cached.
struct DbFeedVersions<'a> {
    conn: &'a Connection,
    repo_id: i64,
    cache: &'a RefCell<HashMap<(i64, String), Vec<FeedVersion>>>,
}

impl FeedVersions for DbFeedVersions<'_> {
    fn versions(&self, package: &str) -> Vec<FeedVersion> {
        let key = (self.repo_id, package.to_string());
        if let Some(v) = self.cache.borrow().get(&key) {
            return v.clone();
        }
        let v = self.query(package);
        self.cache.borrow_mut().insert(key, v.clone());
        v
    }
}

impl DbFeedVersions<'_> {
    fn query(&self, package: &str) -> Vec<FeedVersion> {
        // By name only, and the repository is filtered here: with
        // `repo_id = ?` in the query SQLite uses the `repo_id` index and
        // scans every row of the feed, see `DbSourcePackageLoader`.
        let mut stmt = match self.conn.prepare_cached(
            "SELECT version, snapshot, dependencies, sha256sum, repo_id, path, download_url \
             FROM packages WHERE name = ?1",
        ) {
            Ok(s) => s,
            Err(e) => {
                debug!("Cannot query the versions of {}: {}", package, e);
                return vec![];
            }
        };
        let rows = stmt.query_map(params![package], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, Option<String>>(6)?,
            ))
        });
        let mut out: Vec<FeedVersion> = match rows {
            Ok(rows) => rows
                .filter_map(|r| r.ok())
                .filter(|r| r.4 == self.repo_id)
                // PPM does not build binaries with a version for R-devel
                // only, so it is not a version of the timeline.
                .filter(|r| is_build_dependency(r.5.as_deref()))
                .filter_map(|(ver, snapshot, deps, id, _, _, url)| {
                    let version = RPackageVersion::from_str(&ver).ok()?;
                    let deps: PackageDependencies = serde_json::from_str(&deps).ok()?;
                    let linkingto = deps
                        .dependencies
                        .iter()
                        .filter(|d| d.types.contains(&RDepType::LinkingTo))
                        .map(|d| d.name.clone())
                        .collect();
                    Some(FeedVersion {
                        version,
                        snapshot,
                        linkingto,
                        id,
                        subrepo: url.as_deref().and_then(bioc_subrepo_of),
                        archived: url.as_deref().is_some_and(|u| u.contains("/Archive/")),
                    })
                })
                .collect(),
            Err(e) => {
                debug!("Cannot query the versions of {}: {}", package, e);
                vec![]
            }
        };
        sort_versions(&mut out);
        out
    }
}

/// Sort by first snapshot, then by version. A version without a snapshot
/// is a new one, so it comes last.
fn sort_versions(versions: &mut [FeedVersion]) {
    versions.sort_by(|a, b| match (&a.snapshot, &b.snapshot) {
        (Some(x), Some(y)) => x.cmp(y).then(a.version.cmp(&b.version)),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => a.version.cmp(&b.version),
    });
}

fn ensure_schema(conn: &Connection) -> Result<(), Box<dyn Error>> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS offline_binaries (
            url TEXT PRIMARY KEY,
            binary INTEGER NOT NULL,
            checked INTEGER NOT NULL
        );",
    )?;
    Ok(())
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// The cached answer for `url`, if it is still good.
fn cached_answer(conn: &Connection, url: &str) -> Option<bool> {
    let row: Option<(bool, i64)> = conn
        .query_row(
            "SELECT binary, checked FROM offline_binaries WHERE url = ?1",
            params![url],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .ok()
        .flatten();
    match row {
        Some((true, _)) => Some(true),
        Some((false, checked)) if now() - checked < NEGATIVE_TTL.as_secs() as i64 => Some(false),
        _ => None,
    }
}

/// Whether PPM serves a binary at `url`: `None` if it could not be asked.
async fn is_binary(client: &reqwest::Client, url: &str) -> Option<bool> {
    let resp = match crate::auth::head(client, url).send().await {
        Ok(r) => r,
        Err(e) => {
            debug!("Cannot ask about {}: {}", url, e);
            return None;
        }
    };
    let status = resp.status();
    if status.as_u16() == 404 {
        return Some(false);
    }
    if !status.is_success() {
        debug!("{} returned HTTP status {}", url, status);
        return None;
    }
    let ptype = resp
        .headers()
        .get("x-package-type")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_ascii_lowercase());
    Some(ptype.as_deref() == Some("binary"))
}

#[tokio::main]
async fn check_urls(urls: Vec<String>) -> Vec<(String, Option<bool>)> {
    let client = http_client_builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap_or_else(|_| http_client());
    let client = &client;
    futures::stream::iter(urls)
        .map(|url| async move {
            let answer = is_binary(client, &url).await;
            (url, answer)
        })
        .buffer_unordered(CONCURRENCY)
        .collect()
        .await
}

/// A [`BinaryIndexLoader`] for the binaries of the offline feeds, see the
/// module documentation.
pub struct OfflineBinaryLoader {
    target: BinaryTarget,
    /// The feeds, with the database id of their source index, and the
    /// snapshot they were built at, see [`crate::repos::offline::feed_snapshot`].
    feeds: Vec<(MetadataFeed, OfflineSource, i64, String)>,
    conn: Option<Connection>,
    /// The artifacts of the packages loaded already.
    done: RefCell<HashMap<String, Vec<BinaryArtifact>>>,
    /// The versions of the packages, by feed index id and package.
    versions: RefCell<HashMap<(i64, String), Vec<FeedVersion>>>,
}

impl OfflineBinaryLoader {
    /// A loader for the offline feeds in `feeds`, whose metadata must already
    /// be in the database. The other feeds are ignored.
    pub fn new_for(target: BinaryTarget, feeds: &[MetadataFeed]) -> Self {
        let conn = open_metadata_db()
            .map_err(|e| debug!("Cannot open the package metadata database: {}", e))
            .ok();
        let mut out = vec![];
        if let Some(conn) = &conn {
            if let Err(e) = ensure_schema(conn) {
                debug!("Cannot create the offline binaries table: {}", e);
            }
            for feed in feeds {
                let Some(source) = feed.offline.as_ref().filter(|s| has_binaries(s)) else {
                    continue;
                };
                let id: Option<i64> = conn
                    .query_row(
                        "SELECT id FROM repos WHERE url = ?1 AND pkg_type = 'source'",
                        params![feed.allpackages_url.trim_end_matches('/')],
                        |row| row.get(0),
                    )
                    .optional()
                    .ok()
                    .flatten();
                let snapshot = feed_snapshot(conn, &feed.allpackages_url);
                match id {
                    Some(id) => out.push((feed.clone(), source.clone(), id, snapshot)),
                    None => debug!("No metadata of {} in the database", feed.allpackages_url),
                }
            }
        }
        OfflineBinaryLoader {
            target,
            feeds: out,
            conn,
            done: RefCell::new(HashMap::new()),
            versions: RefCell::new(HashMap::new()),
        }
    }

    /// Whether there is anything to load.
    pub fn is_empty(&self) -> bool {
        self.feeds.is_empty()
    }

    /// The candidates of `packages`, with their URLs, per package.
    fn candidates_of(
        &self,
        conn: &Connection,
        packages: &[String],
    ) -> Vec<(String, usize, Candidate, String)> {
        let mut out = vec![];
        for (idx, (_, source, repo_id, _)) in self.feeds.iter().enumerate() {
            if source.mixed {
                out.extend(self.mixed_candidates_of(conn, packages, idx, source, *repo_id));
            }
        }
        for package in packages {
            for (idx, (_, source, repo_id, snapshot)) in self.feeds.iter().enumerate() {
                if source.mixed {
                    continue;
                }
                let fv = DbFeedVersions {
                    conn,
                    repo_id: *repo_id,
                    cache: &self.versions,
                };
                // The repository of a Bioconductor package, from any of its
                // versions; a package stays in the same one.
                let subrepo = fv.versions(package).iter().find_map(|v| v.subrepo.clone());
                if source.bioc_version.is_some() && subrepo.as_deref() != Some(BIOC_BINARY_SUBREPO)
                {
                    continue;
                }
                if source.own_versions_only() {
                    for (c, archived) in curated_candidates(&fv, package, snapshot) {
                        let Some(url) = curated_binary_url(
                            source,
                            &self.target,
                            subrepo.as_deref(),
                            package,
                            &c.version.to_string(),
                            snapshot,
                            archived,
                        ) else {
                            continue;
                        };
                        out.push((package.clone(), idx, c, url));
                    }
                    continue;
                }
                for c in candidates(&fv, package) {
                    let Some(url) = binary_url(
                        source,
                        &self.target,
                        subrepo.as_deref(),
                        package,
                        &c.version.to_string(),
                        &c.snapshot,
                    ) else {
                        continue;
                    };
                    out.push((package.clone(), idx, c, url));
                }
            }
        }
        out
    }

    /// The candidates of `packages` in the mixed feed `idx`, with their URLs,
    /// see [`crate::repos::mixed`]. A CRAN version has the builds of
    /// [`candidates`], each at the snapshot of the repository at its first
    /// day, the same snapshot as with CRAN's binary index. Any other version
    /// has one build, at its snapshot from the history API.
    fn mixed_candidates_of(
        &self,
        conn: &Connection,
        packages: &[String],
        idx: usize,
        source: &OfflineSource,
        repo_id: i64,
    ) -> Vec<(String, usize, Candidate, String)> {
        let fv = DbFeedVersions {
            conn,
            repo_id,
            cache: &self.versions,
        };
        let repo = crate::repos::mixed::MixedRepo::new(&source.ppm_base, &source.ppm_repo);
        let wanted: BTreeMap<String, Vec<String>> = packages
            .iter()
            .map(|p| {
                let versions: Vec<String> = fv
                    .versions(p)
                    .into_iter()
                    .map(|v| v.version.to_string())
                    .collect();
                (p.clone(), versions)
            })
            .filter(|(_, vs)| !vs.is_empty())
            .collect();
        if wanted.is_empty() {
            return vec![];
        }
        let pins = crate::repos::mixed::snapshots(&repo, &wanted);
        let is_cran = |package: &str, version: &str| {
            pins.get(&(package.to_string(), version.to_string()))
                .is_none_or(|p| p.cran != Some(false))
        };

        let mut builds: Vec<(String, Candidate)> = vec![];
        for package in wanted.keys() {
            builds.extend(
                candidates(&fv, package)
                    .into_iter()
                    .map(|c| (package.clone(), c)),
            );
        }
        let dates: BTreeSet<String> = builds
            .iter()
            .filter(|(p, c)| is_cran(p, &c.version.to_string()))
            .map(|(_, c)| c.start.clone())
            .collect();
        let dated = if dates.is_empty() {
            HashMap::new()
        } else {
            crate::repos::mixed::dated_snapshots(&repo, &dates)
        };

        let mut out = vec![];
        let mut seen: HashSet<(String, String)> = HashSet::new();
        for (package, mut c) in builds {
            let version = c.version.to_string();
            let snapshot = if is_cran(&package, &version) {
                dated.get(&c.start).cloned()
            } else {
                // One build, the one at the snapshot of the version.
                if !seen.insert((package.clone(), version.clone())) {
                    continue;
                }
                pins.get(&(package.clone(), version.clone()))
                    .map(|p| p.snapshot.clone())
            };
            let Some(snapshot) = snapshot else {
                continue;
            };
            let Some(url) = binary_url(source, &self.target, None, &package, &version, &snapshot)
            else {
                continue;
            };
            c.snapshot = snapshot;
            out.push((package, idx, c, url));
        }
        out
    }

    /// Load the artifacts of `packages`, asking PPM about all of their
    /// candidates at once.
    fn load(&self, packages: &[String]) {
        let Some(conn) = &self.conn else {
            return;
        };
        let packages: Vec<String> = packages
            .iter()
            .filter(|p| !self.done.borrow().contains_key(*p))
            .cloned()
            .collect();
        if packages.is_empty() {
            return;
        }
        let cands = self.candidates_of(conn, &packages);
        let mut answers: HashMap<String, bool> = HashMap::new();
        let mut ask = vec![];
        for (_, _, _, url) in &cands {
            match cached_answer(conn, url) {
                Some(a) => {
                    answers.insert(url.clone(), a);
                }
                None => ask.push(url.clone()),
            }
        }
        ask.sort();
        ask.dedup();
        if !ask.is_empty() {
            debug!("Asking PPM about {} binary build(s)", ask.len());
            let checked = now();
            for (url, answer) in check_urls(ask) {
                let Some(answer) = answer else {
                    continue;
                };
                answers.insert(url.clone(), answer);
                if let Err(e) = conn.execute(
                    "INSERT OR REPLACE INTO offline_binaries (url, binary, checked) \
                     VALUES (?1, ?2, ?3)",
                    params![url, answer, checked],
                ) {
                    debug!("Cannot store the answer for {}: {}", url, e);
                }
            }
        }

        let mut done = self.done.borrow_mut();
        for p in &packages {
            done.entry(p.clone()).or_default();
        }
        // As in a binary index, a newer build has a larger row number: the
        // solver takes the build with the largest one, of the builds that
        // fit. The candidates are newest first.
        let ncands = cands.len();
        for (i, (package, idx, c, url)) in cands.into_iter().enumerate() {
            let row = (ncands - i) as u32;
            log::trace!(
                "Binary candidate {} {} {} {:?} {}",
                package,
                c.version,
                url,
                answers.get(&url),
                c.linkingto
                    .iter()
                    .map(|(p, v, _)| format!("{}@{}", p, v))
                    .collect::<Vec<_>>()
                    .join(",")
            );
            if answers.get(&url) != Some(&true) {
                continue;
            }
            let (feed, _, repo_id, _) = &self.feeds[idx];
            let sha256 = DbFeedVersions {
                conn,
                repo_id: *repo_id,
                cache: &self.versions,
            }
            .versions(&package)
            .into_iter()
            .find(|v| v.version == c.version)
            .and_then(|v| v.id)
            .unwrap_or_default();
            done.entry(package).or_default().push(BinaryArtifact {
                version: c.version,
                row,
                url,
                sha256,
                linkingto: c.linkingto,
                repository: Some(feed.repo.clone()),
                built: None,
            });
        }
    }
}

impl BinaryIndexLoader for OfflineBinaryLoader {
    fn load_artifacts(&self, package: &str) -> Result<PackageArtifacts, Box<dyn Error>> {
        self.load(&[package.to_string()]);
        Ok(PackageArtifacts {
            binaries: self.done.borrow().get(package).cloned().unwrap_or_default(),
            ..Default::default()
        })
    }

    fn target_name(&self) -> String {
        self.target.name()
    }

    fn prefetch(&self, packages: &[String]) {
        self.load(packages);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(HashMap<String, Vec<FeedVersion>>);

    impl FeedVersions for Fixture {
        fn versions(&self, package: &str) -> Vec<FeedVersion> {
            let mut v = self.0.get(package).cloned().unwrap_or_default();
            sort_versions(&mut v);
            v
        }
    }

    fn v(version: &str, snapshot: &str, linkingto: &[&str]) -> FeedVersion {
        FeedVersion {
            version: RPackageVersion::from_str(version).unwrap(),
            snapshot: Some(snapshot.to_string()),
            linkingto: linkingto.iter().map(|s| s.to_string()).collect(),
            id: Some(format!("id-{}", version)),
            subrepo: None,
            archived: false,
        }
    }

    fn fixture() -> Fixture {
        Fixture(
            [
                (
                    "dplyr".to_string(),
                    vec![
                        v("0.7.4", "2017-09-29", &["Rcpp", "BH", "plogr"]),
                        v("0.7.5", "2018-05-20", &["Rcpp", "BH", "plogr"]),
                    ],
                ),
                (
                    "Rcpp".to_string(),
                    vec![
                        v("0.12.13", "2017-09-28", &[]),
                        v("0.12.14", "2017-11-24", &[]),
                        v("0.12.15", "2018-01-21", &[]),
                    ],
                ),
                (
                    "BH".to_string(),
                    vec![
                        v("1.65.0-1", "2017-08-25", &[]),
                        v("1.66.0-1", "2018-02-14", &[]),
                    ],
                ),
                ("plogr".to_string(), vec![v("0.1-1", "2016-09-24", &[])]),
                (
                    "cli".to_string(),
                    vec![v("3.6.0", "2023-01-10", &[]), v("3.6.1", "2023-03-24", &[])],
                ),
            ]
            .into_iter()
            .collect(),
        )
    }

    fn lt(c: &Candidate, pkg: &str) -> String {
        c.linkingto
            .iter()
            .find(|(p, _, _)| p == pkg)
            .map(|(_, v, _)| v.to_string())
            .unwrap()
    }

    #[test]
    fn one_build_without_linkingto() {
        let c = candidates(&fixture(), "cli");
        assert_eq!(c.len(), 2);
        assert_eq!(c[0].version.to_string(), "3.6.1");
        assert_eq!(c[0].snapshot, "latest");
        assert_eq!(c[1].version.to_string(), "3.6.0");
        assert_eq!(c[1].snapshot, "2023-03-23");
        assert!(c[1].linkingto.is_empty());
    }

    #[test]
    fn one_build_per_linkingto_change() {
        let c = candidates(&fixture(), "dplyr");
        let old: Vec<&Candidate> = c
            .iter()
            .filter(|c| c.version.to_string() == "0.7.4")
            .collect();
        // Rcpp 0.12.14 and 0.12.15, BH 1.66.0-1 changed the closure.
        let snapshots: Vec<&str> = old.iter().map(|c| c.snapshot.as_str()).collect();
        assert_eq!(
            snapshots,
            vec!["2018-05-19", "2018-02-13", "2018-01-20", "2017-11-23"]
        );
        assert_eq!(lt(old[0], "Rcpp"), "0.12.15");
        assert_eq!(lt(old[0], "BH"), "1.66.0-1");
        assert_eq!(lt(old[1], "BH"), "1.65.0-1");
        assert_eq!(lt(old[3], "Rcpp"), "0.12.13");
        assert_eq!(lt(old[3], "plogr"), "0.1-1");
        assert_eq!(old[3].linkingto[0].2, "id-1.65.0-1");
        // The current version has one build, at latest.
        let new: Vec<&Candidate> = c
            .iter()
            .filter(|c| c.version.to_string() == "0.7.5")
            .collect();
        assert_eq!(new.len(), 1);
        assert_eq!(new[0].snapshot, "latest");
    }

    #[test]
    fn nothing_before_the_first_snapshot() {
        let f = Fixture(
            [(
                "old".to_string(),
                vec![
                    v("1.0", "2015-01-01", &[]),
                    v("1.1", "2016-01-01", &[]),
                    v("1.2", "2017-12-01", &[]),
                ],
            )]
            .into_iter()
            .collect(),
        );
        let c = candidates(&f, "old");
        let snaps: Vec<&str> = c.iter().map(|c| c.snapshot.as_str()).collect();
        // 1.0 was gone before the first snapshot; 1.1 was current then.
        assert_eq!(snaps, vec!["latest", "2017-11-30"]);
    }

    #[test]
    fn urls() {
        let source = OfflineSource {
            ppm_base: "https://ppm.example.com".to_string(),
            ppm_repo: "cran".to_string(),
            bioc_version: None,
            curated: false,
            snapshot: None,
            mixed: false,
        };
        let t = |platform: &str, arch: &str| BinaryTarget {
            platform: platform.to_string(),
            arch: arch.to_string(),
            r_version: "4.5".to_string(),
            triple: String::new(),
        };
        assert_eq!(
            binary_url(&source, &t("jammy", "x86_64"), None, "cli", "3.6.0", "2023-02-01").unwrap(),
            "https://ppm.example.com/cran/2023-02-01/bin/linux/jammy-x86_64/4.5/src/contrib/cli_3.6.0.tar.gz"
        );
        assert_eq!(
            binary_url(
                &source,
                &t("windows", "x86_64"),
                None,
                "cli",
                "3.6.0",
                "latest"
            )
            .unwrap(),
            "https://ppm.example.com/cran/latest/bin/windows/contrib/4.5/cli_3.6.0.zip"
        );
        assert_eq!(
            binary_url(&source, &t("macos", "arm64"), None, "cli", "3.6.0", "2023-02-01").unwrap(),
            "https://ppm.example.com/cran/2023-02-01/bin/macosx/big-sur-arm64/contrib/4.5/cli_3.6.0.tgz"
        );
        assert_eq!(
            binary_url(
                &source,
                &t("windows", "arm64"),
                None,
                "cli",
                "3.6.0",
                "latest"
            ),
            None
        );
    }

    #[test]
    fn bioc_urls() {
        let source = OfflineSource {
            ppm_base: "https://ppm.example.com".to_string(),
            ppm_repo: "bioconductor".to_string(),
            bioc_version: Some("3.23".to_string()),
            curated: false,
            snapshot: None,
            mixed: false,
        };
        let t = |platform: &str, arch: &str| BinaryTarget {
            platform: platform.to_string(),
            arch: arch.to_string(),
            r_version: "4.6".to_string(),
            triple: String::new(),
        };
        let url = |p: &str, a: &str, sub: Option<&str>, snap: &str| {
            binary_url(&source, &t(p, a), sub, "limma", "3.68.4", snap)
        };
        assert_eq!(
            url("jammy", "x86_64", Some("bioc"), "2026-06-02").unwrap(),
            "https://ppm.example.com/bioconductor/__linux__/jammy/2026-06-02/packages/3.23/bioc/src/contrib/limma_3.68.4.tar.gz?r_version=4.6&arch=x86_64"
        );
        assert_eq!(
            url("macos", "arm64", Some("bioc"), "latest").unwrap(),
            "https://ppm.example.com/bioconductor/latest/packages/3.23/bioc/bin/macosx/sonoma-arm64/contrib/4.6/limma_3.68.4.tgz"
        );
        assert_eq!(
            url("windows", "x86_64", Some("bioc"), "latest").unwrap(),
            "https://ppm.example.com/bioconductor/latest/packages/3.23/bioc/bin/windows/contrib/4.6/limma_3.68.4.zip"
        );
        // No binaries of data packages, and the repository must be known.
        assert_eq!(
            url("jammy", "x86_64", Some("data/annotation"), "latest"),
            None
        );
        assert_eq!(url("jammy", "x86_64", None, "latest"), None);
    }

    #[test]
    fn curated_builds() {
        let mut f = fixture();
        for v in f.0.values_mut() {
            let n = v.len();
            for (i, fv) in v.iter_mut().enumerate() {
                fv.archived = i + 1 < n;
            }
        }
        let names = |pkg: &str| -> Vec<(String, String, bool, usize)> {
            curated_candidates(&f, pkg, "22")
                .into_iter()
                .map(|(c, a)| (c.version.to_string(), c.snapshot, a, c.linkingto.len()))
                .collect()
        };
        // One build per version, all at the transaction, newest first. Only
        // the current version has its `LinkingTo` closure.
        let got = names("dplyr");
        assert!(!got.is_empty());
        assert!(got.iter().all(|(_, s, _, _)| s == "22"));
        assert!(!got[0].2);
        assert!(got[1..].iter().all(|(_, _, a, n)| *a && *n == 0));
        let mut sorted = got.clone();
        sorted.sort_by(|a, b| {
            RPackageVersion::from_str(&b.0)
                .unwrap()
                .cmp(&RPackageVersion::from_str(&a.0).unwrap())
        });
        assert_eq!(got, sorted);
    }

    #[test]
    fn curated_urls() {
        let source = OfflineSource {
            ppm_base: "https://ppm.example.com".to_string(),
            ppm_repo: "curated-cran".to_string(),
            bioc_version: None,
            curated: true,
            snapshot: None,
            mixed: false,
        };
        let t = |platform: &str, arch: &str| BinaryTarget {
            platform: platform.to_string(),
            arch: arch.to_string(),
            r_version: "4.5".to_string(),
            triple: String::new(),
        };
        let url = |p: &str, a: &str, archived: bool| {
            curated_binary_url(&source, &t(p, a), None, "cli", "3.6.0", "22", archived)
        };
        assert_eq!(
            url("windows", "x86_64", false).unwrap(),
            "https://ppm.example.com/curated-cran/22/bin/windows/contrib/4.5/cli_3.6.0.zip"
        );
        assert_eq!(
            url("jammy", "x86_64", false).unwrap(),
            "https://ppm.example.com/curated-cran/22/bin/linux/jammy-x86_64/4.5/src/contrib/cli_3.6.0.tar.gz"
        );
        assert_eq!(
            url("jammy", "x86_64", true).unwrap(),
            "https://ppm.example.com/curated-cran/22/bin/linux/jammy-x86_64/4.5/src/contrib/Archive/cli/cli_3.6.0.tar.gz"
        );
        assert_eq!(url("windows", "x86_64", true), None);
        assert_eq!(url("macos", "arm64", true), None);

        let bioc = OfflineSource {
            ppm_repo: "curated-bioc".to_string(),
            bioc_version: Some("3.23".to_string()),
            ..source.clone()
        };
        let t = BinaryTarget {
            r_version: "4.6".to_string(),
            ..t("noble", "x86_64")
        };
        assert_eq!(
            curated_binary_url(&bioc, &t, Some("bioc"), "limma", "3.68.5", "25", false).unwrap(),
            "https://ppm.example.com/curated-bioc/__linux__/noble/25/packages/3.23/bioc/src/contrib/limma_3.68.5.tar.gz?r_version=4.6&arch=x86_64"
        );
        assert_eq!(
            curated_binary_url(&bioc, &t, Some("bioc"), "limma", "3.68.4", "25", true),
            None
        );
    }

    #[test]
    fn bioc_releases_with_binaries() {
        let src = |v: Option<&str>| OfflineSource {
            ppm_base: "https://p3m.dev".to_string(),
            ppm_repo: "bioconductor".to_string(),
            bioc_version: v.map(|v| v.to_string()),
            curated: false,
            snapshot: None,
            mixed: false,
        };
        assert!(has_binaries(&src(None)));
        assert!(!has_binaries(&src(Some("3.22"))));
        assert!(has_binaries(&src(Some("3.23"))));
        assert!(has_binaries(&src(Some("3.24"))));
        assert!(has_binaries(&src(Some("4.0"))));
    }
}
