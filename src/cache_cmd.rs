//! `rig cache info` and `rig cache clean`.
//!
//! rig's producers (binary indexes, built packages, downloaded package files,
//! CRAN-like databases, package manifests, git mirrors, ...) each write into
//! their own corner of `real_cache_dir()`, see [`crate::cache`]. Rather than
//! teach this module every producer's file-naming scheme, categories are
//! derived from the *name of the top-level entry* in the cache directory:
//! `built`, `packages`, `p3m`, `git-mirrors`, `url-pkgs` and `scripts` are their own
//! category, `metadata` collects every other kind of package metadata
//! (binary indexes, CRAN-like databases, package manifests, repo data), and
//! anything unrecognized left over at the cache root (e.g. stray files from
//! an older rig's layout) falls back to `metadata` too, so this module stays
//! correct without an update here.
//!
//! `locks` holds the lock files of rig processes that share the cache (see
//! [`crate::cache::lock_file_path`]). A plain `rig cache clean` leaves it
//! alone, and `rig cache clean --category locks` deletes only the lock files
//! that no process holds.

use std::error::Error;
use std::fs;
use std::path::Path;

use clap::ArgMatches;
use tabular::{row, Table};

use fs4::fs_std::FileExt;

use crate::cache::{cache_dir_is_rigs, real_cache_dir, CACHE_DIR_TAG, LOCKS_DIR};
use crate::output::OUTPUT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheCategory {
    Built,
    Packages,
    Metadata,
    P3m,
    GitMirrors,
    UrlPkgs,
    Scripts,
    Tools,
    Locks,
}

impl CacheCategory {
    const ALL: [CacheCategory; 9] = [
        CacheCategory::Built,
        CacheCategory::Packages,
        CacheCategory::Metadata,
        CacheCategory::P3m,
        CacheCategory::GitMirrors,
        CacheCategory::UrlPkgs,
        CacheCategory::Scripts,
        CacheCategory::Tools,
        CacheCategory::Locks,
    ];

    fn label(self) -> &'static str {
        match self {
            CacheCategory::Built => "Built",
            CacheCategory::Packages => "Packages",
            CacheCategory::Metadata => "Metadata",
            CacheCategory::P3m => "P3M status",
            CacheCategory::GitMirrors => "Git mirrors",
            CacheCategory::UrlPkgs => "URL packages",
            CacheCategory::Scripts => "Script environments",
            CacheCategory::Tools => "Tools",
            CacheCategory::Locks => "Lock files",
        }
    }

    // Also the top-level directory shown to the user in `rig cache info`:
    // every category has a real, single directory of its own.
    fn key(self) -> &'static str {
        match self {
            CacheCategory::Built => "built",
            CacheCategory::Packages => "packages",
            CacheCategory::Metadata => "metadata",
            CacheCategory::P3m => "p3m",
            CacheCategory::GitMirrors => "git-mirrors",
            CacheCategory::UrlPkgs => "url-pkgs",
            CacheCategory::Scripts => "scripts",
            CacheCategory::Tools => "tools",
            CacheCategory::Locks => LOCKS_DIR,
        }
    }
}

