//! The feed of a `ppm-cran-extended-offline` repository: a PPM CRAN
//! repository, when CRAN's extended metadata (`https://ppm.r-pkg.org/v1`)
//! cannot be reached. And the feed of a `ppm-bioc-extended-offline`
//! repository: one Bioconductor release of a PPM Bioconductor repository,
//! when the extended metadata of Bioconductor
//! (`https://ppm-bioc.r-pkg.org/v1`) cannot be reached.
//!
//! rig builds the package history itself, from:
//!
//! 1. the versions: the repository's `src/contrib/Meta/archive.rds` (every
//!    archived version, with its publication time) and its current
//!    `src/contrib/PACKAGES`;
//! 2. the dependencies of the current versions: the `PACKAGES` file;
//! 3. the dependencies of the archived versions: the ALLPACKAGES metadata
//!    embedded in rig, see [`crate::repos::allpackages_embed`];
//! 4. the dependencies of the archived versions that are not embedded,
//!    because they were published after rig was built: PPM's history API,
//!    `<ppm>/__api__/repos/<repo>/packages/<pkg>/history`, gives a snapshot
//!    date at which the version was current, and the `PACKAGES` file of that
//!    snapshot has its dependencies.
//!
//! A Bioconductor release has several repositories, `bioc`,
//! `data/annotation`, etc. (see [`OfflineSource::subrepos`]), each with its
//! own `PACKAGES` and `archive.rds`, and they all go into one feed. The
//! `archive.rds` of a release only has the versions that were archived
//! after the release. The versions before the release, from the time the
//! release was Bioconductor devel, are only at the snapshot URLs, and only
//! the embedded metadata has them. For the binaries of the `bioc`
//! repository, see [`crate::repos::binaries::offline`].
//!
//! The result goes into the metadata database like any other feed, under
//! the key [`MetadataFeed::allpackages_url`] of the feed. Step 4 needs a
//! request per package, so it is done lazily, for the packages the solver
//! looks at, see [`resolve_pending`]. Until then the versions are in the
//! `offline_pending` table. What step 4 finds is kept in the
//! `offline_resolved` table, so the next rebuild does not ask again.
//!
//! On PPM the `mtime` of an `archive.rds` entry is the time the version was
//! published, not the time it was archived. So a version is current from its
//! own `mtime` until the `mtime` of the next version.
//!
//! A curated repository, `ppm-curated-cran-extended-offline` or
//! `ppm-curated-bioc-extended-offline`, works the same, with these
//! differences, see also [`crate::repos::curated`]:
//!
//! * The feed is built at the last transaction `T` of the repository, not at
//!   `latest`, and the download URLs are at `T`. The feed is built again
//!   when there is a new transaction. The transaction is in the
//!   `offline_snapshot` table, see [`feed_snapshot`].
//! * Its `PACKAGES` and `archive.rds` files only have the curated versions,
//!   so the feed only has these. The embedded versions that were never in
//!   `src/contrib` or its archive are left out: they are not curated.
//! * It has no dated snapshots, so step 4 looks for a version in the
//!   `PACKAGES` files of the transactions from its publication on, see
//!   [`crate::repos::curated::transactions_after`].
//!
//! A mixed repository, `ppm-mixed-cran-extended-offline`, with a CRAN or
//! curated CRAN source and Git or local sources, is in between, see
//! [`OfflineSource::mixed`]. Its feed is built at `latest`, because a
//! transaction of a mixed repository only has the packages of its Git and
//! local sources. But like for a curated repository, the feed only has the
//! versions of the repository: Package Manager serves a package from one
//! source only, so the CRAN versions of a Git package are left out. Step 4
//! first looks for a version at its snapshot from the history API of
//! Package Manager, see [`crate::repos::mixed`], which works for CRAN, Git
//! and local versions, then in the transactions, like for a curated
//! repository. For the binaries see
//! [`crate::repos::binaries::offline`]: a CRAN build is at the snapshot of
//! its first day, any other version at its snapshot from the history API.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::sync::OnceLock;

use log::debug;
use rds2rust::RObject;
use rds2rust::VectorData;
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;

use crate::dcf::Package;
use crate::download::{fetch_optional_if_modified_, ConditionalFetch};
use crate::repos::allpackages_embed::{self, Embedded, Record};
use crate::repos::cranlike_metadata::{
    announce_update, decompress_gzip_maybe, ensure_db_schema, insert_packages,
    is_repo_cache_recent, metadata_db_file, parse_dcf_bytes, save_packages_to_db,
};
use crate::repos::feed::{MetadataFeed, OfflineSource};

/// One archived version of a package, from `archive.rds`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArchivedVersion {
    pub version: String,
    /// The publication time, seconds since the epoch.
    pub published: i64,
}

// ------------------------------------------------------------------------
// archive.rds
// ------------------------------------------------------------------------

/// The concrete object behind `obj`, without `Shared` wrappers.
fn concrete(obj: &RObject) -> RObject {
    match obj {
        RObject::Shared(_) => obj.as_concrete(),
        _ => obj.clone(),
    }
}

/// The numbers in `obj`, a numeric vector, possibly with attributes or a
/// class, e.g. a `POSIXct` vector.
fn numbers(obj: &RObject) -> Option<Vec<f64>> {
    match obj {
        RObject::Real(VectorData::Owned(v)) => Some(v.clone()),
        RObject::Integer(VectorData::Owned(v)) => Some(v.iter().map(|x| *x as f64).collect()),
        RObject::WithAttributes { object, .. } => numbers(object),
        RObject::S3Object(s3) => numbers(&s3.base),
        RObject::Shared(_) => numbers(&obj.as_concrete()),
        _ => None,
    }
}

/// The strings in `obj`, a character vector, possibly with attributes.
fn strings(obj: &RObject) -> Option<Vec<String>> {
    match obj {
        RObject::Character(VectorData::Owned(v)) => Some(v.iter().map(|s| s.to_string()).collect()),
        RObject::WithAttributes { object, .. } => strings(object),
        RObject::Shared(_) => strings(&obj.as_concrete()),
        _ => None,
    }
}

/// The version in an `archive.rds` row name, `<pkg>/<pkg>_<version>.tar.gz`.
fn version_from_row_name(package: &str, row: &str) -> Option<String> {
    let file = row.rsplit('/').next()?;
    let version = file.strip_prefix(package)?.strip_prefix('_')?;
    let version = version.strip_suffix(".tar.gz")?;
    (!version.is_empty()).then(|| version.to_string())
}

/// The archived versions of one package, from its data frame.
fn archived_versions(package: &str, df: &RObject) -> Option<Vec<ArchivedVersion>> {
    let (rows, mtime) = match df {
        RObject::DataFrame(df) => {
            let rows: Vec<String> = df.row_names.iter().map(|r| r.to_string()).collect();
            (rows, numbers(df.columns.get("mtime")?)?)
        }
        RObject::Shared(_) => return archived_versions(package, &df.as_concrete()),
        _ => return None,
    };
    if rows.len() != mtime.len() {
        return None;
    }
    let mut out: Vec<ArchivedVersion> = rows
        .iter()
        .zip(mtime)
        .filter_map(|(row, t)| {
            Some(ArchivedVersion {
                version: version_from_row_name(package, row)?,
                published: if t.is_finite() { t as i64 } else { 0 },
            })
        })
        .collect();
    out.sort_by_key(|v| v.published);
    Some(out)
}

/// Parse `archive.rds`, gzip compressed or not: a named list with one data
/// frame per package, one row per archived version, with row names
/// `<pkg>/<pkg>_<version>.tar.gz` and an `mtime` column. The versions of
/// each package are sorted by publication time.
pub fn parse_archive_rds(
    data: &[u8],
) -> Result<BTreeMap<String, Vec<ArchivedVersion>>, Box<dyn Error>> {
    let data = decompress_gzip_maybe(data.to_vec())?;
    let obj = crate::rds::read_rds(&data)?;
    let (list, attributes) = match concrete(&obj) {
        RObject::WithAttributes { object, attributes } => (concrete(&object), attributes),
        _ => bail!("archive.rds is not a named list"),
    };
    let RObject::List(items) = list else {
        bail!("archive.rds is not a list");
    };
    let names = attributes
        .get("names")
        .and_then(strings)
        .ok_or("archive.rds has no names")?;
    if names.len() != items.len() {
        bail!("archive.rds has the wrong number of names");
    }
    let mut out = BTreeMap::new();
    for (name, item) in names.into_iter().zip(items.iter()) {
        match archived_versions(&name, item) {
            Some(versions) => {
                out.insert(name, versions);
            }
            None => debug!("Cannot parse the archive.rds entry of {}", name),
        }
    }
    Ok(out)
}

