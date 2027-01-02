//! Where tools live, and the install receipts.
//!
//! An installed tool is a directory `<tool-dir>/<backend>/<name>/` with the
//! tool's files and a `rig-receipt.toml`, like the tool environments of
//! `uv tool`. Only one version of a tool is installed at a time. The other
//! versions stay in the cache, unpacked and ready to run, see
//! [`cache_entry_dir`].

use std::error::Error;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::spec::{tool_id, Backend};
use crate::utils::get_tool_dir;

/// The name of the receipt file in an installed tool's directory.
pub const RECEIPT_FILE: &str = "rig-receipt.toml";

/// The install receipt of a tool, the same as `uv-receipt.toml` for uv.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Receipt {
    pub tool: ReceiptTool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub struct ReceiptTool {
    pub name: String,
    pub backend: String,
    pub version: String,
    /// The version requirement as given, e.g. `~3.1`, or empty if there
    /// was none. `rig tool upgrade` stays within it.
    #[serde(default)]
    pub requirement: String,
    /// The platform of the files, e.g. `macos-aarch64`.
    pub platform: String,
    /// R package tools: the full version of the R they run with, e.g.
    /// `4.5.2`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub r_version: String,
    /// R package tools: the architecture of that R, e.g. `arm64`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub r_arch: String,
    /// R package tools: the `--with` packages, as given.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub with: Vec<String>,
    /// R package tools: `--exclude-newer`, as given.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub exclude_newer: String,
    /// R package tools: `--startup-files`, R reads its startup files as
    /// usual.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub startup_files: bool,
    pub source: ReceiptSource,
    #[serde(default)]
    pub entrypoints: Vec<Entrypoint>,
    /// Environment variables to set when running the tool.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<(String, String)>,
    #[serde(default)]
    pub installed_at: String,
    #[serde(default)]
    pub rig_version: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub struct ReceiptSource {
    /// External tools: the URL of the download.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sha256: Option<String>,
    /// R package tools: the `--from` reference, as given, empty for a
    /// package from a repository.
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
}

/// A command of a tool.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub struct Entrypoint {
    /// The command name, e.g. `pandoc`.
    pub name: String,
    /// `exe` for an executable file, `rscript` or `rapp` for the commands
    /// of R packages.
    pub kind: String,
    /// The executable, relative to the tool's directory, with `/`
    /// separators. For R package tools, the launcher.
    pub path: String,
    /// The link in the binary directory. Empty in the cache, where nothing
    /// is linked.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub install_path: String,
}

impl ReceiptTool {
    pub fn backend(&self) -> Option<Backend> {
        Backend::from_key(&self.backend)
    }

    /// `bin:pandoc`.
    pub fn id(&self) -> String {
        match self.backend() {
            Some(backend) => tool_id(backend, &self.name),
            None => format!("{}:{}", self.backend, self.name),
        }
    }

    /// The executable of the entry point `name`, under `root`.
    pub fn entrypoint_path(&self, root: &Path, name: &str) -> Option<PathBuf> {
        self.entrypoints
            .iter()
            .find(|e| e.name == name)
            .map(|e| root.join(&e.path))
    }
}

impl Receipt {
    pub fn read(path: &Path) -> Result<Receipt, Box<dyn Error>> {
        let text = std::fs::read_to_string(path)
            .map_err(|err| format!("Cannot read {}: {}", path.display(), err))?;
        let receipt: Receipt = toml::from_str(&text)
            .map_err(|err| format!("Invalid receipt {}: {}", path.display(), err))?;
        Ok(receipt)
    }

    pub fn write(&self, path: &Path) -> Result<(), Box<dyn Error>> {
        let text = toml::to_string_pretty(self)?;
        crate::utils::write_atomically(path, text.as_bytes())?;
        Ok(())
    }
}

/// The directory of an installed tool.
pub fn tool_install_dir(backend: Backend, name: &str) -> Result<PathBuf, Box<dyn Error>> {
    Ok(get_tool_dir()?.join(backend.key()).join(name))
}

/// The receipt of an installed tool, `None` if the tool is not installed.
/// R package names are matched without regard to case, so `rig tool
/// uninstall rapp` finds `Rapp`; the receipt has the real name.
pub fn read_installed(backend: Backend, name: &str) -> Result<Option<Receipt>, Box<dyn Error>> {
    read_installed_in(&get_tool_dir()?, backend, name)
}