// Anything not recognized (e.g. a stray file left over from an older rig's
// cache layout) falls back to `Metadata`, the catch-all category.
fn classify_entry(name: &str) -> CacheCategory {
    match name {
        "built" => CacheCategory::Built,
        "packages" => CacheCategory::Packages,
        "p3m" => CacheCategory::P3m,
        "git-mirrors" => CacheCategory::GitMirrors,
        "url-pkgs" => CacheCategory::UrlPkgs,
        "scripts" => CacheCategory::Scripts,
        "tools" => CacheCategory::Tools,
        LOCKS_DIR => CacheCategory::Locks,
        _ => CacheCategory::Metadata,
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct Usage {
    size: u64,
    count: u64,
}

impl Usage {
    fn add(&mut self, other: Usage) {
        self.size += other.size;
        self.count += other.count;
    }
}

// Recurses into `path`, which is a directory. Missing/unreadable entries are
// skipped rather than failing the whole command: a cache directory is not
// something rig needs to be consistent, and a mid-walk race (another rig
// process cleaning up a stale file) is not an error either.
fn dir_usage(path: &Path) -> Usage {
    let mut usage = Usage::default();
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(_) => return usage,
    };
    for entry in entries.flatten() {
        // `DirEntry::metadata()` does not follow symlinks, so a symlink is
        // counted as a (small) file rather than recursed into.
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if meta.is_dir() {
            usage.add(dir_usage(&entry.path()));
        } else {
            usage.size += meta.len();
            usage.count += 1;
        }
    }
    usage
}

fn cache_breakdown(cache_dir: &Path) -> [Usage; CacheCategory::ALL.len()] {
    let mut totals = [Usage::default(); CacheCategory::ALL.len()];
    let entries = match fs::read_dir(cache_dir) {
        Ok(entries) => entries,
        Err(_) => return totals,
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name == CACHE_DIR_TAG {
            continue;
        }
        let category = classify_entry(&name.to_string_lossy());
        let meta = match entry.metadata() {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        let usage = if meta.is_dir() {
            dir_usage(&entry.path())
        } else {
            Usage {
                size: meta.len(),
                count: 1,
            }
        };
        let idx = CacheCategory::ALL
            .iter()
            .position(|c| *c == category)
            .expect("classify_entry() only returns values from CacheCategory::ALL");
        totals[idx].add(usage);
    }
    totals
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{:.1} {}", size, UNITS[unit])
    }
}

#[derive(serde::Serialize)]
struct CacheInfo {
    cache_dir: String,
    built_size: u64,
    built_count: u64,
    packages_size: u64,
    packages_count: u64,
    metadata_size: u64,
    metadata_count: u64,
    p3m_size: u64,
    p3m_count: u64,
    git_mirrors_size: u64,
    git_mirrors_count: u64,
    url_pkgs_size: u64,
    url_pkgs_count: u64,
    scripts_size: u64,
    scripts_count: u64,
    tools_size: u64,
    tools_count: u64,
    locks_size: u64,
    locks_count: u64,
    total_size: u64,
    total_count: u64,
}

pub fn sc_cache_info(args: &ArgMatches) -> Result<(), Box<dyn Error>> {
    let json = args.get_flag("json");
    let cache_dir = real_cache_dir()?;
    let totals = cache_breakdown(&cache_dir);
    let mut total = Usage::default();
    for usage in totals {
        total.add(usage);
    }

    if json {
        let info = CacheInfo {
            cache_dir: cache_dir.display().to_string(),
            built_size: totals[0].size,
            built_count: totals[0].count,
            packages_size: totals[1].size,
            packages_count: totals[1].count,
            metadata_size: totals[2].size,
            metadata_count: totals[2].count,
            p3m_size: totals[3].size,
            p3m_count: totals[3].count,
            git_mirrors_size: totals[4].size,
            git_mirrors_count: totals[4].count,
            url_pkgs_size: totals[5].size,
            url_pkgs_count: totals[5].count,
            scripts_size: totals[6].size,
            scripts_count: totals[6].count,
            tools_size: totals[7].size,
            tools_count: totals[7].count,
            locks_size: totals[8].size,
            locks_count: totals[8].count,
            total_size: total.size,
            total_count: total.count,
        };
        println!("{}", serde_json::to_string_pretty(&info)?);
    } else {
        let mut tab = Table::new("{:<}  {:<}  {:>}  {:>}");
        tab.add_row(row!("Category", "Directory", "Size", "Files"));
        for (cat, usage) in CacheCategory::ALL.iter().zip(totals.iter()) {
            tab.add_row(row!(
                cat.label(),
                cat.key(),
                human_size(usage.size),
                usage.count.to_string()
            ));
        }
        tab.add_row(row!(
            "Total",
            "",
            human_size(total.size),
            total.count.to_string()
        ));
        let rendered = tab.to_string();
        let header_width = rendered.lines().next().unwrap_or("").len();
        let lines: Vec<&str> = rendered.lines().collect();
        let (header, rest) = lines.split_first().unwrap();
        println!("{}", header);
        println!("{}", "-".repeat(header_width));
        let (total_line, body) = rest.split_last().unwrap();
        for line in body {
            println!("{}", line);
        }
        println!("{}", "-".repeat(header_width));
        println!("{}", total_line);
        println!();
        println!("Cache directory: {}", cache_dir.display());
    }

    Ok(())
}

pub fn sc_cache_clean(args: &ArgMatches) -> Result<(), Box<dyn Error>> {
    let category = args.get_one::<String>("category").map(|s| s.as_str());
    let cache_dir = real_cache_dir()?;

    let entries = match fs::read_dir(&cache_dir) {
        Ok(entries) => entries,
        Err(_) => {
            OUTPUT.status("Cache directory does not exist, nothing to clean.");
            return Ok(());
        }
    };

    require_rigs(&cache_dir, cache_dir_is_rigs(&cache_dir)?)?;

    let removed = remove_entries(entries, category);

    match category {
        Some(category) => OUTPUT.status(&format!(
            "Removed {} cache {} from {} ({})",
            removed,
            if removed == 1 { "entry" } else { "entries" },
            cache_dir.display(),
            category
        )),
        None => OUTPUT.status(&format!(
            "Removed {} cache {} from {}",
            removed,
            if removed == 1 { "entry" } else { "entries" },
            cache_dir.display()
        )),
    }

    Ok(())
}

fn require_rigs(cache_dir: &Path, is_rigs: bool) -> Result<(), Box<dyn Error>> {
    if !is_rigs {
        bail!(
            "{} does not appear to be a rig cache directory.",
            cache_dir.display()
        );
    }
    Ok(())
}

/// Delete the entries of a cache directory, only those of `category` if given,
/// and return how many were deleted. The cache directory tag always stays.
/// The lock files stay too, unless `category` is `locks`, and then only the
/// ones that no process holds go, see [`remove_unused_locks`].
fn remove_entries(entries: fs::ReadDir, category: Option<&str>) -> u32 {
    let mut removed = 0u32;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name == CACHE_DIR_TAG {
            continue;
        }
        let entry_category = classify_entry(&name);
        match category {
            Some(category) if entry_category.key() != category => continue,
            Some(_) if entry_category == CacheCategory::Locks => {
                removed += remove_unused_locks(&entry.path());
                continue;
            }
            None if entry_category == CacheCategory::Locks => continue,
            _ => {}
        }

        let path = entry.path();
        let result = if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        match result {
            Ok(()) => removed += 1,
            Err(err) => OUTPUT.warn(&format!("Cannot remove {}: {}", path.display(), err)),
        }
    }
    removed
}