/// The UTC date of `secs`, seconds since the epoch, `YYYY-MM-DD`.
pub fn date_of(secs: i64) -> String {
    match jiff::Timestamp::from_second(secs) {
        Ok(ts) => ts.to_zoned(jiff::tz::TimeZone::UTC).date().to_string(),
        Err(_) => "1970-01-01".to_string(),
    }
}

// ------------------------------------------------------------------------
// Embedded metadata
// ------------------------------------------------------------------------

/// The embedded CRAN metadata, with an index by package and version.
pub struct EmbeddedIndex {
    pub data: Embedded,
    by_key: HashMap<(String, String), usize>,
}

impl EmbeddedIndex {
    pub fn new(data: Embedded) -> EmbeddedIndex {
        let by_key = data
            .records
            .iter()
            .enumerate()
            .map(|(i, r)| ((r.package.clone(), r.version.clone()), i))
            .collect();
        EmbeddedIndex { data, by_key }
    }

    pub fn get(&self, package: &str, version: &str) -> Option<&Record> {
        self.by_key
            .get(&(package.to_string(), version.to_string()))
            .map(|i| &self.data.records[*i])
    }
}

/// The embedded CRAN metadata, decoded once per process. `None` if it does
/// not decode, which would be a bug in the build.
pub fn embedded_cran() -> Option<&'static EmbeddedIndex> {
    static EMBEDDED: OnceLock<Option<EmbeddedIndex>> = OnceLock::new();
    EMBEDDED
        .get_or_init(|| match allpackages_embed::cran() {
            Ok(data) => Some(EmbeddedIndex::new(data)),
            Err(e) => {
                debug!("Cannot decode the embedded CRAN metadata: {}", e);
                None
            }
        })
        .as_ref()
}

/// The embedded metadata of Bioconductor release `release`, decoded once
/// per process. `None` if the release is not embedded, e.g. a release that
/// is newer than rig, or if the data does not decode, which would be a bug
/// in the build.
pub fn embedded_bioc(release: &str) -> Option<&'static EmbeddedIndex> {
    static EMBEDDED: OnceLock<HashMap<String, EmbeddedIndex>> = OnceLock::new();
    EMBEDDED
        .get_or_init(|| {
            let data = match allpackages_embed::bioc() {
                Ok(data) => data,
                Err(e) => {
                    debug!("Cannot decode the embedded Bioconductor metadata: {}", e);
                    return HashMap::new();
                }
            };
            let mut by_release: HashMap<String, Vec<Record>> = HashMap::new();
            for r in data.records {
                if let Some(rel) = r.release.clone() {
                    by_release.entry(rel).or_default().push(r);
                }
            }
            by_release
                .into_iter()
                .map(|(rel, records)| {
                    let index = EmbeddedIndex::new(Embedded {
                        cutoff: data.cutoff.clone(),
                        timestamp: data.release_timestamps.get(&rel).cloned(),
                        release_timestamps: BTreeMap::new(),
                        records,
                    });
                    (rel, index)
                })
                .collect()
        })
        .get(release)
}

/// The embedded metadata of the repository `source`, see [`embedded_cran`]
/// and [`embedded_bioc`].
pub fn embedded_for(source: &OfflineSource) -> Option<&'static EmbeddedIndex> {
    match &source.bioc_version {
        None => embedded_cran(),
        Some(v) => embedded_bioc(v),
    }
}

// ------------------------------------------------------------------------
// Building the feed
// ------------------------------------------------------------------------

/// A DCF field, with continuation lines indented.
fn dcf_field(out: &mut String, name: &str, value: &str) {
    out.push_str(name);
    out.push_str(": ");
    let mut first = true;
    for line in value.lines() {
        if !first {
            out.push_str("\n ");
            if line.trim().is_empty() {
                out.push('.');
                continue;
            }
        }
        out.push_str(if first { line.trim_end() } else { line.trim() });
        first = false;
    }
    out.push('\n');
}

/// The Bioconductor repository of a download URL of a Bioconductor feed,
/// e.g. `data/annotation` for
/// `.../packages/3.23/data/annotation/src/contrib/<file>`.
pub fn bioc_subrepo_of(download_url: &str) -> Option<String> {
    let (before, _) = download_url.split_once("/src/contrib/")?;
    let (_, after) = before.rsplit_once("/packages/")?;
    let (_release, subrepo) = after.split_once('/')?;
    (!subrepo.is_empty()).then(|| subrepo.to_string())
}

/// The URL of the source package of an archived version, in the
/// repository `subrepo`, see [`OfflineSource::subrepos`], at `snapshot`.
fn archive_url(
    source: &OfflineSource,
    snapshot: &str,
    subrepo: &str,
    package: &str,
    version: &str,
) -> String {
    format!(
        "{}/Archive/{}/{}_{}.tar.gz",
        source.contrib_url(snapshot, subrepo),
        package,
        package,
        version
    )
}

/// The URL of the source package of a current version, in the repository
/// `subrepo`, see [`OfflineSource::subrepos`], at `snapshot`.
fn current_url(
    source: &OfflineSource,
    snapshot: &str,
    subrepo: &str,
    package: &str,
    version: &str,
) -> String {
    format!(
        "{}/{}_{}.tar.gz",
        source.contrib_url(snapshot, subrepo),
        package,
        version
    )
}

/// The fields that rig fills in itself, and does not take from a record.
const OWN_FIELDS: [&str; 6] = [
    "Package",
    "Version",
    "Snapshot",
    "DownloadURL",
    "Id",
    "Path",
];

/// The subdirectory of `src/contrib` of an embedded record, e.g.
/// `4.6.0/Other` or `Transit`, from its download URL. `None` for
/// `src/contrib` itself.
///
/// CRAN keeps a few versions outside of `src/contrib`: `Transit` is a
/// version between two others, briefly, and PPM builds the binaries of
/// other packages with it. `<R version>/Other` is a version for R-devel
/// only, and PPM does not build with it. `<R version>/Recommended` is a
/// copy of a recommended package.
pub fn contrib_subdir(download_url: &str) -> Option<String> {
    let (_, rest) = download_url.split_once("src/contrib/")?;
    let (dir, _file) = rest.rsplit_once('/')?;
    (!dir.is_empty()).then(|| dir.to_string())
}

/// Whether PPM builds binaries with a version in the `src/contrib`
/// subdirectory `path`, see [`contrib_subdir`].
pub fn is_build_dependency(path: Option<&str>) -> bool {
    !path.is_some_and(|p| p.ends_with("/Other") || p == "Other")
}

/// The full URL of the download URL of an embedded record, relative to the
/// PPM repository: `<snapshot>/src/contrib/...`.
fn embedded_url(source: &OfflineSource, download_url: &str) -> String {
    if download_url.starts_with("http://") || download_url.starts_with("https://") {
        return download_url.to_string();
    }
    format!(
        "{}/{}/{}",
        source.ppm_base,
        source.ppm_repo,
        download_url
            .trim_start_matches("../")
            .trim_start_matches('/')
    )
}

/// An ALLPACKAGES paragraph for version `version` of `package`, with the
/// fields `fields`, and rig's own `snapshot`, `download_url` and `id`.
#[allow(clippy::too_many_arguments)]
fn paragraph<'a>(
    package: &str,
    version: &str,
    snapshot: Option<&str>,
    download_url: &str,
    id: Option<&str>,
    path: Option<&str>,
    fields: impl Iterator<Item = (&'a str, &'a str)>,
) -> String {
    let mut out = String::new();
    dcf_field(&mut out, "Package", package);
    dcf_field(&mut out, "Version", version);
    if let Some(s) = snapshot {
        dcf_field(&mut out, "Snapshot", s);
    }
    dcf_field(&mut out, "DownloadURL", download_url);
    if let Some(id) = id {
        dcf_field(&mut out, "Id", id);
    }
    if let Some(path) = path {
        dcf_field(&mut out, "Path", path);
    }
    for (name, value) in fields {
        if !OWN_FIELDS.contains(&name) {
            dcf_field(&mut out, name, value);
        }
    }
    out.push('\n');
    out
}

