//! The format of the embedded ALLPACKAGES metadata, see `mod.rs`.
//!
//! This file is also compiled into rig's build script (`build.rs`), which
//! builds the data, so it may only use `std`, `serde`, `postcard` and
//! `zstd`.
//!
//! A file is a postcard-serialized `Packed`: a few header fields plus the
//! columns of `EmbeddedAllPackages`, each one `zstd(postcard(column))`. The
//! records are sorted by package name, keeping their original order within
//! a package, and stored column by column, one vector per field, because
//! that compresses much better than one record after the other. A text
//! column is one string, each entry followed by a `\0`, which compresses
//! better than postcard's length prefixes. Several columns store `None`
//! for "same as in the previous record of this package", because most
//! fields rarely change between the versions of a package.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};

pub const FORMAT_VERSION: u32 = 1;

/// zstd level of the embedded files.
pub const ZSTD_LEVEL: i32 = 19;

/// Snapshot dates are stored as days since this date, the first P3M
/// snapshot.
const EPOCH: (i64, i64, i64) = (2017, 10, 10);

/// `download_urls` kinds, rebuilt from the other fields of the record:
/// `<snapshot>/src/contrib/<pkg>_<ver>.tar.gz`.
const URL_CONTRIB: u8 = 0;
/// `<snapshot>/src/contrib/Archive/<pkg>/<pkg>_<ver>.tar.gz`.
const URL_ARCHIVE: u8 = 1;
/// `<snapshot>/packages/<release>/<repo>/src/contrib/<pkg>_<ver>.tar.gz`.
const URL_BIOC: u8 = 2;
/// Not rebuilt, the next entry of `download_urls`.
const URL_STORED: u8 = 3;

/// The serialized form: the header fields of `EmbeddedAllPackages`, and its
/// columns, each compressed on its own. Columns are keyed by their field
/// name, the `fields` columns by `F:<field>`.
#[derive(Serialize, Deserialize)]
struct Packed {
    format_version: u32,
    cutoff: String,
    timestamp: Option<String>,
    release_timestamps: BTreeMap<String, String>,
    releases: Vec<String>,
    columns: BTreeMap<String, Vec<u8>>,
}

/// The column store. One entry per package or per record, see the comments
/// of the fields.
struct EmbeddedAllPackages {
    format_version: u32,
    /// The last snapshot date of the data, `YYYY-MM-DD`.
    cutoff: String,
    /// Bioconductor releases, e.g. `3.10`, empty for CRAN.
    releases: Vec<String>,
    /// Per package.
    packages: Vec<String>,
    /// Per package, the number of its records.
    record_counts: Vec<u32>,
    /// Per record.
    versions: Vec<String>,
    /// Per record, days since `EPOCH` for the first record of a package,
    /// days since the previous record of the package for the others.
    snapshots: Vec<i32>,
    /// Per record, the `Id` field, if kept.
    ids: Vec<Option<[u8; 32]>>,
    /// Per record, `URL_*`.
    url_kinds: Vec<u8>,
    /// Per `URL_STORED` record, the `DownloadURL`.
    download_urls: Vec<String>,
    /// Per record, index into `releases`. Empty for CRAN.
    release_idx: Vec<u8>,
    /// Per `URL_BIOC` record, the repository part of the URL, e.g. `bioc`,
    /// `data/annotation`. `None`: same as in the previous `URL_BIOC` record
    /// of the package.
    repos: Vec<Option<String>>,
    /// Per record, the names of its other fields, comma separated. `None`:
    /// same as in the previous record of the package.
    field_names: Vec<Option<String>>,
    /// Per field name, one entry per record that has the field. `None`: same
    /// value as in the previous record of the package.
    fields: BTreeMap<String, Vec<Option<String>>>,
}

/// One version of a package, an ALLPACKAGES record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub package: String,
    pub version: String,
    /// `YYYY-MM-DD`.
    pub snapshot: String,
    /// The `Id` field, lowercase hex.
    pub id: Option<String>,
    /// The Bioconductor release, `None` for CRAN.
    pub release: Option<String>,
    /// The `DownloadURL` field, relative to the ALLPACKAGES URL.
    pub download_url: String,
    /// All other fields, in their original order.
    pub fields: Vec<(String, String)>,
}

