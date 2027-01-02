//! Builds the embedded ALLPACKAGES data. This file is compiled into rig's
//! build script (`build.rs`), and into rig itself only for its tests.
//!
//! It downloads the current ALLPACKAGES files of CRAN and of the
//! Bioconductor releases from 3.10 (the releases listed in
//! `src/data/r-version-to-bioc-version.json`) with `curl`, and writes
//! `allpackages-cran.bin` and `allpackages-bioc.bin` to `OUT_DIR`, which
//! `mod.rs` embeds. The build fails if the download fails.
//!
//! The downloads are kept in `allpackages-download` in cargo's target
//! directory, shared by all builds (profiles, targets, `cargo test`,
//! `cargo clippy`, ...), so once the files are there, builds work offline.
//! The data is only rebuilt if the downloads or the format code changed.
//! Set `RIG_ALLPACKAGES_REFRESH=1` to download the files again (cargo only
//! reruns the build script if some file of the package changed, e.g. after
//! `touch build.rs`), or run `cargo clean`.
//!
//! The `Id` field is only kept for packages that some CRAN or Bioconductor
//! package names in `LinkingTo`. `SHA256` is dropped. After encoding, the
//! data is decoded again and compared to the input, so a bug in the format
//! cannot go unnoticed.
//!
//! The metadata server appends a `# <timestamp>` comment line after each
//! update of an ALLPACKAGES file. The last one is stored with the data, so
//! it is known exactly which records are embedded. A file without a
//! timestamp comment gets the time it was downloaded (UTC).

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use super::codec;
use codec::Record;

const CRAN_URL: &str = "https://ppm.r-pkg.org/v1/ALLPACKAGES.zst";
const BIOC_URL: &str = "https://ppm-bioc.r-pkg.org/v1/{release}/ALLPACKAGES.zst";

/// The first embedded Bioconductor release.
const FIRST_BIOC_RELEASE: (u64, u64) = (3, 10);

/// Build the data in `out_dir`. `bioc_versions_json` is the content of
/// `src/data/r-version-to-bioc-version.json`. `fingerprint` identifies the
/// code that builds the data; if it and the downloads did not change, the
/// data is not rebuilt.
pub fn generate(out_dir: &Path, bioc_versions_json: &str, fingerprint: &str) -> Result<(), String> {
    let dl_dir = download_dir(out_dir);
    fs::create_dir_all(&dl_dir).map_err(|e| format!("{}: {}", dl_dir.display(), e))?;
    let refresh = std::env::var("RIG_ALLPACKAGES_REFRESH").is_ok_and(|v| !v.is_empty());

    let releases = bioc_releases(bioc_versions_json)?;
    let mut downloads = vec![(None, CRAN_URL.to_string(), dl_dir.join("cran.zst"))];
    for rel in &releases {
        downloads.push((
            Some(rel.clone()),
            BIOC_URL.replace("{release}", rel),
            dl_dir.join(format!("bioc-{}.zst", rel)),
        ));
    }
    for (_, url, path) in &downloads {
        if refresh || !path.exists() {
            download(url, path)?;
        }
    }

    // Another build may have downloaded newer files into the shared cache,
    // so the fingerprint also covers the size and time of each download.
    let mut fingerprint = fingerprint.to_string();
    for (_, _, path) in &downloads {
        let meta = fs::metadata(path).map_err(|e| format!("{}: {}", path.display(), e))?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        fingerprint.push_str(&format!("\n{} {} {}", path.display(), meta.len(), mtime));
    }

    let cran_out = out_dir.join("allpackages-cran.bin");
    let bioc_out = out_dir.join("allpackages-bioc.bin");
    let stamp = out_dir.join("allpackages.fingerprint");
    if cran_out.exists()
        && bioc_out.exists()
        && fs::read_to_string(&stamp).ok().as_deref() == Some(fingerprint.as_str())
    {
        return Ok(());
    }

    let mut cran = Vec::new();
    let mut cran_timestamp = String::new();
    let mut bioc = Vec::new();
    let mut bioc_timestamps = BTreeMap::new();
    for (release, _, path) in &downloads {
        let (records, timestamp) = read_records(path, release.as_deref())?;
        let timestamp = match timestamp {
            Some(ts) => ts,
            None => format_timestamp(
                fs::metadata(path)
                    .and_then(|m| m.modified())
                    .map_err(|e| format!("{}: {}", path.display(), e))?,
            ),
        };
        match release {
            None => {
                cran = records;
                cran_timestamp = timestamp;
            }
            Some(rel) => {
                bioc.extend(records);
                bioc_timestamps.insert(rel.clone(), timestamp);
            }
        }
    }

    let linked = linked_packages(cran.iter().chain(bioc.iter()));

    let no_timestamps = BTreeMap::new();
    for (path, records, timestamp, release_timestamps) in [
        (
            &cran_out,
            cran,
            Some(cran_timestamp.as_str()),
            &no_timestamps,
        ),
        (&bioc_out, bioc, None, &bioc_timestamps),
    ] {
        let keep_id = |p: &str| linked.contains(p);
        let data = codec::encode(&records, keep_id, timestamp, release_timestamps)?;
        check(&records, &data, keep_id)?;
        fs::write(path, &data).map_err(|e| format!("cannot write {}: {}", path.display(), e))?;
    }
    fs::write(&stamp, fingerprint).map_err(|e| e.to_string())?;
    Ok(())
}