/// The fields of the paragraph `text`, in order, without continuation
/// lines folded. Only for copying them to another paragraph.
fn paragraph_fields(text: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = vec![];
    for line in text.lines() {
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some((_, value)) = out.last_mut() {
                value.push('\n');
                value.push_str(line.trim());
            }
            continue;
        }
        if let Some((name, value)) = line.split_once(':') {
            out.push((name.trim().to_string(), value.trim().to_string()));
        }
    }
    out
}

/// The paragraphs of a `PACKAGES` file, by package and version.
fn packages_paragraphs(text: &str) -> HashMap<(String, String), String> {
    let mut out = HashMap::new();
    for para in text.split("\n\n") {
        let para = para.trim_matches('\n');
        if para.is_empty() {
            continue;
        }
        let fields = paragraph_fields(para);
        let get = |n: &str| fields.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone());
        if let (Some(p), Some(v)) = (get("Package"), get("Version")) {
            out.insert((p, v), para.to_string());
        }
    }
    out
}

/// A version whose dependencies are not known yet, see [`resolve_pending`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingVersion {
    pub name: String,
    pub version: String,
    /// The publication date, `YYYY-MM-DD`.
    pub published: String,
    /// The repository of the version, see [`OfflineSource::subrepos`].
    pub subrepo: String,
}

/// The versions that [`resolve_pending`] looked up, with their `PACKAGES`
/// paragraph, or `None` if it was not found.
pub type Resolved = HashMap<(String, String), Option<String>>;

/// A version that [`resolve_pending`] looked up: its `PACKAGES` paragraph,
/// or `None` if it was not found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedVersion {
    pub name: String,
    pub version: String,
    pub paragraph: Option<String>,
}

/// The files of one repository of the feed, see [`OfflineSource::subrepos`].
#[derive(Debug, Clone, Copy)]
pub struct SubrepoFiles<'a> {
    /// The path of the repository, see [`OfflineSource::subrepos`].
    pub subrepo: &'a str,
    /// Its current `PACKAGES` file, decompressed.
    pub current: &'a [u8],
    /// Its archived versions, from `archive.rds`.
    pub archive: &'a BTreeMap<String, Vec<ArchivedVersion>>,
}

/// What [`build_offline`] makes.
#[derive(Debug, Default)]
pub struct OfflineBuild {
    pub packages: Vec<Package>,
    pub pending: Vec<PendingVersion>,
}

/// The package history of the repository `source` at `snapshot`, from the
/// current `PACKAGES` files and the archived versions of its repositories
/// `subrepos`, the embedded metadata `embedded`, and the versions
/// `resolved` earlier. If two repositories have the same version of a
/// package, the first one wins.
pub fn build_offline(
    source: &OfflineSource,
    snapshot: &str,
    subrepos: &[SubrepoFiles],
    embedded: Option<&EmbeddedIndex>,
    resolved: &Resolved,
) -> Result<OfflineBuild, Box<dyn Error>> {
    let mut text = String::new();
    let mut pending = vec![];
    let mut seen: HashSet<(String, String)> = HashSet::new();

    // The current versions, with the dependencies of the PACKAGES file. The
    // embedded record, if any, has the first snapshot, the hash of the
    // source package and the system requirements. A current version that
    // is not embedded was published after the embedded data was made, so
    // its first snapshot is the day after the cutoff, or later.
    let after_cutoff = embedded.and_then(|e| next_day(&e.data.cutoff));
    for sub in subrepos {
        let current_text = String::from_utf8_lossy(sub.current);
        let mut current_paras: Vec<_> = packages_paragraphs(&current_text).into_iter().collect();
        current_paras.sort();
        for ((package, version), para) in &current_paras {
            if !seen.insert((package.clone(), version.clone())) {
                continue;
            }
            build_current(
                &mut text,
                source,
                snapshot,
                sub.subrepo,
                package,
                version,
                para,
                embedded,
                after_cutoff.as_deref(),
            );
        }
    }

    // The archived versions, from the embedded metadata, from an earlier
    // lookup, or to be looked up.
    for sub in subrepos {
        for (package, versions) in sub.archive {
            for v in versions {
                let key = (package.clone(), v.version.clone());
                if !seen.insert(key.clone()) {
                    continue;
                }
                let url = archive_url(source, snapshot, sub.subrepo, package, &v.version);
                if let Some(r) = embedded.and_then(|e| e.get(package, &v.version)) {
                    text.push_str(&paragraph(
                        package,
                        &v.version,
                        Some(&r.snapshot),
                        &url,
                        r.id.as_deref(),
                        contrib_subdir(&r.download_url).as_deref(),
                        r.fields.iter().map(|(k, v)| (k.as_str(), v.as_str())),
                    ));
                    continue;
                }
                let published = date_of(v.published);
                match resolved.get(&key) {
                    Some(Some(para)) => {
                        let fields = paragraph_fields(para);
                        text.push_str(&paragraph(
                            package,
                            &v.version,
                            Some(&published),
                            &url,
                            None,
                            None,
                            fields.iter().map(|(k, v)| (k.as_str(), v.as_str())),
                        ));
                    }
                    // Looked up, but not found: there is nothing to solve with.
                    Some(None) => {}
                    None => pending.push(PendingVersion {
                        name: package.clone(),
                        version: v.version.clone(),
                        published,
                        subrepo: sub.subrepo.to_string(),
                    }),
                }
            }
        }
    }

    // The versions that were never in `src/contrib` or its archive: P3M's
    // snapshots have them, and so does the embedded metadata. For CRAN,
    // e.g. a version in `Transit`; a copy in `Recommended` is the same
    // version as the one in `src/contrib`, and that one is already in. For
    // Bioconductor, the versions from before the release. A curated
    // repository does not have these.
    let uncurated = embedded.filter(|_| !source.own_versions_only());
    for r in uncurated.iter().flat_map(|e| e.data.records.iter()) {
        if r.release != source.bioc_version || !seen.insert((r.package.clone(), r.version.clone()))
        {
            continue;
        }
        text.push_str(&paragraph(
            &r.package,
            &r.version,
            Some(&r.snapshot),
            &embedded_url(source, &r.download_url),
            r.id.as_deref(),
            contrib_subdir(&r.download_url).as_deref(),
            r.fields.iter().map(|(k, v)| (k.as_str(), v.as_str())),
        ));
    }

    let packages = parse_dcf_bytes(text.as_bytes())?;
    Ok(OfflineBuild { packages, pending })
}

/// Add the paragraph of the current version `version` of `package`, in the
/// repository `subrepo`, to `text`. `para` is its `PACKAGES` paragraph.
#[allow(clippy::too_many_arguments)]
fn build_current(
    text: &mut String,
    source: &OfflineSource,
    snapshot: &str,
    subrepo: &str,
    package: &str,
    version: &str,
    para: &str,
    embedded: Option<&EmbeddedIndex>,
    after_cutoff: Option<&str>,
) {
    let fields = paragraph_fields(para);
    let record = embedded.and_then(|e| e.get(package, version));
    let mut extra: Vec<(&str, &str)> = fields
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    if let Some(r) = record {
        for (k, v) in &r.fields {
            if k == "SystemRequirements" && !extra.iter().any(|(n, _)| *n == k) {
                extra.push((k.as_str(), v.as_str()));
            }
        }
    }
    text.push_str(&paragraph(
        package,
        version,
        record.map(|r| r.snapshot.as_str()).or(after_cutoff),
        &current_url(source, snapshot, subrepo, package, version),
        record.and_then(|r| r.id.as_deref()),
        None,
        extra.into_iter(),
    ));
}

// ------------------------------------------------------------------------
// The database
// ------------------------------------------------------------------------