/// The decoded data.
#[derive(Debug, Clone)]
pub struct Embedded {
    /// The last snapshot date of the data, `YYYY-MM-DD`.
    pub cutoff: String,
    /// The last `# <timestamp>` comment of the ALLPACKAGES file the data
    /// comes from, e.g. `2026-11-30 13:59:33`. The metadata server appends
    /// one after each update, so this says exactly which records are
    /// embedded. If the file has no timestamp comment, the time it was
    /// downloaded to build the data. `None` for Bioconductor, see `release_timestamps`.
    pub timestamp: Option<String>,
    /// For Bioconductor, the same per release. For a file without a
    /// timestamp comment, the time it was downloaded to build the data.
    pub release_timestamps: BTreeMap<String, String>,
    pub records: Vec<Record>,
}

/// Sort records the way they are stored: by package name, keeping their
/// order within a package.
pub fn sort_records(records: &mut [Record]) {
    records.sort_by(|a, b| a.package.cmp(&b.package));
}

/// Encode `records`. `keep_id(package)` says whether the `Id` of the
/// package's records is kept. `timestamp` and `release_timestamps` are
/// stored as is, see [`Embedded`].
pub fn encode(
    records: &[Record],
    keep_id: impl Fn(&str) -> bool,
    timestamp: Option<&str>,
    release_timestamps: &BTreeMap<String, String>,
) -> Result<Vec<u8>, String> {
    let mut records = records.to_vec();
    sort_records(&mut records);

    let mut releases: Vec<String> = records.iter().filter_map(|r| r.release.clone()).collect();
    releases.sort_by_key(|r| release_key(r));
    releases.dedup();
    let is_bioc = !releases.is_empty();
    if is_bioc && records.iter().any(|r| r.release.is_none()) {
        return Err("either all or no records must have a release".to_string());
    }
    if releases.len() > 256 {
        return Err("too many releases".to_string());
    }
    if let Some(rel) = release_timestamps.keys().find(|r| !releases.contains(r)) {
        return Err(format!("timestamp for release {} without records", rel));
    }

    let mut out = EmbeddedAllPackages {
        format_version: FORMAT_VERSION,
        cutoff: records
            .iter()
            .map(|r| r.snapshot.clone())
            .max()
            .unwrap_or_default(),
        releases: releases.clone(),
        packages: vec![],
        record_counts: vec![],
        versions: vec![],
        snapshots: vec![],
        ids: vec![],
        url_kinds: vec![],
        download_urls: vec![],
        release_idx: vec![],
        repos: vec![],
        field_names: vec![],
        fields: BTreeMap::new(),
    };

    let mut prev: Option<&Record> = None;
    let mut prev_repo: Option<String> = None;
    for r in &records {
        let same_pkg = prev.is_some_and(|p| p.package == r.package);
        if !same_pkg {
            out.packages.push(r.package.clone());
            out.record_counts.push(0);
            prev = None;
            prev_repo = None;
        }
        *out.record_counts.last_mut().unwrap() += 1;
        out.versions.push(r.version.clone());

        let days = date_to_days(&r.snapshot).ok_or_else(|| {
            format!(
                "bad Snapshot of {} {}: {}",
                r.package, r.version, r.snapshot
            )
        })?;
        let base = match prev {
            Some(p) => date_to_days(&p.snapshot).unwrap_or(0),
            None => 0,
        };
        out.snapshots.push(
            i32::try_from(days - base)
                .map_err(|_| format!("Snapshot out of range: {} {}", r.package, r.version))?,
        );

        out.ids.push(match &r.id {
            Some(id) if keep_id(&r.package) => Some(
                hex_to_bytes(id).ok_or_else(|| format!("bad Id of {} {}", r.package, r.version))?,
            ),
            _ => None,
        });

        if let Some(rel) = &r.release {
            out.release_idx
                .push(releases.iter().position(|x| x == rel).unwrap() as u8);
        }

        // URL
        let file = format!("{}_{}.tar.gz", r.package, r.version);
        let url = &r.download_url;
        if *url == format!("{}/src/contrib/{}", r.snapshot, file) {
            out.url_kinds.push(URL_CONTRIB);
        } else if *url == format!("{}/src/contrib/Archive/{}/{}", r.snapshot, r.package, file) {
            out.url_kinds.push(URL_ARCHIVE);
        } else if let Some(repo) = r
            .release
            .as_ref()
            .and_then(|rel| bioc_repo(url, &r.snapshot, rel, &file))
        {
            out.url_kinds.push(URL_BIOC);
            if prev_repo.as_deref() == Some(repo) {
                out.repos.push(None);
            } else {
                out.repos.push(Some(repo.to_string()));
                prev_repo = Some(repo.to_string());
            }
        } else {
            out.url_kinds.push(URL_STORED);
            out.download_urls.push(url.clone());
        }

        // other fields
        let names: Vec<&str> = r.fields.iter().map(|(k, _)| k.as_str()).collect();
        if let Some(name) = names.iter().find(|n| n.contains(',') || n.is_empty()) {
            return Err(format!("bad field name: '{}'", name));
        }
        let names = names.join(",");
        let prev_names = prev.map(|p| {
            p.fields
                .iter()
                .map(|(k, _)| k.as_str())
                .collect::<Vec<_>>()
                .join(",")
        });
        out.field_names
            .push(if prev_names.as_deref() == Some(names.as_str()) {
                None
            } else {
                Some(names)
            });
        for (k, v) in &r.fields {
            let prev_value =
                prev.and_then(|p| p.fields.iter().find(|(pk, _)| pk == k).map(|(_, pv)| pv));
            out.fields
                .entry(k.clone())
                .or_default()
                .push(if prev_value == Some(v) {
                    None
                } else {
                    Some(v.clone())
                });
        }

        prev = Some(r);
    }

    let mut columns = BTreeMap::new();
    columns.insert("packages".to_string(), pack_text(&out.packages)?);
    columns.insert("record_counts".to_string(), pack(&out.record_counts)?);
    columns.insert("versions".to_string(), pack_text(&out.versions)?);
    columns.insert("snapshots".to_string(), pack(&out.snapshots)?);
    columns.insert("ids".to_string(), pack(&out.ids)?);
    columns.insert("url_kinds".to_string(), pack(&out.url_kinds)?);
    columns.insert("download_urls".to_string(), pack_text(&out.download_urls)?);
    columns.insert("release_idx".to_string(), pack(&out.release_idx)?);
    columns.insert("repos".to_string(), pack_opt_text(&out.repos)?);
    columns.insert("field_names".to_string(), pack_opt_text(&out.field_names)?);
    for (name, values) in &out.fields {
        columns.insert(format!("F:{}", name), pack_opt_text(values)?);
    }
    let packed = Packed {
        format_version: out.format_version,
        cutoff: out.cutoff,
        timestamp: timestamp.map(str::to_string),
        release_timestamps: release_timestamps.clone(),
        releases: out.releases,
        columns,
    };
    postcard::to_stdvec(&packed).map_err(|e| e.to_string())
}