/// The packages that some record names in `LinkingTo`. These keep their
/// `Id` field.
fn linked_packages<'a>(records: impl Iterator<Item = &'a Record>) -> HashSet<String> {
    let mut linked = HashSet::new();
    for r in records {
        if let Some((_, v)) = r.fields.iter().find(|(k, _)| k == "LinkingTo") {
            for dep in v.split(',') {
                let name = dep.split('(').next().unwrap().trim();
                if !name.is_empty() {
                    linked.insert(name.to_string());
                }
            }
        }
    }
    linked
}

/// The shared download cache: `allpackages-download` in cargo's target
/// directory, the closest parent of `out_dir` with cargo's `CACHEDIR.TAG`
/// file. If there is none, `out_dir` itself.
fn download_dir(out_dir: &Path) -> PathBuf {
    let base = out_dir
        .ancestors()
        .find(|dir| dir.join("CACHEDIR.TAG").is_file())
        .unwrap_or(out_dir);
    base.join("allpackages-download")
}

/// The Bioconductor releases to embed: the ones in
/// `r-version-to-bioc-version.json`, from `FIRST_BIOC_RELEASE`.
fn bioc_releases(json: &str) -> Result<Vec<String>, String> {
    let mut releases = Vec::new();
    for part in json.split("\"bioc_version\"").skip(1) {
        let rel = part
            .split('"')
            .nth(1)
            .ok_or("cannot parse r-version-to-bioc-version.json")?;
        let mut nums = rel.split('.').map(|x| x.parse::<u64>());
        match (nums.next(), nums.next()) {
            (Some(Ok(major)), Some(Ok(minor))) => {
                if (major, minor) >= FIRST_BIOC_RELEASE && !releases.iter().any(|r| r == rel) {
                    releases.push(rel.to_string());
                }
            }
            _ => return Err(format!("bad Bioconductor version: {}", rel)),
        }
    }
    if releases.is_empty() {
        return Err("no Bioconductor releases in r-version-to-bioc-version.json".to_string());
    }
    Ok(releases)
}

fn download(url: &str, path: &Path) -> Result<(), String> {
    // Unique, as several builds may download at the same time. Renaming the
    // complete file into place is atomic, so the others never see a partial
    // download.
    let tmp = PathBuf::from(format!("{}.{}.tmp", path.display(), std::process::id()));
    // curl's --retry only retries some errors, not e.g. a connection reset
    // during the transfer (exit status 56), and --retry-all-errors needs a
    // newer curl than some build containers have, so retry here as well.
    const ATTEMPTS: u32 = 4;
    let mut attempt = 1;
    loop {
        let status = Command::new("curl")
            .args(["-fsSL", "--retry", "3", "-o"])
            .arg(&tmp)
            .arg(url)
            .status()
            .map_err(|e| format!("cannot run curl to download {}: {}", url, e))?;
        if status.success() {
            break;
        }
        let _ = fs::remove_file(&tmp);
        if attempt >= ATTEMPTS {
            return Err(format!(
                "downloading {} failed after {} attempts ({})",
                url, ATTEMPTS, status
            ));
        }
        println!(
            "cargo:warning=downloading {} failed ({}), retrying",
            url, status
        );
        std::thread::sleep(std::time::Duration::from_secs(5 * attempt as u64));
        attempt += 1;
    }
    fs::rename(&tmp, path).map_err(|e| e.to_string())
}

/// Decode `data` and compare it to `records`, which it was encoded from.
fn check(records: &[Record], data: &[u8], keep_id: impl Fn(&str) -> bool) -> Result<(), String> {
    let got = codec::decode(data)?;
    let mut want = records.to_vec();
    codec::sort_records(&mut want);
    for r in want.iter_mut() {
        if !keep_id(&r.package) {
            r.id = None;
        }
    }
    if got.records.len() != want.len() {
        return Err(format!(
            "round trip: {} records instead of {}",
            got.records.len(),
            want.len()
        ));
    }
    for (g, w) in got.records.iter().zip(want.iter()) {
        if g != w {
            return Err(format!("round trip differs:\n{:?}\n{:?}", g, w));
        }
    }
    Ok(())
}