fn ensure_offline_schema(conn: &Connection) -> Result<(), Box<dyn Error>> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS offline_pending (
            feed TEXT NOT NULL,
            name TEXT NOT NULL,
            version TEXT NOT NULL,
            published TEXT NOT NULL,
            subrepo TEXT NOT NULL DEFAULT ''
        );
        CREATE INDEX IF NOT EXISTS idx_offline_pending
            ON offline_pending (feed, name);
        CREATE TABLE IF NOT EXISTS offline_resolved (
            feed TEXT NOT NULL,
            name TEXT NOT NULL,
            version TEXT NOT NULL,
            paragraph TEXT,
            PRIMARY KEY (feed, name, version)
        );
        CREATE TABLE IF NOT EXISTS offline_snapshot (
            feed TEXT PRIMARY KEY NOT NULL,
            snapshot TEXT NOT NULL
        );",
    )?;
    // Databases from before Bioconductor feeds have no `subrepo` column.
    // Their pending versions are all CRAN versions, and the default is
    // right for them.
    let has_subrepo = conn
        .prepare("SELECT 1 FROM pragma_table_info('offline_pending') WHERE name = 'subrepo'")?
        .exists([])?;
    if !has_subrepo {
        conn.execute_batch(
            "ALTER TABLE offline_pending ADD COLUMN subrepo TEXT NOT NULL DEFAULT ''",
        )?;
    }
    Ok(())
}

/// The snapshot that the feed with key `feed` was built at: `latest`, or
/// the last transaction of a curated repository. `latest` for a feed from
/// before the `offline_snapshot` table.
pub fn feed_snapshot(conn: &Connection, feed: &str) -> String {
    conn.query_row(
        "SELECT snapshot FROM offline_snapshot WHERE feed = ?1",
        params![feed],
        |row| row.get::<_, String>(0),
    )
    .optional()
    .ok()
    .flatten()
    .unwrap_or_else(|| "latest".to_string())
}

fn save_snapshot(conn: &Connection, feed: &str, snapshot: &str) -> Result<(), Box<dyn Error>> {
    conn.execute(
        "INSERT OR REPLACE INTO offline_snapshot (feed, snapshot) VALUES (?1, ?2)",
        params![feed, snapshot],
    )?;
    Ok(())
}

/// The versions that were looked up earlier for the feed with key `feed`.
fn load_resolved(conn: &Connection, feed: &str) -> Result<Resolved, Box<dyn Error>> {
    let mut stmt =
        conn.prepare("SELECT name, version, paragraph FROM offline_resolved WHERE feed = ?1")?;
    let rows = stmt.query_map(params![feed], |row| {
        Ok((
            (row.get::<_, String>(0)?, row.get::<_, String>(1)?),
            row.get::<_, Option<String>>(2)?,
        ))
    })?;
    Ok(rows.collect::<Result<_, _>>()?)
}