fn pack<T: Serialize>(column: &T) -> Result<Vec<u8>, String> {
    let bytes = postcard::to_stdvec(column).map_err(|e| e.to_string())?;
    zstd::encode_all(&bytes[..], ZSTD_LEVEL).map_err(|e| e.to_string())
}

/// A text column: each entry followed by `\0`. `None` entries are `SAME`.
const SAME: &str = "\x01";

fn pack_opt_text(column: &[Option<String>]) -> Result<Vec<u8>, String> {
    let mut text = String::new();
    for value in column {
        let value = value.as_deref().map_or(Ok(SAME), |v| {
            if v.contains('\0') || v == SAME {
                Err(format!("value cannot be stored: {:?}", v))
            } else {
                Ok(v)
            }
        })?;
        text.push_str(value);
        text.push('\0');
    }
    zstd::encode_all(text.as_bytes(), ZSTD_LEVEL).map_err(|e| e.to_string())
}

fn pack_text(column: &[String]) -> Result<Vec<u8>, String> {
    if column.iter().any(|v| v.as_str() == SAME) {
        return Err(format!("value cannot be stored: {:?}", SAME));
    }
    pack_opt_text(&column.iter().cloned().map(Some).collect::<Vec<_>>())
}

fn column(packed: &Packed, name: &str) -> Result<Vec<u8>, String> {
    let data = packed
        .columns
        .get(name)
        .ok_or_else(|| format!("embedded ALLPACKAGES data has no column {}", name))?;
    zstd::decode_all(&data[..]).map_err(|e| e.to_string())
}