pub fn read_installed_in(
    root: &Path,
    backend: Backend,
    name: &str,
) -> Result<Option<Receipt>, Box<dyn Error>> {
    let dir = root.join(backend.key());
    let path = dir.join(name).join(RECEIPT_FILE);
    if path.exists() {
        return Ok(Some(Receipt::read(&path)?));
    }
    if backend == Backend::R {
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let fname = entry.file_name().to_string_lossy().to_string();
                let path = entry.path().join(RECEIPT_FILE);
                if fname.eq_ignore_ascii_case(name) && path.exists() {
                    return Ok(Some(Receipt::read(&path)?));
                }
            }
        }
    }
    Ok(None)
}

/// All installed tools, sorted by backend and name. A directory with a bad
/// receipt is skipped, with a warning.
pub fn installed_tools() -> Result<Vec<(PathBuf, Receipt)>, Box<dyn Error>> {
    let root = get_tool_dir()?;
    installed_tools_in(&root)
}

pub fn installed_tools_in(root: &Path) -> Result<Vec<(PathBuf, Receipt)>, Box<dyn Error>> {
    let mut out = Vec::new();
    for backend in Backend::all() {
        let dir = root.join(backend.key());
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(_) => continue,
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let path = entry.path();
            let receipt_path = path.join(RECEIPT_FILE);
            if !receipt_path.exists() {
                continue;
            }
            match Receipt::read(&receipt_path) {
                Ok(receipt) => out.push((path, receipt)),
                Err(err) => crate::output::OUTPUT.warn(&err.to_string()),
            }
        }
    }
    out.sort_by(|a, b| {
        (&a.1.tool.backend, &a.1.tool.name).cmp(&(&b.1.tool.backend, &b.1.tool.name))
    });
    Ok(out)
}

/// The platform tools are installed for, e.g. `macos-aarch64`. Uses the
/// machine's architecture, not rig's, so an x86_64 rig running under
/// emulation still picks native tools.
pub fn current_platform() -> String {
    let os = if cfg!(target_os = "macos") {
        "macos"
    } else if cfg!(target_os = "windows") {
        "windows"
    } else {
        "linux"
    };
    let arch = match crate::dirs::native_arch().as_str() {
        "arm64" | "aarch64" => "aarch64".to_string(),
        other => other.to_string(),
    };
    format!("{}-{}", os, arch)
}

/// The cache directory of all versions of a tool.
pub fn cache_tool_dir(backend: Backend, name: &str) -> Result<PathBuf, Box<dyn Error>> {
    Ok(crate::cache::get_cache_dir()?
        .join("tools")
        .join(backend.key())
        .join(name))
}

/// The cache directory of one version of a tool, unpacked and ready to run.
/// Next to it is `<dir>.toml`, the cache entry's receipt, see
/// [`cache_receipt_path`].
pub fn cache_entry_dir(
    backend: Backend,
    name: &str,
    version: &str,
    platform: &str,
) -> Result<PathBuf, Box<dyn Error>> {
    Ok(cache_tool_dir(backend, name)?.join(format!("{}-{}", version, platform)))
}

pub fn cache_receipt_path(entry_dir: &Path) -> PathBuf {
    let mut name = entry_dir
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    name.push(".toml");
    entry_dir.with_file_name(name)
}

/// A version of a tool in the cache.
#[derive(Debug, Clone)]
pub struct CacheEntry {
    pub dir: PathBuf,
    pub receipt: Receipt,
}

/// The cached version `version` of a tool, if it is complete.
pub fn read_cache_entry(
    backend: Backend,
    name: &str,
    version: &str,
    platform: &str,
) -> Result<Option<CacheEntry>, Box<dyn Error>> {
    let dir = cache_entry_dir(backend, name, version, platform)?;
    let receipt_path = cache_receipt_path(&dir);
    if !dir.is_dir() || !receipt_path.exists() {
        return Ok(None);
    }
    match Receipt::read(&receipt_path) {
        Ok(receipt) => Ok(Some(CacheEntry { dir, receipt })),
        Err(err) => {
            log::debug!("Ignoring cache entry {}: {}", dir.display(), err);
            Ok(None)
        }
    }
}

/// All cached versions of a tool for `platform`.
pub fn cached_versions(
    backend: Backend,
    name: &str,
    platform: &str,
) -> Result<Vec<CacheEntry>, Box<dyn Error>> {
    let dir = cache_tool_dir(backend, name)?;
    let mut out = Vec::new();
    let entries = match std::fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(_) => return Ok(out),
    };
    let suffix = format!("-{}.toml", platform);
    for entry in entries.flatten() {
        let fname = entry.file_name().to_string_lossy().to_string();
        let Some(version) = fname.strip_suffix(&suffix) else {
            continue;
        };
        if let Some(e) = read_cache_entry(backend, name, version, platform)? {
            out.push(e);
        }
    }
    Ok(out)
}