fn save_pending(
    conn: &mut Connection,
    feed: &str,
    pending: &[PendingVersion],
) -> Result<(), Box<dyn Error>> {
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM offline_pending WHERE feed = ?1", params![feed])?;
    {
        let mut stmt = tx.prepare(
            "INSERT INTO offline_pending (feed, name, version, published, subrepo) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
        )?;
        for p in pending {
            stmt.execute(params![feed, p.name, p.version, p.published, p.subrepo])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// Fetch `url`, `None` if it is not there.
pub(crate) fn fetch_optional(url: &str) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
    match fetch_optional_if_modified_(url, None, None)? {
        ConditionalFetch::Fetched { bytes, .. } => Ok(Some(bytes)),
        _ => Ok(None),
    }
}

/// Fetch `url` of the repository `source`, `None` if it is not there. The
/// files of a curated repository are at a fixed transaction, so they are
/// cached for good, see [`crate::repos::curated::fetch_cached`].
fn fetch_file(source: &OfflineSource, url: &str) -> Result<Option<Vec<u8>>, Box<dyn Error>> {
    if source.curated {
        crate::repos::curated::fetch_cached(url)
    } else {
        fetch_optional(url)
    }
}

/// The `PACKAGES` file of `src/contrib` at `contrib`, of the repository
/// `source`, decompressed.
fn fetch_packages(source: &OfflineSource, contrib: &str) -> Result<Vec<u8>, Box<dyn Error>> {
    for file in ["PACKAGES.gz", "PACKAGES"] {
        if let Some(bytes) = fetch_file(source, &format!("{}/{}", contrib, file))? {
            return decompress_gzip_maybe(bytes);
        }
    }
    bail!("No PACKAGES file at {}", contrib)
}

/// The current `PACKAGES` file and the archived versions of the repository
/// `subrepo` of `source`, at `snapshot`. Only the first repository of
/// `source` must have them: the other repositories of a Bioconductor release
/// are often empty or missing, and a Bioconductor or a curated repository
/// has no `archive.rds` until a version is archived.
#[allow(clippy::type_complexity)]
fn fetch_subrepo(
    source: &OfflineSource,
    snapshot: &str,
    subrepo: &str,
    required: bool,
) -> Result<(Vec<u8>, BTreeMap<String, Vec<ArchivedVersion>>), Box<dyn Error>> {
    let contrib = source.contrib_url(snapshot, subrepo);
    let current = match fetch_packages(source, &contrib) {
        Ok(c) => c,
        Err(e) if !required => {
            debug!("No current packages at {}: {}", contrib, e);
            vec![]
        }
        Err(e) => return Err(e),
    };
    let archive_url = format!("{}/Meta/archive.rds", contrib);
    let archive = match fetch_file(source, &archive_url)? {
        Some(bytes) => parse_archive_rds(&bytes)?,
        None if source.bioc_version.is_some() || source.own_versions_only() => {
            debug!("No archived packages at {}", archive_url);
            BTreeMap::new()
        }
        None => bail!("Cannot download {}", archive_url),
    };
    Ok((current, archive))
}

/// Build the feed of a `ppm-cran-extended-offline`,
/// `ppm-bioc-extended-offline`, `ppm-curated-cran-extended-offline` or
/// `ppm-curated-bioc-extended-offline` repository, if the one in the
/// metadata database is older than a day, or, for a curated repository, if
/// it was built at an older transaction. `name` is the name of the
/// repository in status messages.
pub fn ensure_offline_fresh(
    feed: &MetadataFeed,
    source: &OfflineSource,
    name: &str,
) -> Result<(), Box<dyn Error>> {
    let key = feed.allpackages_url.as_str();
    let db = metadata_db_file()?;
    ensure_db_schema(&db)?;
    let mut conn = crate::repos::cranlike_metadata::open_metadata_db()?;
    ensure_offline_schema(&conn)?;
    let snapshot = if source.curated {
        crate::repos::curated::transaction(&source.curated_repo())?.to_string()
    } else {
        "latest".to_string()
    };
    // A feed built at another snapshot is out of date, and so is a feed of
    // the same key built by another type, e.g. `ppm-cran-extended-offline`.
    let same_snapshot = feed_snapshot(&conn, key) == snapshot;
    if same_snapshot && is_repo_cache_recent(&db, key, "source").unwrap_or(false) {
        debug!("Metadata of {} is up to date (cached)", key);
        return Ok(());
    }

    announce_update(name);
    let url = source.url_at(&snapshot);
    let mut files = vec![];
    for (i, subrepo) in source.subrepos().into_iter().enumerate() {
        let (current, archive) = fetch_subrepo(source, &snapshot, subrepo, i == 0)?;
        files.push((subrepo, current, archive));
    }
    let subrepos: Vec<SubrepoFiles> = files
        .iter()
        .map(|(subrepo, current, archive)| SubrepoFiles {
            subrepo,
            current,
            archive,
        })
        .collect();
    let embedded = embedded_for(source);
    match (&source.bioc_version, embedded) {
        (None, None) => crate::output::OUTPUT.warn(
            "Cannot read the package metadata embedded in rig, the dependencies of archived \
             package versions have to be downloaded.",
        ),
        // E.g. a release that is newer than rig.
        (Some(v), None) => debug!("No embedded metadata of Bioconductor {}", v),
        _ => {}
    }
    let resolved = load_resolved(&conn, key)?;
    let build = build_offline(source, &snapshot, &subrepos, embedded, &resolved)?;
    debug!(
        "Offline feed of {}: {} versions, {} to look up later",
        url,
        build.packages.len(),
        build.pending.len()
    );
    save_packages_to_db(
        &build.packages,
        &db,
        key,
        None,
        "source",
        "src/contrib",
        None,
        true,
        None,
    )?;
    save_pending(&mut conn, key, &build.pending)?;
    save_snapshot(&conn, key, &snapshot)?;
    Ok(())
}

// ------------------------------------------------------------------------
// Versions that are not embedded
// ------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct History {
    #[serde(default)]
    snapshots: Vec<HistorySnapshot>,
}

#[derive(Debug, Deserialize)]
struct HistorySnapshot {
    date: String,
    latest_version: Option<HistoryVersion>,
}

#[derive(Debug, Deserialize)]
struct HistoryVersion {
    version: String,
}

/// The first snapshot of PPM. There is no metadata of older snapshots.
pub const FIRST_SNAPSHOT: &str = "2017-10-10";

/// How many pages of history to read at most, 100 dates each.
const MAX_HISTORY_PAGES: usize = 10;

/// For each of `versions` of `package`, a snapshot date at which it was the
/// current version, from PPM's history API. The most recent such date. For
/// a Bioconductor repository the API needs the release.
fn history_dates(
    source: &OfflineSource,
    package: &str,
    versions: &[String],
) -> Result<HashMap<String, String>, Box<dyn Error>> {
    let mut out: HashMap<String, String> = HashMap::new();
    for page in 1..=MAX_HISTORY_PAGES {
        let mut url = reqwest::Url::parse(&format!("{}/__api__", source.ppm_base))?;
        url.path_segments_mut()
            .map_err(|_| format!("Invalid Package Manager URL: {}", source.ppm_base))?
            .extend(["repos", &source.ppm_repo, "packages", package, "history"]);
        url.query_pairs_mut()
            .append_pair("_page", &page.to_string())
            .append_pair("_limit", "100");
        if let Some(v) = &source.bioc_version {
            url.query_pairs_mut().append_pair("bioc_version", v);
        }
        let history: History = match fetch_optional_if_modified_(url.as_str(), None, None)? {
            ConditionalFetch::Fetched { bytes, .. } => serde_json::from_slice(&bytes)?,
            _ => bail!("No history for {} at {}", package, url),
        };
        let n = history.snapshots.len();
        for s in history.snapshots {
            if let Some(v) = s.latest_version {
                out.entry(v.version).or_insert(s.date);
            }
        }
        if n < 100 || versions.iter().all(|v| out.contains_key(v)) {
            break;
        }
    }
    out.retain(|v, _| versions.contains(v));
    Ok(out)
}

/// The name of the cache file of the `PACKAGES` file of the repository
/// `subrepo` of `source` at snapshot `date`, see [`snapshot_packages`].
fn snapshot_file_name(source: &OfflineSource, date: &str, subrepo: &str) -> String {
    let host = source.ppm_base.replace("://", "-").replace(['/', ':'], "-");
    match &source.bioc_version {
        None => format!("{}-{}-{}-PACKAGES", host, source.ppm_repo, date),
        Some(v) => format!(
            "{}-{}-{}-{}-{}-PACKAGES",
            host,
            source.ppm_repo,
            v,
            subrepo.replace('/', "-"),
            date
        ),
    }
}

/// The `PACKAGES` file of the repository `subrepo` of `source` at snapshot
/// `date`, a date, or a transaction of a curated repository, cached on disk
/// for good: a snapshot does not change.
fn snapshot_packages(
    source: &OfflineSource,
    date: &str,
    subrepo: &str,
) -> Result<String, Box<dyn Error>> {
    let dir = crate::cache::get_cache_dir()?.join("offline-snapshots");
    let path = dir.join(snapshot_file_name(source, date, subrepo));
    if let Ok(text) = std::fs::read_to_string(&path) {
        return Ok(text);
    }
    let bytes = fetch_packages(source, &source.contrib_url(date, subrepo))?;
    let text = String::from_utf8_lossy(&bytes).to_string();
    std::fs::create_dir_all(&dir)?;
    crate::utils::write_atomically(&path, text.as_bytes())?;
    Ok(text)
}

/// Look up the dependencies of the pending versions of `package` in the
/// feed with key `feed`, of the repository `source`, and add them to the
/// feed in the database. Pending versions of other packages that the same
/// snapshot `PACKAGES` files have are added as well.
pub fn resolve_pending(
    conn: &Connection,
    feed: &str,
    source: &OfflineSource,
    package: &str,
) -> Result<(), Box<dyn Error>> {
    let mut stmt = conn.prepare_cached(
        "SELECT version, published, subrepo FROM offline_pending WHERE feed = ?1 AND name = ?2",
    )?;
    let pending: Vec<(String, String, String)> = stmt
        .query_map(params![feed, package], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<Result<_, _>>()?;
    if pending.is_empty() {
        return Ok(());
    }
    debug!(
        "Looking up {} version(s) of {} that rig has no metadata for",
        pending.len(),
        package
    );

    // A mixed repository has the snapshots of the history API, for every
    // version, see `crate::repos::mixed`. And like a curated repository, its
    // transactions, which have the versions of its Git and local sources.
    let candidates = if source.mixed {
        mixed_candidates(conn, feed, source, package, &pending)
    } else if source.own_versions_only() {
        curated_candidates(conn, feed, source)
    } else {
        snapshot_candidates(source, package, &pending)
    };

    let mut resolved: Vec<ResolvedVersion> = vec![];
    let mut tried: HashSet<(String, String)> = HashSet::new();
    for (version, published, subrepo) in &pending {
        if resolved
            .iter()
            .any(|r| r.name == package && &r.version == version)
        {
            continue;
        }
        let mut found = None;
        for date in candidates(version, published) {
            if !tried.insert((date.clone(), subrepo.clone())) {
                continue;
            }
            let text = match snapshot_packages(source, &date, subrepo) {
                Ok(t) => t,
                Err(e) => {
                    debug!("Cannot get the PACKAGES file of snapshot {}: {}", date, e);
                    continue;
                }
            };
            let paras = packages_paragraphs(&text);
            // Everything pending that this snapshot has, of any package of
            // the same repository.
            for (name, ver) in pending_in(conn, feed, subrepo, &paras)? {
                let para = paras.get(&(name.clone(), ver.clone())).cloned();
                if name == package && &ver == version {
                    found = para.clone();
                }
                if !resolved.iter().any(|r| r.name == name && r.version == ver) {
                    resolved.push(ResolvedVersion {
                        name,
                        version: ver,
                        paragraph: para,
                    });
                }
            }
            if found.is_some() {
                break;
            }
        }
        if found.is_none() {
            debug!("Cannot find the metadata of {} {}", package, version);
            resolved.push(ResolvedVersion {
                name: package.to_string(),
                version: version.clone(),
                paragraph: None,
            });
        }
    }

    store_resolved(conn, feed, source, &resolved)
}

/// The snapshots to look for a pending version in, from its version and
/// publication date.
type Candidates<'a> = Box<dyn Fn(&str, &str) -> Vec<String> + 'a>;

/// The candidate snapshots of the pending versions `pending` of `package` of
/// the PPM repository `source`: the date PPM's history API gives, or else
/// the day after publication. Versions that were archived before PPM's
/// first snapshot are not in any snapshot.
fn snapshot_candidates<'a>(
    source: &OfflineSource,
    package: &str,
    pending: &[(String, String, String)],
) -> Candidates<'a> {
    let versions: Vec<String> = pending.iter().map(|(v, _, _)| v.clone()).collect();
    let in_snapshots = pending
        .iter()
        .any(|(_, published, _)| published.as_str() >= FIRST_SNAPSHOT);
    let history = if in_snapshots {
        history_dates(source, package, &versions)
    } else {
        Ok(HashMap::new())
    };
    let dates = match history {
        Ok(d) => d,
        Err(e) => {
            debug!("Cannot get the history of {} from PPM: {}", package, e);
            HashMap::new()
        }
    };
    Box::new(move |version: &str, published: &str| {
        let mut out = vec![];
        if let Some(d) = dates.get(version) {
            out.push(d.clone());
        }
        if let Some(next) = next_day(published) {
            out.push(next);
        }
        out.retain(|d| d.as_str() >= FIRST_SNAPSHOT);
        out
    })
}

/// How many transactions of a curated repository to look for a version in.
const MAX_CURATED_TRANSACTIONS: usize = 20;