fn unpack<T: serde::de::DeserializeOwned>(packed: &Packed, name: &str) -> Result<T, String> {
    postcard::from_bytes(&column(packed, name)?).map_err(|e| e.to_string())
}

fn unpack_opt_text(packed: &Packed, name: &str) -> Result<Vec<Option<String>>, String> {
    let text = String::from_utf8(column(packed, name)?).map_err(|e| e.to_string())?;
    if text.is_empty() {
        return Ok(vec![]);
    }
    let text = text
        .strip_suffix('\0')
        .ok_or_else(|| format!("corrupt column {}", name))?;
    Ok(text
        .split('\0')
        .map(|v| if v == SAME { None } else { Some(v.to_string()) })
        .collect())
}

fn unpack_text(packed: &Packed, name: &str) -> Result<Vec<String>, String> {
    unpack_opt_text(packed, name)?
        .into_iter()
        .map(|v| v.ok_or_else(|| format!("corrupt column {}", name)))
        .collect()
}

/// Decode data written by [`encode`].
pub fn decode(data: &[u8]) -> Result<Embedded, String> {
    let packed: Packed = postcard::from_bytes(data).map_err(|e| e.to_string())?;
    if packed.format_version != FORMAT_VERSION {
        return Err(format!(
            "unsupported embedded ALLPACKAGES format version {}",
            packed.format_version
        ));
    }
    let mut fields = BTreeMap::new();
    for name in packed.columns.keys() {
        if let Some(field) = name.strip_prefix("F:") {
            fields.insert(field.to_string(), unpack_opt_text(&packed, name)?);
        }
    }
    let timestamp = packed.timestamp.clone();
    let release_timestamps = packed.release_timestamps.clone();
    let ea = EmbeddedAllPackages {
        format_version: packed.format_version,
        packages: unpack_text(&packed, "packages")?,
        record_counts: unpack(&packed, "record_counts")?,
        versions: unpack_text(&packed, "versions")?,
        snapshots: unpack(&packed, "snapshots")?,
        ids: unpack(&packed, "ids")?,
        url_kinds: unpack(&packed, "url_kinds")?,
        download_urls: unpack_text(&packed, "download_urls")?,
        release_idx: unpack(&packed, "release_idx")?,
        repos: unpack_opt_text(&packed, "repos")?,
        field_names: unpack_opt_text(&packed, "field_names")?,
        fields,
        cutoff: packed.cutoff,
        releases: packed.releases,
    };
    let n = ea.versions.len();
    let is_bioc = !ea.releases.is_empty();
    if ea.packages.len() != ea.record_counts.len()
        || ea.record_counts.iter().map(|&c| c as usize).sum::<usize>() != n
        || ea.snapshots.len() != n
        || ea.ids.len() != n
        || ea.url_kinds.len() != n
        || ea.field_names.len() != n
        || ea.release_idx.len() != if is_bioc { n } else { 0 }
    {
        return Err("corrupt embedded ALLPACKAGES data".to_string());
    }

    let corrupt = || "corrupt embedded ALLPACKAGES data".to_string();
    let mut field_iters: HashMap<&str, std::slice::Iter<Option<String>>> = ea
        .fields
        .iter()
        .map(|(k, v)| (k.as_str(), v.iter()))
        .collect();
    let mut urls = ea.download_urls.into_iter();
    let mut repos = ea.repos.into_iter();
    let mut versions = ea.versions.into_iter();
    let mut records = Vec::with_capacity(n);
    let mut i = 0;
    for (package, count) in ea.packages.into_iter().zip(ea.record_counts) {
        let mut prev_names: Option<String> = None;
        let mut prev_fields: Vec<(String, String)> = vec![];
        let mut prev_repo: Option<String> = None;
        let mut days: i64 = 0;
        for _ in 0..count {
            let version = versions.next().ok_or_else(corrupt)?;
            days += ea.snapshots[i] as i64;
            let snapshot = days_to_date(days);
            let release = if is_bioc {
                Some(
                    ea.releases
                        .get(ea.release_idx[i] as usize)
                        .ok_or_else(corrupt)?
                        .clone(),
                )
            } else {
                None
            };
            let file = format!("{}_{}.tar.gz", package, version);
            let download_url = match ea.url_kinds[i] {
                URL_CONTRIB => format!("{}/src/contrib/{}", snapshot, file),
                URL_ARCHIVE => format!("{}/src/contrib/Archive/{}/{}", snapshot, package, file),
                URL_BIOC => {
                    if let Some(repo) = repos.next().ok_or_else(corrupt)? {
                        prev_repo = Some(repo);
                    }
                    format!(
                        "{}/packages/{}/{}/src/contrib/{}",
                        snapshot,
                        release.as_deref().ok_or_else(corrupt)?,
                        prev_repo.as_deref().ok_or_else(corrupt)?,
                        file
                    )
                }
                URL_STORED => urls.next().ok_or_else(corrupt)?,
                _ => return Err(corrupt()),
            };

            if let Some(names) = &ea.field_names[i] {
                prev_names = Some(names.clone());
            }
            let names = prev_names.as_deref().ok_or_else(corrupt)?;
            let mut fields = Vec::new();
            for name in names.split(',').filter(|s| !s.is_empty()) {
                let value = match field_iters.get_mut(name).and_then(|it| it.next()) {
                    Some(Some(v)) => v.clone(),
                    Some(None) => prev_fields
                        .iter()
                        .find(|(k, _)| k == name)
                        .map(|(_, v)| v.clone())
                        .ok_or_else(corrupt)?,
                    None => return Err(corrupt()),
                };
                fields.push((name.to_string(), value));
            }
            prev_fields = fields.clone();

            records.push(Record {
                package: package.clone(),
                version,
                snapshot,
                id: ea.ids[i].map(|id| bytes_to_hex(&id)),
                release,
                download_url,
                fields,
            });
            i += 1;
        }
    }

    Ok(Embedded {
        cutoff: ea.cutoff,
        timestamp,
        release_timestamps,
        records,
    })
}

