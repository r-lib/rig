//! Builds the embedded ALLPACKAGES data. This file is only compiled into
//! rig's build script (`build.rs`), not into rig itself.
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

use crate::allpackages_codec as codec;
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

    let mut linked: HashSet<String> = HashSet::new();
    for r in cran.iter().chain(bioc.iter()) {
        if let Some((_, v)) = r.fields.iter().find(|(k, _)| k == "LinkingTo") {
            for dep in v.split(',') {
                let name = dep.split('(').next().unwrap().trim();
                if !name.is_empty() {
                    linked.insert(name.to_string());
                }
            }
        }
    }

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
    let status = Command::new("curl")
        .args(["-fsSL", "--retry", "3", "-o"])
        .arg(&tmp)
        .arg(url)
        .status()
        .map_err(|e| format!("cannot run curl to download {}: {}", url, e))?;
    if !status.success() {
        let _ = fs::remove_file(&tmp);
        return Err(format!("downloading {} failed ({})", url, status));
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

/// The records of an ALLPACKAGES file, and its last timestamp comment, if
/// any. The timestamp must be the last line of the file, otherwise it does
/// not cover all records.
fn read_records(
    path: &Path,
    release: Option<&str>,
) -> Result<(Vec<Record>, Option<String>), String> {
    let compressed =
        fs::read(path).map_err(|e| format!("cannot read {}: {}", path.display(), e))?;
    let bytes =
        zstd::decode_all(&compressed[..]).map_err(|e| format!("{}: {}", path.display(), e))?;
    let text = String::from_utf8(bytes).map_err(|e| format!("{}: {}", path.display(), e))?;

    let timestamp = text.lines().rev().find_map(timestamp_comment);
    if let Some(ts) = timestamp {
        let last = text.lines().rev().find(|l| !l.trim().is_empty());
        if last.and_then(timestamp_comment) != Some(ts) {
            return Err(format!(
                "{}: records after the last timestamp comment ({})",
                path.display(),
                ts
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
                    .ok_or_else(|| format!("{}: continuation line first", path.display()))?;
                last.1.push('\n');
                last.1.push_str(line);
                continue;
            }
            let (k, v) = line
                .split_once(':')
                .ok_or_else(|| format!("{}: bad line: {}", path.display(), line))?;
            fields.push((k.to_string(), v.trim_start().to_string()));
        }
        if fields.is_empty() {
            continue;
        }
        let get = |k: &str| fields.iter().find(|(f, _)| f == k).map(|(_, v)| v.clone());
        let need = |k: &str| {
            get(k).ok_or_else(|| format!("{}: record without {}: {:?}", path.display(), k, fields))
        };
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