/// The candidate snapshots of a pending version of the curated repository
/// `source`, whose feed `feed` is built at a transaction: the transactions
/// from the publication of the version on, see
/// [`crate::repos::curated::transactions_after`].
fn curated_candidates<'a>(conn: &Connection, feed: &str, source: &OfflineSource) -> Candidates<'a> {
    let last: i64 = feed_snapshot(conn, feed).parse().unwrap_or(i64::MAX);
    let transactions = match crate::repos::curated::transactions(&source.curated_repo()) {
        Ok(t) => t,
        Err(e) => {
            debug!(
                "Cannot get the transactions of {}: {}",
                source.curated_repo().display_name(),
                e
            );
            vec![]
        }
    };
    Box::new(move |_version: &str, published: &str| {
        crate::repos::curated::transactions_after(
            &transactions,
            published,
            last,
            MAX_CURATED_TRANSACTIONS,
        )
        .into_iter()
        .map(|t| t.to_string())
        .collect()
    })
}

/// The candidate snapshots of the pending versions `pending` of `package` of
/// the mixed repository `source`: the snapshot of the version from the
/// history API, see [`crate::repos::mixed::snapshots`], then the
/// transactions, see [`curated_candidates`].
fn mixed_candidates<'a>(
    conn: &Connection,
    feed: &str,
    source: &OfflineSource,
    package: &str,
    pending: &[(String, String, String)],
) -> Candidates<'a> {
    let repo = crate::repos::mixed::MixedRepo::new(&source.ppm_base, &source.ppm_repo);
    let mut wanted = BTreeMap::new();
    wanted.insert(
        package.to_string(),
        pending
            .iter()
            .map(|(v, _, _)| v.clone())
            .collect::<Vec<_>>(),
    );
    let found = crate::repos::mixed::snapshots(&repo, &wanted);
    let package = package.to_string();
    let transactions = curated_candidates(conn, feed, source);
    Box::new(move |version: &str, published: &str| {
        let mut out: Vec<String> = found
            .get(&(package.clone(), version.to_string()))
            .map(|pin| pin.snapshot.clone())
            .into_iter()
            .collect();
        out.extend(transactions(version, published));
        out
    })
}