/// The staging directory of the user's cache, where rig builds R package
/// tools for an admin-mode install, see `AdminPlan`.
fn staging_root() -> Result<PathBuf, Box<dyn Error>> {
    Ok(crate::cache::get_cache_dir()?.join("tools").join("staging"))
}

/// How long a staged tool may stay. The elevated rig removes it after
/// copying it, so only the ones of a failed or cancelled install are left.
const STAGING_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// A new, unique path in the staging directory, for building the tool
/// `name`. The directory itself is not created. Staged tools older than a
/// day are removed first.
pub fn staging_dir(backend: Backend, name: &str) -> Result<PathBuf, Box<dyn Error>> {
    let root = staging_root()?;
    remove_old_staged(&root, STAGING_MAX_AGE);
    std::fs::create_dir_all(&root)?;
    use rand::Rng;
    let suffix: u64 = rand::thread_rng().gen();
    Ok(root.join(format!("{}-{}-{:x}", backend.key(), name, suffix)))
}

/// Remove the directories in `root` that were last changed more than
/// `max_age` ago. Best effort.
fn remove_old_staged(root: &Path, max_age: std::time::Duration) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    let now = std::time::SystemTime::now();
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > max_age);
        if old {
            let path = entry.path();
            if let Err(err) = std::fs::remove_dir_all(&path) {
                log::debug!("Cannot remove {}: {}", path.display(), err);
            }
        }
    }
}

/// A unique sibling path of `path`, for a temporary directory that is later
/// renamed to `path`. On the same file system, so the rename is atomic.
pub fn temp_sibling(path: &Path, what: &str) -> PathBuf {
    use rand::Rng;
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let suffix: u64 = rand::thread_rng().gen();
    path.with_file_name(format!(".{}-{}-{:x}", name, what, suffix))
}

/// Replace the directory `dest` with the directory `new`. The old `dest`, if
/// any, is moved aside first and deleted after, so `dest` is never half
/// written.
pub fn replace_dir(new: &Path, dest: &Path) -> Result<(), Box<dyn Error>> {
    let old = if dest.exists() {
        let old = temp_sibling(dest, "old");
        std::fs::rename(dest, &old)
            .map_err(|err| format!("Cannot move {} aside: {}", dest.display(), err))?;
        Some(old)
    } else {
        None
    };
    if let Err(err) = std::fs::rename(new, dest) {
        // Put the old directory back, so the tool keeps working.
        if let Some(old) = &old {
            let _ = std::fs::rename(old, dest);
        }
        bail!(
            "Cannot move {} to {}: {}",
            new.display(),
            dest.display(),
            err
        );
    }
    if let Some(old) = old {
        if let Err(err) = std::fs::remove_dir_all(&old) {
            log::debug!("Cannot remove {}: {}", old.display(), err);
        }
    }
    Ok(())
}

/// Copy the directory `src` to `dst`, which must not exist, for an admin-mode
/// install. Unlike `link_package_tree()`, this never hard-links or clones a
/// file: the copies belong to the user running rig (root, in admin mode),
/// not to the owner of the cache, who could otherwise change a tool that
/// other users run. Symbolic links are copied as links. On Unix everyone can
/// read the files, and run the ones the owner can run.
pub fn copy_tree(src: &Path, dst: &Path) -> Result<(), Box<dyn Error>> {
    std::fs::create_dir_all(dst)?;
    set_mode(dst, true)?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            copy_tree(&from, &to)?;
        } else if file_type.is_symlink() {
            copy_symlink(&from, &to)?;
        } else {
            copy_file(&from, &to)?;
        }
    }
    Ok(())
}

/// Copy a regular file into a new file. Not `std::fs::copy()`: on macOS
/// that clones the file, and a clone made by root keeps the owner of the
/// original.
fn copy_file(from: &Path, to: &Path) -> Result<(), Box<dyn Error>> {
    let mut input = std::fs::File::open(from)?;
    let mut output = std::fs::File::create(to)?;
    std::io::copy(&mut input, &mut output)?;
    drop(output);
    set_mode(to, is_executable(&input.metadata()?))?;
    Ok(())
}

#[cfg(unix)]
fn is_executable(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o100 != 0
}

#[cfg(windows)]
fn is_executable(_meta: &std::fs::Metadata) -> bool {
    false
}