/// The fields that are not stored as other fields.
const SPECIAL: &[&str] = &[
    "Package",
    "Version",
    "Snapshot",
    "Id",
    "DownloadURL",
    "SHA256",
];

/// `time` (UTC) as `YYYY-MM-DD HH:MM:SS`, the format of the timestamp
/// comments.
fn format_timestamp(time: SystemTime) -> String {
    let secs = time
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let (y, m, d) = codec::civil_from_days(secs.div_euclid(86400));
    let t = secs.rem_euclid(86400);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        y,
        m,
        d,
        t / 3600,
        t / 60 % 60,
        t % 60
    )
}

/// Is `line` a timestamp comment, `# YYYY-MM-DD HH:MM:SS`? Returns the
/// timestamp.
fn timestamp_comment(line: &str) -> Option<&str> {
    let ts = line.strip_prefix("# ")?.trim_end();
    let b = ts.as_bytes();
    let ok = b.len() == 19
        && b.iter().enumerate().all(|(i, &c)| match i {
            4 | 7 => c == b'-',
            10 => c == b' ',
            13 | 16 => c == b':',
            _ => c.is_ascii_digit(),
        });
    if ok {
        Some(ts)
    } else {
        None
    }
}

/// The records of a zstd compressed ALLPACKAGES file, and its last
/// timestamp comment, if any, see [`parse_records`].
fn read_records(
    path: &Path,
    release: Option<&str>,
) -> Result<(Vec<Record>, Option<String>), String> {
    let compressed =
        fs::read(path).map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
    let bytes =
        zstd::decode_all(&compressed[..]).map_err(|e| format!("{}: {}", path.display(), e))?;
    let text = String::from_utf8(bytes).map_err(|e| format!("{}: {}", path.display(), e))?;
    parse_records(&text, &path.display().to_string(), release)
}