/// The `<repo>` of a Bioconductor URL
/// `<snapshot>/packages/<release>/<repo>/src/contrib/<file>`.
fn bioc_repo<'a>(url: &'a str, snapshot: &str, release: &str, file: &str) -> Option<&'a str> {
    let rest = url
        .strip_prefix(snapshot)?
        .strip_prefix("/packages/")?
        .strip_prefix(release)?
        .strip_prefix('/')?;
    let repo = rest.strip_suffix(file)?.strip_suffix("/src/contrib/")?;
    if repo.is_empty() {
        None
    } else {
        Some(repo)
    }
}

/// Sort key of a Bioconductor release, so that `3.9` < `3.10`.
fn release_key(release: &str) -> Vec<u64> {
    release.split('.').map(|x| x.parse().unwrap_or(0)).collect()
}

// Days since 1970-01-01 of a civil date, from Howard Hinnant's algorithm.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Civil date (year, month, day) of a day number since 1970-01-01.
pub(crate) fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if m <= 2 {
            yoe + era * 400 + 1
        } else {
            yoe + era * 400
        },
        m,
        d,
    )
}

fn date_to_days(date: &str) -> Option<i64> {
    let mut parts = date.splitn(3, '-');
    let y: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let d: i64 = parts.next()?.parse().ok()?;
    if date.len() != 10 || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let days = days_from_civil(y, m, d) - days_from_civil(EPOCH.0, EPOCH.1, EPOCH.2);
    if days_to_date(days) != date {
        return None;
    }
    Some(days)
}

fn days_to_date(days: i64) -> String {
    let (y, m, d) = civil_from_days(days + days_from_civil(EPOCH.0, EPOCH.1, EPOCH.2));
    format!("{:04}-{:02}-{:02}", y, m, d)
}

fn hex_to_bytes(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    // Only lowercase hex round-trips.
    if bytes_to_hex(&out) != hex {
        return None;
    }
    Some(out)
}