/// `0755` for a directory or an executable, `0644` otherwise.
#[cfg(unix)]
fn set_mode(path: &Path, executable: bool) -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt;
    let mode = if executable { 0o755 } else { 0o644 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

#[cfg(windows)]
fn set_mode(_path: &Path, _executable: bool) -> Result<(), Box<dyn Error>> {
    Ok(())
}

#[cfg(unix)]
fn copy_symlink(from: &Path, to: &Path) -> Result<(), Box<dyn Error>> {
    std::os::unix::fs::symlink(std::fs::read_link(from)?, to)?;
    Ok(())
}

#[cfg(windows)]
fn copy_symlink(from: &Path, to: &Path) -> Result<(), Box<dyn Error>> {
    let target = std::fs::read_link(from)?;
    if from.is_dir() {
        std::os::windows::fs::symlink_dir(target, to)?;
    } else {
        std::os::windows::fs::symlink_file(target, to)?;
    }
    Ok(())
}

/// The current time, for `installed-at`.
pub fn now() -> String {
    jiff::Timestamp::now().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn receipt() -> Receipt {
        Receipt {
            tool: ReceiptTool {
                name: "pandoc".to_string(),
                backend: "bin".to_string(),
                version: "3.14".to_string(),
                requirement: "~3.14".to_string(),
                platform: "macos-aarch64".to_string(),
                source: ReceiptSource {
                    url: Some("https://example.com/pandoc.zip".to_string()),
                    sha256: Some("abc".to_string()),
                    reference: None,
                },
                entrypoints: vec![Entrypoint {
                    name: "pandoc".to_string(),
                    kind: "exe".to_string(),
                    path: "bin/pandoc".to_string(),
                    install_path: "/home/u/.local/bin/pandoc".to_string(),
                }],
                env: vec![],
                installed_at: "2026-12-14T00:00:00Z".to_string(),
                rig_version: "0.12.0".to_string(),
                ..Default::default()
            },
        }
    }

    fn r_receipt() -> Receipt {
        Receipt {
            tool: ReceiptTool {
                name: "todo".to_string(),
                backend: "r".to_string(),
                version: "1.0.0".to_string(),
                requirement: ">=1.0".to_string(),
                platform: "macos-aarch64".to_string(),
                r_version: "4.5.2".to_string(),
                r_arch: "arm64".to_string(),
                with: vec!["cli".to_string()],
                exclude_newer: "2026-06-01".to_string(),
                startup_files: true,
                source: ReceiptSource {
                    reference: Some("r-lib/todo@v1.0.0".to_string()),
                    ..Default::default()
                },
                entrypoints: vec![Entrypoint {
                    name: "todo".to_string(),
                    kind: "rapp".to_string(),
                    path: "bin/todo".to_string(),
                    install_path: "/Users/me/.local/bin/todo".to_string(),
                }],
                env: vec![],
                installed_at: "2026-12-17T10:00:00Z".to_string(),
                rig_version: "0.13.0".to_string(),
            },
        }
    }

    #[test]
    fn receipt_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(RECEIPT_FILE);
        let r = receipt();
        r.write(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("[tool]"), "{}", text);
        assert!(text.contains("install-path"), "{}", text);
        assert_eq!(Receipt::read(&path).unwrap(), r);
        assert_eq!(r.tool.id(), "bin:pandoc");
        // The fields of R package tools are left out.
        for key in [
            "r-version",
            "r-arch",
            "with",
            "exclude-newer",
            "startup-files",
            "ref",
        ] {
            assert!(!text.contains(&format!("{} =", key)), "{}", text);
        }
    }

    #[test]
    fn r_receipt_round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(RECEIPT_FILE);
        let r = r_receipt();
        r.write(&path).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        for line in [
            "backend = \"r\"",
            "r-version = \"4.5.2\"",
            "r-arch = \"arm64\"",
            "exclude-newer = \"2026-06-01\"",
            "startup-files = true",
            "ref = \"r-lib/todo@v1.0.0\"",
            "kind = \"rapp\"",
        ] {
            assert!(text.contains(line), "{}", text);
        }
        assert!(!text.contains("url ="), "{}", text);
        assert_eq!(Receipt::read(&path).unwrap(), r);
        assert_eq!(r.tool.id(), "todo");
    }

    #[test]
    fn old_bin_receipts_still_read() {
        let text = r#"[tool]
name = "pandoc"
backend = "bin"
version = "3.8"
requirement = ""
platform = "macos-aarch64"
installed-at = "2026-12-14T00:00:00Z"
rig-version = "0.12.0"

[tool.source]
url = "https://example.com/pandoc.zip"
sha256 = "abc"

[[tool.entrypoints]]
name = "pandoc"
kind = "exe"
path = "bin/pandoc"
"#;
        let receipt: Receipt = toml::from_str(text).unwrap();
        assert_eq!(
            receipt.tool.source.url.as_deref(),
            Some("https://example.com/pandoc.zip")
        );
        assert!(receipt.tool.r_version.is_empty());
        assert!(receipt.tool.with.is_empty());
    }

    #[test]
    fn installed_r_tools_are_found_without_regard_to_case() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("r").join("todo");
        std::fs::create_dir_all(&dir).unwrap();
        r_receipt().write(&dir.join(RECEIPT_FILE)).unwrap();
        let bin = tmp.path().join("bin").join("pandoc");
        std::fs::create_dir_all(&bin).unwrap();
        receipt().write(&bin.join(RECEIPT_FILE)).unwrap();

        let found = read_installed_in(tmp.path(), Backend::R, "TODO").unwrap();
        assert_eq!(found.unwrap().tool.name, "todo");
        assert!(read_installed_in(tmp.path(), Backend::R, "pandoc")
            .unwrap()
            .is_none());

        let tools = installed_tools_in(tmp.path()).unwrap();
        let ids: Vec<String> = tools.iter().map(|(_, r)| r.tool.id()).collect();
        assert_eq!(ids, vec!["bin:pandoc", "todo"]);
    }

    #[test]
    fn installed_tools_skips_dirs_without_receipt() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("bin").join("pandoc");
        std::fs::create_dir_all(&dir).unwrap();
        receipt().write(&dir.join(RECEIPT_FILE)).unwrap();
        std::fs::create_dir_all(tmp.path().join("bin").join("leftover")).unwrap();
        std::fs::create_dir_all(tmp.path().join("bin").join(".pandoc-new-1")).unwrap();
        let tools = installed_tools_in(tmp.path()).unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].1.tool.name, "pandoc");
    }

    #[test]
    fn replace_dir_swaps() {
        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("tool");
        std::fs::create_dir_all(&dest).unwrap();
        std::fs::write(dest.join("old"), "old").unwrap();
        let new = temp_sibling(&dest, "new");
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(new.join("new"), "new").unwrap();
        replace_dir(&new, &dest).unwrap();
        assert!(dest.join("new").exists());
        assert!(!dest.join("old").exists());
        assert!(!new.exists());
        let left: Vec<_> = std::fs::read_dir(tmp.path()).unwrap().collect();
        assert_eq!(left.len(), 1);
    }

    #[test]
    fn old_staged_tools_are_removed() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(tmp.path().join("r-todo-1/bin")).unwrap();
        std::fs::write(tmp.path().join("r-todo-1/bin/todo"), "x").unwrap();
        remove_old_staged(tmp.path(), std::time::Duration::from_secs(3600));
        assert!(tmp.path().join("r-todo-1").exists());
        std::thread::sleep(std::time::Duration::from_millis(20));
        remove_old_staged(tmp.path(), std::time::Duration::ZERO);
        assert!(!tmp.path().join("r-todo-1").exists());
        // No directory, nothing to do.
        remove_old_staged(&tmp.path().join("nope"), std::time::Duration::ZERO);
    }

    #[test]
    fn cache_receipt_is_next_to_the_entry() {
        let p = cache_receipt_path(Path::new("/c/tools/bin/pandoc/3.14-macos-aarch64"));
        assert_eq!(p, Path::new("/c/tools/bin/pandoc/3.14-macos-aarch64.toml"));
    }

    #[test]
    fn copy_tree_copies_files_and_links() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        std::fs::create_dir_all(src.join("bin")).unwrap();
        std::fs::write(src.join("bin/tool"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(src.join("bin/tool"), std::fs::Permissions::from_mode(0o700))
                .unwrap();
            std::os::unix::fs::symlink("bin/tool", src.join("link")).unwrap();
        }
        let dst = tmp.path().join("dst");
        copy_tree(&src, &dst).unwrap();
        assert_eq!(
            std::fs::read_to_string(dst.join("bin/tool")).unwrap(),
            "#!/bin/sh\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            let meta = std::fs::metadata(dst.join("bin/tool")).unwrap();
            // everyone can read and run it
            assert_eq!(meta.permissions().mode() & 0o777, 0o755);
            // a new file, not a hard link to the cache
            let orig = std::fs::metadata(src.join("bin/tool")).unwrap();
            assert_ne!(meta.ino(), orig.ino());
            assert_eq!(
                std::fs::read_link(dst.join("link")).unwrap(),
                Path::new("bin/tool")
            );
        }
    }
}