/// The records of the ALLPACKAGES file `text`, and its last timestamp
/// comment, if any. The timestamp must be the last line of the file,
/// otherwise it does not cover all records. `name` is used in errors.
fn parse_records(
    text: &str,
    name: &str,
    release: Option<&str>,
) -> Result<(Vec<Record>, Option<String>), String> {
    let timestamp = text.lines().rev().find_map(timestamp_comment);
    if let Some(ts) = timestamp {
        let last = text.lines().rev().find(|l| !l.trim().is_empty());
        if last.and_then(timestamp_comment) != Some(ts) {
            return Err(format!(
                "{}: records after the last timestamp comment ({})",
                name, ts
            ));
        }
    }
    let timestamp = timestamp.map(str::to_string);

    let mut records = Vec::new();
    for para in text.split("\n\n") {
        let mut fields: Vec<(String, String)> = Vec::new();
        for line in para.lines() {
            if line.starts_with('#') || line.is_empty() {
                continue;
            }
            if line.starts_with(' ') || line.starts_with('\t') {
                let last = fields
                    .last_mut()
                    .ok_or_else(|| format!("{}: continuation line first", name))?;
                last.1.push('\n');
                last.1.push_str(line);
                continue;
            }
            let (k, v) = line
                .split_once(':')
                .ok_or_else(|| format!("{}: bad line: {}", name, line))?;
            fields.push((k.to_string(), v.trim_start().to_string()));
        }
        if fields.is_empty() {
            continue;
        }
        let get = |k: &str| fields.iter().find(|(f, _)| f == k).map(|(_, v)| v.clone());
        let need =
            |k: &str| get(k).ok_or_else(|| format!("{}: record without {}: {:?}", name, k, fields));
        records.push(Record {
            package: need("Package")?,
            version: need("Version")?,
            snapshot: need("Snapshot")?,
            id: get("Id"),
            release: release.map(str::to_string),
            download_url: need("DownloadURL")?,
            fields: fields
                .iter()
                .filter(|(k, _)| !SPECIAL.contains(&k.as_str()))
                .cloned()
                .collect(),
        });
    }
    Ok((records, timestamp))
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/allpackages/ALLPACKAGES"
    ));

    fn field<'a>(r: &'a Record, key: &str) -> Option<&'a str> {
        r.fields
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn parse_records_reads_the_fixture() {
        let (records, timestamp) = parse_records(FIXTURE, "fixture", None).unwrap();
        // The last timestamp comment, not the first one. It may be on a
        // later day than the newest snapshot.
        assert_eq!(timestamp.as_deref(), Some("2017-12-07 03:15:42"));
        let names: Vec<_> = records.iter().map(|r| r.package.as_str()).collect();
        assert_eq!(names, ["AlgDesign", "Rcpp", "boot", "fastpkg"]);

        let alg = &records[0];
        assert_eq!(alg.version, "1.0-1");
        assert_eq!(alg.snapshot, "2017-10-10");
        assert_eq!(alg.release, None);
        assert_eq!(alg.id.as_deref(), Some(&"a".repeat(64)[..]));
        assert_eq!(
            alg.download_url,
            "2017-10-10/src/contrib/Archive/AlgDesign/AlgDesign_1.0-1.tar.gz"
        );
        // The special fields are not kept as other fields, the rest are, in
        // their original order.
        let keys: Vec<_> = alg.fields.iter().map(|(k, _)| k.as_str()).collect();
        assert_eq!(keys, ["Depends", "License", "NeedsCompilation"]);
        assert_eq!(field(alg, "License"), Some("GPL (>= 2)"));

        // Continuation lines are kept.
        assert_eq!(
            field(&records[1], "Imports"),
            Some("methods,\n        utils")
        );
    }

    #[test]
    fn parse_records_sets_the_release() {
        let (records, _) = parse_records(FIXTURE, "fixture", Some("3.10")).unwrap();
        assert!(records.iter().all(|r| r.release.as_deref() == Some("3.10")));
    }

    #[test]
    fn parse_records_without_timestamp() {
        let text: String = FIXTURE
            .lines()
            .filter(|l| !l.starts_with("# 20"))
            .map(|l| format!("{}\n", l))
            .collect();
        let (records, timestamp) = parse_records(&text, "fixture", None).unwrap();
        assert_eq!(records.len(), 4);
        assert_eq!(timestamp, None);
    }

    #[test]
    fn parse_records_errors() {
        let after = format!(
            "{}\nPackage: late\nVersion: 1.0\nSnapshot: 2017-12-08\n\
             DownloadURL: 2017-12-08/src/contrib/late_1.0.tar.gz\n",
            FIXTURE
        );
        let err = parse_records(&after, "fixture", None).unwrap_err();
        assert!(err.contains("records after the last timestamp comment"));

        let err = parse_records("Package: x\nnot a field\n", "fixture", None).unwrap_err();
        assert!(err.contains("bad line"));

        let err = parse_records("  continued\n", "fixture", None).unwrap_err();
        assert!(err.contains("continuation line first"));

        let err = parse_records("Package: x\nVersion: 1.0\n", "fixture", None).unwrap_err();
        assert!(err.contains("record without Snapshot"));
    }

    #[test]
    fn timestamp_comments() {
        assert_eq!(
            timestamp_comment("# 2026-12-04 04:32:46"),
            Some("2026-12-04 04:32:46")
        );
        assert_eq!(timestamp_comment("# Format-Version: 1.0"), None);
        assert_eq!(timestamp_comment("# 2026-12-04"), None);
        assert_eq!(timestamp_comment("2026-12-04 04:32:46"), None);
    }

    #[test]
    fn format_timestamp_is_utc() {
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_764_822_766);
        assert_eq!(format_timestamp(t), "2025-12-04 04:32:46");
    }

    #[test]
    fn linked_packages_reads_linking_to() {
        let (records, _) = parse_records(FIXTURE, "fixture", None).unwrap();
        let linked = linked_packages(records.iter());
        let want: HashSet<String> = ["Rcpp", "BH"].iter().map(|s| s.to_string()).collect();
        assert_eq!(linked, want);
    }

    #[test]
    fn fixture_round_trip() {
        let (records, timestamp) = parse_records(FIXTURE, "fixture", None).unwrap();
        let linked = linked_packages(records.iter());
        let keep_id = |p: &str| linked.contains(p);
        let data =
            codec::encode(&records, keep_id, timestamp.as_deref(), &BTreeMap::new()).unwrap();
        check(&records, &data, keep_id).unwrap();

        let got = codec::decode(&data).unwrap();
        assert_eq!(got.cutoff, "2017-12-06");
        assert_eq!(got.timestamp.as_deref(), Some("2017-12-07 03:15:42"));
        assert!(got.release_timestamps.is_empty());
        for r in &got.records {
            assert_eq!(r.id.is_some(), r.package == "Rcpp", "{}", r.package);
        }
        let boot = got.records.iter().find(|r| r.package == "boot").unwrap();
        assert_eq!(
            boot.download_url,
            "2017-12-06/src/contrib/3.5.0/Recommended/boot_1.3-20.tar.gz"
        );
    }

    #[test]
    fn read_records_decompresses() {
        let dir = std::env::temp_dir().join(format!("rig-allpackages-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("ALLPACKAGES.zst");
        fs::write(&path, zstd::encode_all(FIXTURE.as_bytes(), 0).unwrap()).unwrap();
        let got = read_records(&path, None);
        fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            got.unwrap(),
            parse_records(FIXTURE, "fixture", None).unwrap()
        );
    }
}