fn bytes_to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(pkg: &str, ver: &str, snap: &str, url: &str, fields: &[(&str, &str)]) -> Record {
        Record {
            package: pkg.to_string(),
            version: ver.to_string(),
            snapshot: snap.to_string(),
            id: Some(format!("{:064x}", ver.len())),
            release: None,
            download_url: url.to_string(),
            fields: fields
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        }
    }

    #[test]
    fn dates() {
        assert_eq!(date_to_days("2017-10-10"), Some(0));
        assert_eq!(date_to_days("2017-10-11"), Some(1));
        assert_eq!(date_to_days("2020-03-01"), Some(873));
        assert_eq!(days_to_date(873), "2020-03-01");
        assert_eq!(date_to_days("2021-02-29"), None);
        assert_eq!(date_to_days("2021-2-1"), None);
        for d in 0..20000 {
            assert_eq!(date_to_days(&days_to_date(d)), Some(d));
        }
    }

    #[test]
    fn round_trip() {
        let records = vec![
            rec(
                "b",
                "1.0",
                "2017-10-10",
                "2017-10-10/src/contrib/Archive/b/b_1.0.tar.gz",
                &[("Imports", "x,\n    y"), ("License", "MIT")],
            ),
            rec(
                "a",
                "0.1",
                "2018-01-02",
                "2018-01-02/src/contrib/a_0.1.tar.gz",
                &[("License", "GPL")],
            ),
            rec(
                "b",
                "1.1",
                "2019-05-06",
                "2019-05-06/src/contrib/b_1.1.tar.gz",
                &[("Imports", "x,\n    y"), ("License", "GPL")],
            ),
            rec(
                "b",
                "1.2",
                "2019-05-07",
                "2019-05-07/src/contrib/3.6.0/Recommended/b_1.2.tar.gz",
                &[("License", "GPL"), ("Imports", "x,\n    y")],
            ),
            rec(
                "b",
                "1.3",
                "2019-05-08",
                "2019-05-08/src/contrib/b_1.3.tar.gz",
                &[],
            ),
        ];
        let data = encode(
            &records,
            |p| p == "b",
            Some("2019-05-08 10:11:12"),
            &BTreeMap::new(),
        )
        .unwrap();
        let got = decode(&data).unwrap();
        assert_eq!(got.cutoff, "2019-05-08");
        assert_eq!(got.timestamp.as_deref(), Some("2019-05-08 10:11:12"));
        assert!(got.release_timestamps.is_empty());

        let mut want = records.clone();
        sort_records(&mut want);
        for r in want.iter_mut().filter(|r| r.package != "b") {
            r.id = None;
        }
        assert_eq!(got.records, want);
        assert_eq!(got.records[0].package, "a");
        assert_eq!(got.records[1].version, "1.0");
    }

    #[test]
    fn round_trip_bioc() {
        let mut records = vec![];
        for (rel, repo) in [
            ("3.10", "bioc"),
            ("3.9", "bioc"),
            ("3.11", "data/annotation"),
        ] {
            let mut r = rec(
                "p",
                "1.0",
                "2020-05-28",
                &format!(
                    "2020-05-28/packages/{}/{}/src/contrib/p_1.0.tar.gz",
                    rel, repo
                ),
                &[("Depends", "R")],
            );
            r.release = Some(rel.to_string());
            records.push(r);
        }
        let mut odd = records[0].clone();
        odd.download_url = "elsewhere/p_1.0.tar.gz".to_string();
        records.push(odd);

        let stamps = BTreeMap::from([("3.10".to_string(), "2020-05-28 01:02:03".to_string())]);
        let data = encode(&records, |_| false, None, &stamps).unwrap();
        let got = decode(&data).unwrap();
        assert_eq!(got.timestamp, None);
        assert_eq!(got.release_timestamps, stamps);
        let bad = BTreeMap::from([("3.8".to_string(), "x".to_string())]);
        assert!(encode(&records, |_| false, None, &bad).is_err());
        let mut want = records.clone();
        for r in want.iter_mut() {
            r.id = None;
        }
        assert_eq!(got.records, want);
    }

    #[test]
    fn mixed_releases_are_an_error() {
        let mut a = rec("p", "1.0", "2020-05-28", "x", &[]);
        let b = a.clone();
        a.release = Some("3.10".to_string());
        assert!(encode(&[a, b], |_| false, None, &BTreeMap::new()).is_err());
    }
}