/// The pending versions of the repository `subrepo` of the feed `feed` that
/// are in `paras`.
fn pending_in(
    conn: &Connection,
    feed: &str,
    subrepo: &str,
    paras: &HashMap<(String, String), String>,
) -> Result<Vec<(String, String)>, Box<dyn Error>> {
    let mut stmt = conn.prepare_cached(
        "SELECT name, version FROM offline_pending WHERE feed = ?1 AND subrepo = ?2",
    )?;
    let rows: Vec<(String, String)> = stmt
        .query_map(params![feed, subrepo], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_, _>>()?;
    Ok(rows.into_iter().filter(|k| paras.contains_key(k)).collect())
}

/// The day after `date`, `YYYY-MM-DD`.
fn next_day(date: &str) -> Option<String> {
    let d: jiff::civil::Date = date.parse().ok()?;
    d.tomorrow().ok().map(|d| d.to_string())
}

/// Add the versions that [`resolve_pending`] looked up to the feed.
fn store_resolved(
    conn: &Connection,
    feed: &str,
    source: &OfflineSource,
    resolved: &[ResolvedVersion],
) -> Result<(), Box<dyn Error>> {
    let repo_id: Option<i64> = conn
        .query_row(
            "SELECT id FROM repos WHERE url = ?1 AND pkg_type = 'source'",
            params![feed.trim_end_matches('/')],
            |row| row.get(0),
        )
        .optional()?;
    let Some(repo_id) = repo_id else {
        bail!("No offline feed {} in the metadata database", feed);
    };
    let snapshot = feed_snapshot(conn, feed);

    // Several solves may look up the same versions at the same time, e.g.
    // one per platform. The first one to get here stores them, the others
    // find them gone from `offline_pending`, and skip them, so that each
    // version is in the feed once.
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| -> Result<(), Box<dyn Error>> {
        let mut text = String::new();
        let mut stored: Vec<&ResolvedVersion> = vec![];
        for r in resolved {
            let pending: Option<(String, String)> = conn
                .query_row(
                    "SELECT published, subrepo FROM offline_pending \
                     WHERE feed = ?1 AND name = ?2 AND version = ?3",
                    params![feed, r.name, r.version],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;
            let Some((published, subrepo)) = pending else {
                debug!("{} {} was looked up already", r.name, r.version);
                continue;
            };
            stored.push(r);
            let Some(para) = &r.paragraph else {
                continue;
            };
            let fields = paragraph_fields(para);
            text.push_str(&paragraph(
                &r.name,
                &r.version,
                Some(&published),
                &archive_url(source, &snapshot, &subrepo, &r.name, &r.version),
                None,
                None,
                fields.iter().map(|(k, v)| (k.as_str(), v.as_str())),
            ));
        }
        let packages = parse_dcf_bytes(text.as_bytes())?;
        insert_packages(conn, repo_id, &packages)?;
        for r in stored {
            conn.execute(
                "INSERT OR REPLACE INTO offline_resolved (feed, name, version, paragraph)
                 VALUES (?1, ?2, ?3, ?4)",
                params![feed, r.name, r.version, r.paragraph],
            )?;
            conn.execute(
                "DELETE FROM offline_pending WHERE feed = ?1 AND name = ?2 AND version = ?3",
                params![feed, r.name, r.version],
            )?;
        }
        Ok(())
    })();
    match result {
        Ok(()) => conn.execute_batch("COMMIT")?,
        Err(e) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(e);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_archive() -> BTreeMap<String, Vec<ArchivedVersion>> {
        let data = std::fs::read("tests/fixtures/offline/archive.rds").unwrap();
        parse_archive_rds(&data).unwrap()
    }

    fn source() -> OfflineSource {
        OfflineSource {
            ppm_base: "https://ppm.example.com".to_string(),
            ppm_repo: "cran".to_string(),
            bioc_version: None,
            curated: false,
            snapshot: None,
            mixed: false,
        }
    }

    fn bioc_source() -> OfflineSource {
        OfflineSource {
            ppm_base: "https://ppm.example.com".to_string(),
            ppm_repo: "bioconductor".to_string(),
            bioc_version: Some("3.22".to_string()),
            curated: false,
            snapshot: None,
            mixed: false,
        }
    }

    fn one(
        subrepo: &'static str,
        current: &'static [u8],
        archive: &'static BTreeMap<String, Vec<ArchivedVersion>>,
    ) -> SubrepoFiles<'static> {
        SubrepoFiles {
            subrepo,
            current,
            archive,
        }
    }

    #[test]
    fn parses_archive_rds() {
        let a = fixture_archive();
        assert_eq!(a.len(), 8);
        let cli = &a["cli"];
        assert_eq!(cli.len(), 27);
        let v360 = cli.iter().find(|v| v.version == "3.6.0").unwrap();
        assert_eq!(date_of(v360.published), "2023-01-09");
        // Sorted by publication time.
        assert!(cli.windows(2).all(|w| w[0].published <= w[1].published));
        assert_eq!(a["A3"].len(), 3);
    }

    #[test]
    fn row_names() {
        assert_eq!(
            version_from_row_name("cli", "cli/cli_3.6.0.tar.gz").as_deref(),
            Some("3.6.0")
        );
        assert_eq!(
            version_from_row_name("A3", "A3/A3_0.9.1.tar.gz").as_deref(),
            Some("0.9.1")
        );
        assert_eq!(version_from_row_name("cli", "cli/other_1.0.tar.gz"), None);
        assert_eq!(version_from_row_name("cli", "cli/cli_.tar.gz"), None);
    }

    fn record(package: &str, version: &str, snapshot: &str, fields: &[(&str, &str)]) -> Record {
        Record {
            package: package.to_string(),
            version: version.to_string(),
            snapshot: snapshot.to_string(),
            id: None,
            release: None,
            download_url: String::new(),
            fields: fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    fn embedded(records: Vec<Record>) -> EmbeddedIndex {
        EmbeddedIndex::new(Embedded {
            cutoff: "2023-02-01".to_string(),
            timestamp: None,
            release_timestamps: BTreeMap::new(),
            records,
        })
    }

    #[test]
    fn builds_from_all_sources() {
        let archive: BTreeMap<String, Vec<ArchivedVersion>> = [(
            "foo".to_string(),
            vec![
                ArchivedVersion {
                    version: "1.0".to_string(),
                    published: 1_600_000_000,
                },
                ArchivedVersion {
                    version: "1.1".to_string(),
                    published: 1_650_000_000,
                },
                ArchivedVersion {
                    version: "1.2".to_string(),
                    published: 1_700_000_000,
                },
                ArchivedVersion {
                    version: "1.3".to_string(),
                    published: 1_710_000_000,
                },
            ],
        )]
        .into_iter()
        .collect();
        let current = b"Package: foo\nVersion: 2.0\nImports: bar (>= 1.0),\n    baz\n\n";
        let emb = embedded(vec![
            record("foo", "1.0", "2020-09-14", &[("Imports", "old")]),
            record(
                "foo",
                "2.0",
                "2024-03-01",
                &[("Imports", "ignored"), ("SystemRequirements", "libfoo")],
            ),
        ]);
        let resolved: Resolved = [
            (
                ("foo".to_string(), "1.1".to_string()),
                Some("Package: foo\nVersion: 1.1\nDepends: R (>= 4.0)".to_string()),
            ),
            (("foo".to_string(), "1.2".to_string()), None),
        ]
        .into_iter()
        .collect();
        let archive = Box::leak(Box::new(archive));
        let build = build_offline(
            &source(),
            "latest",
            &[one("", current, archive)],
            Some(&emb),
            &resolved,
        )
        .unwrap();

        let get = |v: &str| {
            build
                .packages
                .iter()
                .find(|p| p.version.to_string() == v)
                .unwrap()
        };
        assert_eq!(build.packages.len(), 3);

        let cur = get("2.0");
        assert_eq!(
            cur.download_url.as_deref(),
            Some("https://ppm.example.com/cran/latest/src/contrib/foo_2.0.tar.gz")
        );
        assert_eq!(cur.snapshot.as_deref(), Some("2024-03-01"));
        assert_eq!(cur.system_requirements.as_deref(), Some("libfoo"));
        let names: Vec<String> = cur
            .dependencies
            .dependencies
            .iter()
            .map(|d| d.name.clone())
            .collect();
        assert!(names.contains(&"bar".to_string()));
        assert!(names.contains(&"baz".to_string()));
        assert!(!names.contains(&"ignored".to_string()));

        let old = get("1.0");
        assert_eq!(
            old.download_url.as_deref(),
            Some("https://ppm.example.com/cran/latest/src/contrib/Archive/foo/foo_1.0.tar.gz")
        );
        assert_eq!(old.snapshot.as_deref(), Some("2020-09-14"));
        assert!(old
            .dependencies
            .dependencies
            .iter()
            .any(|d| d.name == "old"));

        let looked_up = get("1.1");
        assert_eq!(looked_up.snapshot.as_deref(), Some("2022-04-15"));
        assert!(looked_up
            .dependencies
            .dependencies
            .iter()
            .any(|d| d.name == "R"));

        // 1.2 was not found, 1.3 is still to look up.
        assert_eq!(
            build.pending,
            vec![PendingVersion {
                name: "foo".to_string(),
                version: "1.3".to_string(),
                published: "2024-03-09".to_string(),
                subrepo: String::new(),
            }]
        );
    }

    #[test]
    fn builds_curated_at_the_transaction() {
        let archive: BTreeMap<String, Vec<ArchivedVersion>> = [(
            "foo".to_string(),
            vec![ArchivedVersion {
                version: "1.0".to_string(),
                published: 1_600_000_000,
            }],
        )]
        .into_iter()
        .collect();
        let archive = Box::leak(Box::new(archive));
        let current = b"Package: foo\nVersion: 2.0\n\n";
        // 1.5 was never in `src/contrib` or its archive, e.g. in `Transit`.
        let emb = embedded(vec![
            record("foo", "1.0", "2020-09-14", &[]),
            record("foo", "1.5", "2021-01-01", &[]),
        ]);
        let curated = OfflineSource {
            ppm_repo: "curated-cran".to_string(),
            curated: true,
            ..source()
        };
        let build = build_offline(
            &curated,
            "22",
            &[one("", current, archive)],
            Some(&emb),
            &Resolved::new(),
        )
        .unwrap();
        let mut got: Vec<(String, String)> = build
            .packages
            .iter()
            .map(|p| (p.version.to_string(), p.download_url.clone().unwrap()))
            .collect();
        got.sort();
        assert_eq!(
            got,
            vec![
                (
                    "1.0".to_string(),
                    "https://ppm.example.com/curated-cran/22/src/contrib/Archive/foo/foo_1.0.tar.gz"
                        .to_string()
                ),
                (
                    "2.0".to_string(),
                    "https://ppm.example.com/curated-cran/22/src/contrib/foo_2.0.tar.gz"
                        .to_string()
                ),
            ]
        );

        // The same repository, not curated, has 1.5 as well.
        let build = build_offline(
            &source(),
            "latest",
            &[one("", current, archive)],
            Some(&emb),
            &Resolved::new(),
        )
        .unwrap();
        assert_eq!(build.packages.len(), 3);
    }

    #[test]
    fn feed_snapshots() {
        let conn = Connection::open_in_memory().unwrap();
        ensure_offline_schema(&conn).unwrap();
        assert_eq!(feed_snapshot(&conn, "feed"), "latest");
        save_snapshot(&conn, "feed", "22").unwrap();
        save_snapshot(&conn, "feed", "25").unwrap();
        assert_eq!(feed_snapshot(&conn, "feed"), "25");
        assert_eq!(feed_snapshot(&conn, "other"), "latest");
    }

    fn bioc_record(package: &str, version: &str, snapshot: &str, sub: &str) -> Record {
        Record {
            release: Some("3.22".to_string()),
            download_url: format!(
                "{}/packages/3.22/{}/src/contrib/{}_{}.tar.gz",
                snapshot, sub, package, version
            ),
            ..record(package, version, snapshot, &[("Imports", "S4Vectors")])
        }
    }

    #[test]
    fn bioc_subrepos_of_urls() {
        let s = |u: &str| bioc_subrepo_of(u);
        assert_eq!(
            s("https://x/bioconductor/latest/packages/3.23/bioc/src/contrib/Archive/a/a_1.0.tar.gz")
                .as_deref(),
            Some("bioc")
        );
        assert_eq!(
            s("https://x/bioconductor/2026-01-01/packages/3.23/data/annotation/src/contrib/a_1.0.tar.gz")
                .as_deref(),
            Some("data/annotation")
        );
        assert_eq!(s("https://x/cran/latest/src/contrib/a_1.0.tar.gz"), None);
    }

    #[test]
    fn bioc_urls() {
        let s = bioc_source();
        assert_eq!(
            s.url(),
            "https://ppm.example.com/bioconductor/latest/packages/3.22"
        );
        assert_eq!(
            s.contrib_url("2025-11-01", "data/annotation"),
            "https://ppm.example.com/bioconductor/2025-11-01/packages/3.22/data/annotation/src/contrib"
        );
        assert_eq!(
            s.subrepos(),
            vec![
                "bioc",
                "data/annotation",
                "data/experiment",
                "workflows",
                "books"
            ]
        );
        assert_eq!(source().subrepos(), vec![""]);
        assert_eq!(
            source().contrib_url("latest", ""),
            "https://ppm.example.com/cran/latest/src/contrib"
        );
        assert_eq!(
            snapshot_file_name(&s, "2025-11-01", "data/annotation"),
            "https-ppm.example.com-bioconductor-3.22-data-annotation-2025-11-01-PACKAGES"
        );
    }

    #[test]
    fn builds_bioc_from_all_repositories() {
        let archive: &'static BTreeMap<String, Vec<ArchivedVersion>> = Box::leak(Box::new(
            [(
                "foo".to_string(),
                vec![
                    ArchivedVersion {
                        version: "1.6.0".to_string(),
                        published: 1_762_000_000,
                    },
                    ArchivedVersion {
                        version: "1.6.1".to_string(),
                        published: 1_765_000_000,
                    },
                ],
            )]
            .into_iter()
            .collect(),
        ));
        let empty: &'static BTreeMap<String, Vec<ArchivedVersion>> =
            Box::leak(Box::new(BTreeMap::new()));
        let bioc = b"Package: foo\nVersion: 1.6.2\nImports: bar\n\n";
        let annotation = b"Package: org.Xx.eg.db\nVersion: 3.22.0\n\n\
                           Package: foo\nVersion: 1.6.2\n\n";
        let emb = embedded(vec![
            // From before the release, only in the embedded data.
            bioc_record("foo", "1.5.3", "2025-07-01", "bioc"),
            bioc_record("foo", "1.6.0", "2025-11-01", "bioc"),
            // Another release is ignored.
            Record {
                release: Some("3.21".to_string()),
                ..bioc_record("foo", "1.4.0", "2025-01-01", "bioc")
            },
        ]);
        let build = build_offline(
            &bioc_source(),
            "latest",
            &[
                one("bioc", bioc, archive),
                one("data/annotation", annotation, empty),
            ],
            Some(&emb),
            &Resolved::new(),
        )
        .unwrap();
        let url = |name: &str, v: &str| {
            build
                .packages
                .iter()
                .find(|p| p.name == name && p.version.to_string() == v)
                .and_then(|p| p.download_url.clone())
        };
        assert_eq!(build.packages.len(), 4);
        assert_eq!(
            url("foo", "1.6.2").as_deref(),
            Some("https://ppm.example.com/bioconductor/latest/packages/3.22/bioc/src/contrib/foo_1.6.2.tar.gz")
        );
        assert_eq!(
            url("org.Xx.eg.db", "3.22.0").as_deref(),
            Some("https://ppm.example.com/bioconductor/latest/packages/3.22/data/annotation/src/contrib/org.Xx.eg.db_3.22.0.tar.gz")
        );
        assert_eq!(
            url("foo", "1.6.0").as_deref(),
            Some("https://ppm.example.com/bioconductor/latest/packages/3.22/bioc/src/contrib/Archive/foo/foo_1.6.0.tar.gz")
        );
        assert_eq!(
            url("foo", "1.5.3").as_deref(),
            Some("https://ppm.example.com/bioconductor/2025-07-01/packages/3.22/bioc/src/contrib/foo_1.5.3.tar.gz")
        );
        assert_eq!(url("foo", "1.4.0"), None);
        assert_eq!(
            build.pending,
            vec![PendingVersion {
                name: "foo".to_string(),
                version: "1.6.1".to_string(),
                published: "2025-12-06".to_string(),
                subrepo: "bioc".to_string(),
            }]
        );
    }

    #[test]
    fn adds_the_subrepo_column() {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open(dir.path().join("db.sqlite")).unwrap();
        conn.execute_batch(
            "CREATE TABLE offline_pending (
                feed TEXT NOT NULL,
                name TEXT NOT NULL,
                version TEXT NOT NULL,
                published TEXT NOT NULL
            );
            INSERT INTO offline_pending VALUES ('f', 'foo', '1.0', '2024-01-01');",
        )
        .unwrap();
        ensure_offline_schema(&conn).unwrap();
        // Twice is fine.
        ensure_offline_schema(&conn).unwrap();
        let sub: String = conn
            .query_row("SELECT subrepo FROM offline_pending", [], |r| r.get(0))
            .unwrap();
        assert_eq!(sub, "");
    }

    #[test]
    fn dcf_fields_are_folded() {
        let mut out = String::new();
        dcf_field(&mut out, "Imports", "a,\n  b,\n\n c");
        assert_eq!(out, "Imports: a,\n b,\n .\n c\n");
    }

    #[test]
    fn paragraphs_of_packages() {
        let text = "Package: a\nVersion: 1\nImports: x,\n  y\n\nPackage: b\nVersion: 2\n";
        let p = packages_paragraphs(text);
        assert_eq!(p.len(), 2);
        let a = &p[&("a".to_string(), "1".to_string())];
        let f = paragraph_fields(a);
        assert_eq!(f[2], ("Imports".to_string(), "x,\ny".to_string()));
    }

    #[test]
    fn next_days() {
        assert_eq!(next_day("2023-01-09").as_deref(), Some("2023-01-10"));
        assert_eq!(next_day("2023-12-31").as_deref(), Some("2024-01-01"));
        assert_eq!(next_day("junk"), None);
    }

    #[test]
    fn resolves_pending_versions_in_the_database() {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open(dir.path().join("db.sqlite")).unwrap();
        crate::repos::cranlike_metadata::ensure_db_schema(&dir.path().join("db.sqlite")).unwrap();
        ensure_offline_schema(&conn).unwrap();
        let feed = "https://ppm.example.com/cran/latest/src/contrib/Meta/archive.rds";
        conn.execute(
            "INSERT INTO repos (url, pkg_type, path) VALUES (?1, 'source', 'src/contrib')",
            params![feed],
        )
        .unwrap();
        let mut conn = conn;
        save_pending(
            &mut conn,
            feed,
            &[
                PendingVersion {
                    name: "foo".to_string(),
                    version: "1.3".to_string(),
                    published: "2024-03-09".to_string(),
                    subrepo: String::new(),
                },
                PendingVersion {
                    name: "bar".to_string(),
                    version: "0.1".to_string(),
                    published: "2024-03-08".to_string(),
                    subrepo: String::new(),
                },
            ],
        )
        .unwrap();
        let resolved = vec![
            ResolvedVersion {
                name: "foo".to_string(),
                version: "1.3".to_string(),
                paragraph: Some("Package: foo\nVersion: 1.3\nImports: bar".to_string()),
            },
            ResolvedVersion {
                name: "bar".to_string(),
                version: "0.1".to_string(),
                paragraph: None,
            },
        ];
        save_snapshot(&conn, feed, "latest").unwrap();
        store_resolved(&conn, feed, &source(), &resolved).unwrap();

        let n: i64 = conn
            .query_row("SELECT COUNT(*) FROM offline_pending", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
        let (deps, snapshot, url): (String, String, String) = conn
            .query_row(
                "SELECT dependencies, snapshot, download_url FROM packages WHERE name = 'foo'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert!(deps.contains("bar"));
        assert_eq!(snapshot, "2024-03-09");
        assert!(url.ends_with("/Archive/foo/foo_1.3.tar.gz"));
        let all = load_resolved(&conn, feed).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[&("bar".to_string(), "0.1".to_string())], None);

        // Another solve that looked up the same versions at the same time
        // does not add them again.
        store_resolved(&conn, feed, &source(), &resolved).unwrap();
        let n: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM packages WHERE name = 'foo'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn resolves_bioc_versions_in_their_repository() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("db.sqlite");
        crate::repos::cranlike_metadata::ensure_db_schema(&db).unwrap();
        let mut conn = Connection::open(&db).unwrap();
        ensure_offline_schema(&conn).unwrap();
        let feed = "https://ppm.example.com/bioconductor/latest/packages/3.22/bioc/src/contrib/Meta/archive.rds";
        conn.execute(
            "INSERT INTO repos (url, pkg_type, path) VALUES (?1, 'source', 'src/contrib')",
            params![feed],
        )
        .unwrap();
        save_pending(
            &mut conn,
            feed,
            &[PendingVersion {
                name: "foo".to_string(),
                version: "1.0".to_string(),
                published: "2025-12-01".to_string(),
                subrepo: "data/experiment".to_string(),
            }],
        )
        .unwrap();
        let paras = packages_paragraphs("Package: foo\nVersion: 1.0\n");
        assert_eq!(pending_in(&conn, feed, "bioc", &paras).unwrap(), vec![]);
        assert_eq!(
            pending_in(&conn, feed, "data/experiment", &paras).unwrap(),
            vec![("foo".to_string(), "1.0".to_string())]
        );
        let resolved = vec![ResolvedVersion {
            name: "foo".to_string(),
            version: "1.0".to_string(),
            paragraph: Some("Package: foo\nVersion: 1.0".to_string()),
        }];
        store_resolved(&conn, feed, &bioc_source(), &resolved).unwrap();
        let url: String = conn
            .query_row(
                "SELECT download_url FROM packages WHERE name = 'foo'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            url,
            "https://ppm.example.com/bioconductor/latest/packages/3.22/data/experiment/src/contrib/Archive/foo/foo_1.0.tar.gz"
        );
    }
}