/// Delete the lock files in `dir` that no process holds, and return how many
/// were deleted. Each one is deleted while locked here, so no other process
/// takes it in the meantime. A process that opened it earlier and takes it
/// once it is released here notices that it was deleted, see
/// [`crate::cache::lock_file_is_current`].
fn remove_unused_locks(dir: &Path) -> u32 {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return 0,
    };
    let mut removed = 0u32;
    let mut in_use = 0u32;
    for entry in entries.flatten() {
        let path = entry.path();
        let file = match fs::OpenOptions::new().write(true).open(&path) {
            Ok(file) => file,
            Err(err) => {
                OUTPUT.warn(&format!("Cannot remove {}: {}", path.display(), err));
                continue;
            }
        };
        if file.try_lock_exclusive().is_err() {
            in_use += 1;
            continue;
        }
        match fs::remove_file(&path) {
            Ok(()) => removed += 1,
            Err(err) => OUTPUT.warn(&format!("Cannot remove {}: {}", path.display(), err)),
        }
    }
    if in_use > 0 {
        OUTPUT.status(&format!(
            "Kept {} lock {} in use by other rig processes",
            in_use,
            if in_use == 1 { "file" } else { "files" }
        ));
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_known_and_unknown_entries() {
        assert_eq!(classify_entry("built"), CacheCategory::Built);
        assert_eq!(classify_entry("packages"), CacheCategory::Packages);
        assert_eq!(classify_entry("metadata"), CacheCategory::Metadata);
        assert_eq!(classify_entry("p3m"), CacheCategory::P3m);
        // Anything unrecognized (e.g. left over from an older rig's cache
        // layout) falls back to the metadata catch-all.
        assert_eq!(classify_entry("leftover-file"), CacheCategory::Metadata);
        assert_eq!(classify_entry("git-mirrors"), CacheCategory::GitMirrors);
        assert_eq!(classify_entry("url-pkgs"), CacheCategory::UrlPkgs);
        assert_eq!(classify_entry("scripts"), CacheCategory::Scripts);
        assert_eq!(classify_entry("tools"), CacheCategory::Tools);
        assert_eq!(classify_entry("locks"), CacheCategory::Locks);
    }

    fn cache_with_entries() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(CACHE_DIR_TAG), "").unwrap();
        fs::create_dir(tmp.path().join("packages")).unwrap();
        fs::write(tmp.path().join("packages").join("pkg.tar.gz"), b"1234567").unwrap();
        fs::create_dir(tmp.path().join("p3m")).unwrap();
        fs::write(tmp.path().join("stray.txt"), b"12").unwrap();
        tmp
    }

    #[test]
    fn remove_entries_keeps_the_tag() {
        let tmp = cache_with_entries();
        let removed = remove_entries(fs::read_dir(tmp.path()).unwrap(), None);
        assert_eq!(removed, 3);
        let left: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(left, [CACHE_DIR_TAG]);
    }

    #[test]
    fn remove_entries_takes_only_the_category() {
        let tmp = cache_with_entries();
        let removed = remove_entries(fs::read_dir(tmp.path()).unwrap(), Some("packages"));
        assert_eq!(removed, 1);
        assert!(!tmp.path().join("packages").exists());
        assert!(tmp.path().join("p3m").exists());
        assert!(tmp.path().join("stray.txt").exists());
        assert!(tmp.path().join(CACHE_DIR_TAG).exists());
    }

    #[test]
    fn remove_entries_keeps_the_locks() {
        let tmp = cache_with_entries();
        let locks = tmp.path().join(LOCKS_DIR);
        fs::create_dir(&locks).unwrap();
        fs::write(locks.join("free.lock"), b"").unwrap();

        remove_entries(fs::read_dir(tmp.path()).unwrap(), None);
        assert!(locks.join("free.lock").exists());
        remove_entries(fs::read_dir(tmp.path()).unwrap(), Some("metadata"));
        assert!(locks.join("free.lock").exists());
    }

    #[test]
    fn remove_entries_removes_only_the_unused_locks() {
        let tmp = cache_with_entries();
        let locks = tmp.path().join(LOCKS_DIR);
        fs::create_dir(&locks).unwrap();
        fs::write(locks.join("free.lock"), b"").unwrap();
        let held = crate::cache::open_lock_file(&locks.join("held.lock")).unwrap();
        held.lock_exclusive().unwrap();

        let removed = remove_entries(fs::read_dir(tmp.path()).unwrap(), Some(LOCKS_DIR));
        assert_eq!(removed, 1);
        assert!(!locks.join("free.lock").exists());
        assert!(locks.join("held.lock").exists());
        // Nothing else goes.
        assert!(tmp.path().join("packages").exists());
        assert!(tmp.path().join("stray.txt").exists());
    }

    #[test]
    fn the_cache_tag_is_not_counted() {
        let tmp = cache_with_entries();
        let totals = cache_breakdown(tmp.path());
        let total: u64 = totals.iter().map(|u| u.count).sum();
        // The package file and the stray file, not the tag.
        assert_eq!(total, 2);
    }

    #[test]
    fn require_rigs_refuses_a_directory_that_is_not() {
        let dir = Path::new("/some/dir");
        assert!(require_rigs(dir, true).is_ok());
        let err = require_rigs(dir, false).unwrap_err().to_string();
        assert!(err.contains("/some/dir"), "{}", err);
    }

    #[test]
    fn dir_usage_counts_files_recursively() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("a.txt"), b"hello").unwrap();
        let sub = tmp.path().join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("b.txt"), b"world!").unwrap();

        let usage = dir_usage(tmp.path());
        assert_eq!(usage.count, 2);
        assert_eq!(usage.size, 5 + 6);
    }

    #[test]
    fn cache_breakdown_groups_by_top_level_name() {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("packages")).unwrap();
        fs::write(tmp.path().join("packages").join("pkg.tar.gz"), b"1234567").unwrap();
        fs::create_dir(tmp.path().join("metadata")).unwrap();
        fs::create_dir(tmp.path().join("metadata").join("binaries")).unwrap();
        fs::write(
            tmp.path().join("metadata").join("binaries").join("pkg.rbi"),
            b"12345",
        )
        .unwrap();
        fs::write(tmp.path().join("metadata").join("repo-xyz.data"), b"123").unwrap();
        fs::create_dir(tmp.path().join("p3m")).unwrap();
        fs::write(tmp.path().join("p3m").join("p3m-status.json"), b"12").unwrap();
        fs::create_dir(tmp.path().join("git-mirrors")).unwrap();
        fs::create_dir(tmp.path().join("git-mirrors").join("abc123")).unwrap();
        fs::write(
            tmp.path().join("git-mirrors").join("abc123").join("HEAD"),
            b"ref: refs/heads/main\n",
        )
        .unwrap();
        fs::create_dir(tmp.path().join("url-pkgs")).unwrap();
        fs::write(
            tmp.path().join("url-pkgs").join("mypkg_1.0.0.tar.gz"),
            b"123456",
        )
        .unwrap();

        let totals = cache_breakdown(tmp.path());
        assert_eq!(totals[0].size, 0); // built
        assert_eq!(totals[1].size, 7); // packages
        assert_eq!(totals[2].size, 5 + 3); // metadata (binaries/ + repo-xyz.data)
        assert_eq!(totals[2].count, 2);
        assert_eq!(totals[3].size, 2); // p3m
        assert_eq!(totals[3].count, 1);
        assert_eq!(totals[4].size, 21); // git-mirrors
        assert_eq!(totals[4].count, 1);
        assert_eq!(totals[5].size, 6); // url-pkgs
        assert_eq!(totals[5].count, 1);
    }

    #[test]
    fn human_size_formats_units() {
        assert_eq!(human_size(0), "0 B");
        assert_eq!(human_size(512), "512 B");
        assert_eq!(human_size(1536), "1.5 KB");
        assert_eq!(human_size(5 * 1024 * 1024), "5.0 MB");
    }
}
