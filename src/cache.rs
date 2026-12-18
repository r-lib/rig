use std::error::Error;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

use directories::ProjectDirs;
use log::debug;

use crate::output::OUTPUT;

static NO_CACHE: OnceLock<bool> = OnceLock::new();
static CACHE_DIR: OnceLock<String> = OnceLock::new();

/// Record the directory named by the `--cache-dir` flag for this run.
pub fn set_cache_dir(value: &str) -> Result<(), Box<dyn Error>> {
    set_once(&CACHE_DIR, value)
}

fn set_once(cell: &OnceLock<String>, value: &str) -> Result<(), Box<dyn Error>> {
    let _ = cell.set(value.to_string());
    match cell.get().map(|v| v.as_str()) {
        Some(existing) if existing != value => bail!(
            "Cannot set cache-dir to '{}', already set to '{}'",
            value,
            existing
        ),
        _ => Ok(()),
    }
}

/// The directory given in the `--cache-dir` flag, if any.
pub fn cache_dir_flag() -> Option<&'static str> {
    CACHE_DIR.get().map(|v| v.as_str())
}

/// Record whether this run may use rig's cache, from the `--no-cache` flag.
pub fn set_no_cache(value: bool) -> Result<(), Box<dyn Error>> {
    match NO_CACHE.set(value) {
        Ok(()) => Ok(()),
        Err(existing) if existing == value => Ok(()),
        Err(existing) => bail!(
            "Cannot set no-cache to {}, already set to {}",
            value,
            existing
        ),
    }
}

/// Whether this run must neither read nor write rig's cache.
pub fn no_cache() -> bool {
    if let Some(cached) = NO_CACHE.get() {
        return *cached;
    }

    let value = if let Ok(val) = std::env::var("RIG_NO_CACHE") {
        match parse_bool(&val) {
            Some(val) => val,
            None => {
                OUTPUT.warn(&format!(
                    "Invalid RIG_NO_CACHE value: '{}', expected 'true' or 'false', ignoring it",
                    val
                ));
                false
            }
        }
    } else {
        match crate::config::get_global_config_bool("no-cache") {
            Ok(val) => val.unwrap_or(false),
            Err(err) => {
                OUTPUT.warn(&format!("{}, ignoring it", err));
                false
            }
        }
    };

    let _ = NO_CACHE.set(value);
    value
}

fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_lowercase().as_str() {
        "true" | "yes" | "on" | "1" => Some(true),
        "false" | "no" | "off" | "0" | "" => Some(false),
        _ => None,
    }
}

/// Get the project cache directory
///
/// Returns the cache directory for the rig application.
/// This is used for storing temporary data like downloaded packages.
pub fn get_cache_dir() -> Result<PathBuf, Box<dyn Error>> {
    if no_cache() {
        return ephemeral_cache_dir();
    }
    mark_new_cache_dir();
    real_cache_dir()
}

/// The persistent cache directory, whatever `--no-cache` says.
///
/// The `--cache-dir` flag takes precedence over `RIG_CACHE_DIR`, which takes
/// precedence over the `cache-dir` config entry, which takes precedence over
/// the platform's default cache location.
pub fn real_cache_dir() -> Result<PathBuf, Box<dyn Error>> {
    match cache_dir_override()? {
        Some(dir) => Ok(dir),
        None => default_cache_dir(),
    }
}

fn cache_dir_override() -> Result<Option<PathBuf>, Box<dyn Error>> {
    let flag = CACHE_DIR.get().map(|v| v.as_str());
    let env = std::env::var("RIG_CACHE_DIR").ok();
    let config = if [flag, env.as_deref()]
        .into_iter()
        .flatten()
        .all(|v| v.is_empty())
    {
        crate::config::get_global_config_value("cache-dir")?
    } else {
        None
    };
    match resolve_cache_dir_override(flag, env.as_deref(), config.as_deref()) {
        Some(dir) => Ok(Some(std::path::absolute(dir)?)),
        None => Ok(None),
    }
}

/// The directory of rig's lock files in the cache, see [`lock_file_path`].
pub const LOCKS_DIR: &str = "locks";

/// `<cache>/locks/<name>.lock`, the file that guards one cache entry against
/// concurrent updates by several rig processes that share the cache.
///
/// The lock files live together, apart from the data they guard, so that
/// `rig cache clean` can delete the data while leaving the locks alone: a
/// lock file that is deleted while a process holds it no longer excludes
/// anyone. Only `rig cache clean --category locks` deletes them, and only
/// those that no process holds, see [`lock_file_is_current`].
pub fn lock_file_path(name: &str) -> Result<PathBuf, Box<dyn Error>> {
    Ok(get_cache_dir()?
        .join(LOCKS_DIR)
        .join(format!("{}.lock", name)))
}

/// Open the lock file at `path` for locking, creating it if needed.
pub fn open_lock_file(path: &Path) -> Result<std::fs::File, Box<dyn Error>> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?)
}

/// Whether `file`, a lock file opened at `path`, is still the file at
/// `path`. It is not if `rig cache clean --category locks` deleted it while
/// it was not locked, e.g. between two tries to lock it: locking it then
/// excludes no one, and the caller must open `path` again.
pub fn lock_file_is_current(file: &std::fs::File, path: &Path) -> bool {
    let Ok(clone) = file.try_clone() else {
        return false;
    };
    match (
        same_file::Handle::from_file(clone),
        same_file::Handle::from_path(path),
    ) {
        (Ok(held), Ok(at_path)) => held == at_path,
        _ => false,
    }
}

/// A well-known file name that marks a directory as a cache. This is what uv
/// uses as well, but originates from <https://bford.info/cachedir/>.
pub const CACHE_DIR_TAG: &str = "CACHEDIR.TAG";

const CACHE_DIR_TAG_CONTENT: &str = "\
Signature: 8a477f597d28d172789f06886806bc55
# This file is a cache directory tag created by rig.
# For information about cache directory tags see https://bford.info/cachedir/
";

/// Tag missing or empty directory `dir` as a cache directory for use by rig.
///
/// The tag is created exclusively, so a file or symlink that is already there
/// is left alone, never followed or overwritten: rig may be running with
/// elevated privileges in a directory someone else can write to.
fn tag_new_cache_dir(dir: &Path) -> std::io::Result<()> {
    let is_new = match std::fs::read_dir(dir) {
        Ok(mut entries) => entries.next().is_none(),
        Err(err) => err.kind() == std::io::ErrorKind::NotFound,
    };
    if !is_new {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    write_cache_dir_tag(dir)
}

fn write_cache_dir_tag(dir: &Path) -> std::io::Result<()> {
    use std::io::Write;
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(CACHE_DIR_TAG))
    {
        Ok(mut file) => file.write_all(CACHE_DIR_TAG_CONTENT.as_bytes()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

fn mark_new_cache_dir() {
    static MARKED: OnceLock<()> = OnceLock::new();
    MARKED.get_or_init(|| match cache_dir_override() {
        Ok(Some(dir)) => {
            if let Err(err) = tag_new_cache_dir(&dir) {
                debug!("Cannot tag the cache directory {}: {}", dir.display(), err);
            }
        }
        // The default location is always owned by rig, we don't need to tag it.
        Ok(None) => {}
        Err(err) => debug!("Cannot tell if the cache directory is chosen: {}", err),
    });
}

/// Whether it is safe for rig to delete everything in the cache directory
/// `dir`: it is the default location, or tagged, or has nothing in it.
pub fn cache_dir_is_rigs(dir: &Path) -> Result<bool, Box<dyn Error>> {
    Ok(cache_dir_override()?.is_none() || is_tagged_or_empty(dir))
}

fn is_tagged_or_empty(dir: &Path) -> bool {
    // The tag has to be a regular file; a symlink might be misleading about
    // who owns the directory.
    let tagged = std::fs::symlink_metadata(dir.join(CACHE_DIR_TAG))
        .map(|meta| meta.is_file())
        .unwrap_or(false);
    tagged
        || match std::fs::read_dir(dir) {
            Ok(mut entries) => entries.next().is_none(),
            Err(_) => true,
        }
}

/// Create the log directory, tagging a new cache directory it is in as rig's
/// first.
pub fn create_logs_dir(logs_dir: &Path) -> std::io::Result<()> {
    #[cfg(not(target_os = "macos"))]
    mark_new_cache_dir();
    std::fs::create_dir_all(logs_dir)
}

/// The directory named by the `--cache-dir` flag, `RIG_CACHE_DIR` or the
/// `cache-dir` config entry, in that order. An empty value counts as unset.
fn resolve_cache_dir_override(
    flag: Option<&str>,
    env: Option<&str>,
    config: Option<&str>,
) -> Option<PathBuf> {
    [flag, env, config]
        .into_iter()
        .flatten()
        .find(|v| !v.is_empty())
        .map(PathBuf::from)
}

fn default_cache_dir() -> Result<PathBuf, Box<dyn Error>> {
    let cache_dir = ProjectDirs::from("com", "gaborcsardi", "rig")
        .ok_or("Cannot determine cache directory")?
        .cache_dir()
        .to_path_buf();
    Ok(cache_dir)
}

/// `<cache>/git-mirrors/<hash-of-url>`, the persistent bare mirror for one
/// git URL, or `None` when there's no usable cache.
///
/// Never an error: not caching a git fetch is a missed optimization, not a
/// failure, same philosophy as `BuiltCache::new` in `src/built.rs`. One
/// mirror serves every refspec/subdir ever requested for `url`, so the key
/// is the URL alone.
pub fn git_mirror_dir(url: &str) -> Option<PathBuf> {
    if no_cache() {
        return None;
    }
    let cache = get_cache_dir().ok()?;
    let hash = crate::utils::calculate_hash(url);
    Some(cache.join("git-mirrors").join(&hash[..16]))
}

/// `<cache>/url-pkgs/<hash-of-url>`, the persistent directory for one `url::`
/// package dependency's downloaded archive and its extracted tree, or `None`
/// when there's no usable cache. Same philosophy as [`git_mirror_dir`]: keyed
/// on the URL alone, since a `url` dependency names one exact resource.
pub fn url_pkg_dir(url: &str) -> Option<PathBuf> {
    if no_cache() {
        return None;
    }
    let cache = get_cache_dir().ok()?;
    let hash = crate::utils::calculate_hash(url);
    Some(cache.join("url-pkgs").join(&hash[..16]))
}

static EPHEMERAL_CACHE_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);
static EPHEMERAL_DOWNLOAD_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);

fn ephemeral_cache_dir() -> Result<PathBuf, Box<dyn Error>> {
    ephemeral_dir(&EPHEMERAL_CACHE_DIR, &std::env::temp_dir())
}

fn ephemeral_dir(slot: &Mutex<Option<PathBuf>>, parent: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let mut slot = slot.lock().unwrap_or_else(|err| err.into_inner());
    if let Some(dir) = slot.as_ref() {
        return Ok(dir.clone());
    }

    let mut builder = tempfile::Builder::new();
    builder.prefix("rig-nocache-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let dir = match builder.tempdir_in(parent) {
        Ok(dir) => dir.keep(),
        Err(err) => bail!(
            "Cannot create a temporary directory in {}: {}",
            parent.display(),
            err
        ),
    };
    debug!("Using the throwaway directory {}", dir.display());
    *slot = Some(dir.clone());
    Ok(dir)
}

/// Remove the throwaway directories of this run, see `--no-cache`.
pub fn cleanup_ephemeral_cache_dir() {
    for slot in [&EPHEMERAL_CACHE_DIR, &EPHEMERAL_DOWNLOAD_DIR] {
        let dir = match slot.lock().unwrap_or_else(|err| err.into_inner()).take() {
            Some(dir) => dir,
            None => continue,
        };
        match std::fs::remove_dir_all(&dir) {
            Ok(()) => debug!("Removed the throwaway directory {}", dir.display()),
            Err(err) => debug!(
                "Cannot remove the throwaway directory {}: {}",
                dir.display(),
                err
            ),
        }
    }
}

/// Delete a downloaded file (installer/tarball) after it has been used
/// successfully, but only when `--no-cache` was passed — normal runs keep
/// it in the persistent download dir for reuse. This frees the space before
/// rig exits. Best-effort, like `cleanup_ephemeral_cache_dir`.
pub fn remove_download_if_no_cache(path: &Path) {
    if !no_cache() {
        return;
    }
    match std::fs::remove_file(path) {
        Ok(()) => debug!("Removed downloaded file {}", path.display()),
        Err(err) => debug!("Cannot remove downloaded file {}: {}", path.display(), err),
    }
}

/// Get rig's application data directory
///
/// The platform's per-user application data directory for rig, e.g.
/// `~/.local/share/rig` on Linux and
/// `~/Library/Application Support/com.gaborcsardi.rig` on macOS. It holds
/// the configuration file and the install receipt. This is not the rig data
/// directory that holds the user-mode R installations, see
/// `crate::utils::get_rig_data_dir()`.
pub fn get_app_data_dir() -> Result<PathBuf, Box<dyn Error>> {
    let data_dir = ProjectDirs::from("com", "gaborcsardi", "rig")
        .ok_or("Cannot determine data directory")?
        .data_dir()
        .to_path_buf();
    Ok(data_dir)
}

/// Get the project logs directory
///
/// Returns the appropriate logs directory for each platform:
/// - macOS: ~/Library/Logs/com.gaborcsardi.rig/
/// - Linux: ~/.cache/rig/logs/
/// - Windows: %LOCALAPPDATA%\gaborcsardi\rig\cache\logs\
///
/// On Linux and Windows this is the `logs` directory inside the cache
/// directory, so it follows `RIG_CACHE_DIR` / `cache-dir`.
pub fn get_logs_dir() -> Result<PathBuf, Box<dyn Error>> {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var("HOME").map_err(|_| "Cannot determine home directory")?;
        Ok(PathBuf::from(home).join("Library/Logs/com.gaborcsardi.rig"))
    }

    #[cfg(not(target_os = "macos"))]
    {
        // The logs live in the cache directory on Linux and Windows.
        Ok(real_cache_dir()?.join("logs"))
    }
}

/// Get the directory rig downloads installers and other temporary files into
///
/// It is not mode-aware on purpose, in admin mode we are UID 0 anyway.
///
/// It is also not under `get_cache_dir()`: that follows `HOME`, and the sudo
/// configurations that preserve `HOME` would then have root write into the
/// user's own cache directory.
///
/// This function does not touch the file system, see `ensure_download_dir()`
/// for that.
pub fn get_download_dir() -> Result<PathBuf, Box<dyn Error>> {
    if let Ok(val) = std::env::var("RIG_DOWNLOAD_DIR") {
        return Ok(PathBuf::from(val));
    }

    if let Some(val) = crate::config::get_global_config_value("download-dir")? {
        return Ok(PathBuf::from(val));
    }

    Ok(default_download_dir())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn default_download_dir() -> PathBuf {
    let euid = nix::unistd::geteuid().as_raw();
    std::env::temp_dir().join(format!("rig-{}", euid))
}

#[cfg(target_os = "windows")]
fn default_download_dir() -> PathBuf {
    // `%TEMP%` is already per user on Windows, and elevating with gsudo keeps
    // the same user profile, so there is nothing to disambiguate here.
    std::env::temp_dir().join("rig")
}

/// Archive suffixes a repository serves packages as. Matched whole, because a
/// package version contains dots (`pak_0.9.5.tgz`), so neither the first nor
/// the last `.` of a file name marks where its extension starts.
const ARCHIVE_SUFFIXES: [&str; 4] = [".tar.gz", ".tgz", ".zip", ".tar.bz2"];

/// Short identity of one artifact, for the cache file name.
///
/// `sha256` is the upstream CRAN source hash, which is the same on *every*
/// build of a version, so it identifies a version rather than a build; what
/// tells two builds of one version apart is `linkingto`, the dependency
/// versions the binary was compiled against. Both together identify the
/// artifact, and neither the P3M snapshot date nor the repository URL is part
/// of it, so the same build served at several snapshot dates shares one cache
/// entry.
///
/// Pass `linkingto` for a *binary* only. A source artifact also has a
/// `LinkingTo` provenance, but it describes what the tarball will be compiled
/// against later, not what the file is, and keying on it would cache a
/// separate copy of one tarball per solve.
pub(crate) fn artifact_cache_key(sha256: Option<&str>, linkingto: Option<&str>) -> Option<String> {
    let sha256 = sha256?;
    let hash = crate::utils::calculate_hash(&format!("{}\n{}", sha256, linkingto.unwrap_or("")));
    Some(hash[..8].to_string())
}

/// `name` with `key` inserted before its archive suffix.
fn keyed_file_name(name: &str, key: &str) -> String {
    match ARCHIVE_SUFFIXES.iter().find(|s| name.ends_with(**s)) {
        Some(suffix) => format!("{}-{}{}", &name[..name.len() - suffix.len()], key, suffix),
        None => format!("{}-{}", name, key),
    }
}

/// Where a downloaded artifact is put, relative to the download directory.
///
/// P3M URLs carry the repository layout the file belongs to
/// (`.../bin/macosx/big-sur-arm64/contrib/4.5/pak_0.9.5.tgz`), and the path
/// from the `src/` or `bin/` component onwards is the basis for the cache path.
/// Anything we cannot read that way falls back to `fallback`, a bare file name.
///
/// Two adjustments to that path:
///
/// * The `contrib` components are CRAN repository boilerplate and carry no
///   information, as does the second `src` that a Linux binary URL has after
///   the R version, so everything after the leading `src`/`bin` that is one of
///   those is dropped. What is left is what actually distinguishes targets:
///   OS, arch, R version.
/// * `key` goes into the file name, because the repository path is *not* unique
///   on its own: several binary builds share one `(version, platform, arch,
///   r_version)` and therefore one URL path, differing only in the snapshot
///   date that this path drops. See [`artifact_cache_key`].
pub(crate) fn target_path(url: &str, fallback: &str, key: Option<&str>) -> String {
    let (path, query) = url.split_once('?').unwrap_or((url, ""));
    if let Some(linux) = linux_binary_dir(path, query) {
        let file = path.rsplit('/').next().unwrap_or(fallback);
        let file = match key {
            Some(key) => keyed_file_name(file, key),
            None => file.to_string(),
        };
        return format!("{}/{}", linux, file);
    }
    let mut pieces = path.split('/');
    let mut rest: Vec<&str> = vec![];
    for piece in pieces.by_ref() {
        if piece == "src" || piece == "bin" {
            rest.push(piece);
            break;
        }
    }
    if rest.is_empty() {
        return match key {
            Some(key) => keyed_file_name(fallback, key),
            None => fallback.to_string(),
        };
    }
    rest.extend(pieces.filter(|p| *p != "contrib" && *p != "src"));
    let keyed = match (key, rest.last()) {
        (Some(key), Some(file)) => Some(keyed_file_name(file, key)),
        _ => None,
    };
    if let Some(keyed) = &keyed {
        *rest.last_mut().unwrap() = keyed;
    }
    rest.join("/")
}

/// The cache directory of a Linux binary from a URL in the
/// `__linux__/<distro>/` layout, which P3M uses for Bioconductor binaries,
/// e.g.
/// `.../bioconductor/__linux__/jammy/2026-04-30/packages/3.23/bioc/src/contrib/X_1.0.tar.gz?r_version=4.6&arch=x86_64`.
/// Its path looks like a source package's, so the distro, arch and R
/// version are taken from the `__linux__` component and the query instead,
/// as `bin/linux/jammy-x86_64/4.6`, the directory of a CRAN binary of the
/// same target.
fn linux_binary_dir(path: &str, query: &str) -> Option<String> {
    let mut pieces = path.split('/');
    pieces.find(|p| *p == "__linux__")?;
    let distro = pieces.next().filter(|d| !d.is_empty())?;
    let param = |name: &str| {
        query
            .split('&')
            .find_map(|kv| kv.strip_prefix(name)?.strip_prefix('='))
            .filter(|v| !v.is_empty())
    };
    let arch = param("arch")?;
    let r_version = param("r_version")?;
    Some(format!("bin/linux/{}-{}/{}", distro, arch, r_version))
}

/// Whether `get_download_dir()` was overridden by the user
fn download_dir_is_overridden() -> Result<bool, Box<dyn Error>> {
    if std::env::var("RIG_DOWNLOAD_DIR").is_ok() {
        return Ok(true);
    }
    Ok(crate::config::get_global_config_value("download-dir")?.is_some())
}

/// Get the download directory, creating it if needed
pub fn ensure_download_dir() -> Result<PathBuf, Box<dyn Error>> {
    let dir = get_download_dir()?;

    if download_dir_is_overridden()? {
        create_dir(&dir)?;
    } else {
        create_download_dir_checked(&dir)?;
    }

    if no_cache() {
        return ephemeral_dir(&EPHEMERAL_DOWNLOAD_DIR, &dir);
    }
    Ok(dir)
}

fn create_dir(dir: &PathBuf) -> Result<(), Box<dyn Error>> {
    if let Err(err) = std::fs::create_dir_all(dir) {
        bail!(
            "Cannot create download directory {}: {}",
            dir.display(),
            err
        );
    }
    Ok(())
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn create_download_dir_checked(dir: &PathBuf) -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::DirBuilderExt;
    use std::os::unix::fs::MetadataExt;
    use std::os::unix::fs::PermissionsExt;

    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    if let Err(err) = builder.create(dir) {
        bail!(
            "Cannot create download directory {}: {}",
            dir.display(),
            err
        );
    }

    // symlink_metadata(), not metadata(), so that a symlink pointing at a
    // directory we do own is still rejected.
    let meta = std::fs::symlink_metadata(dir)?;
    let mode = meta.permissions().mode() & 0o777;
    let bad = if !meta.is_dir() {
        Some("it is not a directory".to_string())
    } else if meta.uid() != nix::unistd::geteuid().as_raw() {
        Some(format!("it is owned by uid {}, not by us", meta.uid()))
    } else if mode & 0o022 != 0 {
        Some(format!(
            "its permissions ({:o}) let other users write into it",
            mode
        ))
    } else {
        None
    };

    if let Some(why) = bad {
        let msg = format!(
            "Refusing to use the download directory {}: {}. \
             rig installs the files it downloads there, so this is not safe. \
             Remove it, or set the RIG_DOWNLOAD_DIR environment variable (or \
             the `download-dir` config entry) to a directory you trust.",
            dir.display(),
            why
        );
        bail!("{}", msg);
    }

    Ok(())
}

#[cfg(target_os = "windows")]
fn create_download_dir_checked(dir: &PathBuf) -> Result<(), Box<dyn Error>> {
    // `%TEMP%` is inside the user's profile and is not shared with other
    // users, so there is nothing extra to check here.
    create_dir(dir)
}

#[cfg(test)]
mod cache_dir_tag_tests {
    use super::*;

    #[test]
    fn a_missing_directory_is_created_and_tagged() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cache");
        tag_new_cache_dir(&dir).unwrap();
        assert!(dir.join(CACHE_DIR_TAG).is_file());
    }

    #[test]
    fn an_empty_directory_is_tagged() {
        let tmp = tempfile::tempdir().unwrap();
        tag_new_cache_dir(tmp.path()).unwrap();
        assert!(tmp.path().join(CACHE_DIR_TAG).is_file());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_tag_is_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cache");
        let target = tmp.path().join("victim");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(&target, "precious").unwrap();
        std::os::unix::fs::symlink(&target, dir.join(CACHE_DIR_TAG)).unwrap();
        write_cache_dir_tag(&dir).unwrap();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "precious");

        // Nor a dangling one.
        let dangling = tmp.path().join("dangling");
        std::fs::remove_file(dir.join(CACHE_DIR_TAG)).unwrap();
        std::os::unix::fs::symlink(&dangling, dir.join(CACHE_DIR_TAG)).unwrap();
        write_cache_dir_tag(&dir).unwrap();
        assert!(!dangling.exists());
    }

    #[test]
    fn only_a_tagged_or_empty_directory_is_rigs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cache");
        assert!(is_tagged_or_empty(&dir));
        std::fs::create_dir(&dir).unwrap();
        assert!(is_tagged_or_empty(&dir));
        std::fs::write(dir.join("mine.txt"), "x").unwrap();
        assert!(!is_tagged_or_empty(&dir));
        std::fs::write(dir.join(CACHE_DIR_TAG), "").unwrap();
        assert!(is_tagged_or_empty(&dir));
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_tag_does_not_make_a_directory_rigs() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("cache");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("mine.txt"), "x").unwrap();
        std::os::unix::fs::symlink(tmp.path(), dir.join(CACHE_DIR_TAG)).unwrap();
        assert!(!is_tagged_or_empty(&dir));
        // Dangling, too.
        std::fs::remove_file(dir.join(CACHE_DIR_TAG)).unwrap();
        std::os::unix::fs::symlink(tmp.path().join("nope"), dir.join(CACHE_DIR_TAG)).unwrap();
        assert!(!is_tagged_or_empty(&dir));
    }

    #[test]
    fn the_tag_has_the_signature_and_is_never_overwritten() {
        let tmp = tempfile::tempdir().unwrap();
        write_cache_dir_tag(tmp.path()).unwrap();
        let tag = std::fs::read_to_string(tmp.path().join(CACHE_DIR_TAG)).unwrap();
        assert!(tag.starts_with("Signature: 8a477f597d28d172789f06886806bc55\n"));

        std::fs::write(tmp.path().join(CACHE_DIR_TAG), "mine").unwrap();
        write_cache_dir_tag(tmp.path()).unwrap();
        let tag = std::fs::read_to_string(tmp.path().join(CACHE_DIR_TAG)).unwrap();
        assert_eq!(tag, "mine");
    }

    #[test]
    fn the_cache_dir_can_be_set_again_to_the_same_value_only() {
        let cell = OnceLock::new();
        set_once(&cell, "/a").unwrap();
        set_once(&cell, "/a").unwrap();
        let err = set_once(&cell, "/b").unwrap_err().to_string();
        assert!(err.contains("/a") && err.contains("/b"), "{}", err);
        assert_eq!(cell.get().map(|v| v.as_str()), Some("/a"));
    }

    #[test]
    fn a_directory_with_files_is_not_tagged() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("mine.txt"), "x").unwrap();
        tag_new_cache_dir(tmp.path()).unwrap();
        assert!(!tmp.path().join(CACHE_DIR_TAG).exists());
    }
}

#[cfg(test)]
mod cache_dir_override_tests {
    use super::*;

    #[test]
    fn no_override_by_default() {
        assert_eq!(resolve_cache_dir_override(None, None, None), None);
    }

    #[test]
    fn env_beats_config() {
        assert_eq!(
            resolve_cache_dir_override(None, Some("/from/env"), Some("/from/config")),
            Some(PathBuf::from("/from/env"))
        );
    }

    #[test]
    fn flag_beats_env_and_config() {
        assert_eq!(
            resolve_cache_dir_override(Some("/from/flag"), Some("/from/env"), Some("/from/config")),
            Some(PathBuf::from("/from/flag"))
        );
    }

    #[test]
    fn config_applies_without_env() {
        assert_eq!(
            resolve_cache_dir_override(None, None, Some("/from/config")),
            Some(PathBuf::from("/from/config"))
        );
    }

    #[test]
    fn empty_values_are_unset() {
        assert_eq!(resolve_cache_dir_override(None, Some(""), None), None);
        assert_eq!(
            resolve_cache_dir_override(None, Some(""), Some("/from/config")),
            Some(PathBuf::from("/from/config"))
        );
        assert_eq!(resolve_cache_dir_override(None, None, Some("")), None);
        assert_eq!(
            resolve_cache_dir_override(Some(""), Some("/from/env"), None),
            Some(PathBuf::from("/from/env"))
        );
    }
}

#[cfg(test)]
mod artifact_path_tests {
    use super::*;

    /// The `linkingto` of two real `dplyr 0.7.4` xenial rows, which differ in
    /// nothing else: same version, platform, arch, R version and `sha256`.
    const DPLYR_SHA: &str = "7b1fc90750fbb46483423da6721832c545d37b157f4f3355784a65e50fada8c2";
    const DPLYR_PLOGR_01: &str = "BH@1.66.0-1=17d9eb5512d74aa7dd02ec98953408422e728b01ce63493a6a473070b9596a92,Rcpp@0.12.16=d4e1636e53e2b656e173b49085b7abbb627981787cd63d63df325c713c83a8e6,bindrcpp@0.2=d0efa1313cb8148880f7902a4267de1dcedae916f28d9a0ef5911f44bf103450,plogr@0.1-1=22755c93c76c26252841f43195df31681ea865e91aa89726010bd1b9288ef48f";
    const DPLYR_PLOGR_02: &str = "BH@1.66.0-1=17d9eb5512d74aa7dd02ec98953408422e728b01ce63493a6a473070b9596a92,Rcpp@0.12.16=d4e1636e53e2b656e173b49085b7abbb627981787cd63d63df325c713c83a8e6,bindrcpp@0.2=d0efa1313cb8148880f7902a4267de1dcedae916f28d9a0ef5911f44bf103450,plogr@0.2.0=0e63ba2e1f624005fe25c67cdd403636a912e063d682eca07f2f1d65e9870d29";

    #[test]
    fn target_path_of_a_linux_binary_in_the_linux_layout() {
        let url = "https://p3m.dev/bioconductor/__linux__/jammy/2026-04-30/packages/3.23/\
                   bioc/src/contrib/AnnotationDbi_1.74.0.tar.gz?r_version=4.6&arch=x86_64";
        assert_eq!(
            target_path(url, "src/AnnotationDbi_1.74.0.tar.gz", None),
            "bin/linux/jammy-x86_64/4.6/AnnotationDbi_1.74.0.tar.gz"
        );
        // Not the source package's path.
        let src = "https://p3m.dev/bioconductor/2026-04-30/packages/3.23/bioc/src/contrib/\
                   AnnotationDbi_1.74.0.tar.gz";
        assert_eq!(
            target_path(src, "src/AnnotationDbi_1.74.0.tar.gz", None),
            "src/AnnotationDbi_1.74.0.tar.gz"
        );
        // Without the query, the usual rules apply.
        let bare = "https://p3m.dev/bioconductor/__linux__/jammy/latest/src/contrib/X_1.0.tar.gz";
        assert_eq!(
            target_path(bare, "src/X_1.0.tar.gz", None),
            "src/X_1.0.tar.gz"
        );
    }

    #[test]
    fn target_path_follows_the_repository_layout() {
        // `contrib` is dropped: it says nothing about which build this is.
        assert_eq!(
            target_path(
                "https://p3m.dev/cran/2026-04-27/bin/macosx/big-sur-arm64/contrib/4.5/pak_0.9.5.tgz",
                "fallback.tgz",
                None
            ),
            "bin/macosx/big-sur-arm64/4.5/pak_0.9.5.tgz"
        );
        assert_eq!(
            target_path(
                "https://p3m.dev/cran/2026-04-27/bin/windows/contrib/4.5/pak_0.9.5.zip",
                "fallback.zip",
                None
            ),
            "bin/windows/4.5/pak_0.9.5.zip"
        );
        assert_eq!(
            target_path(
                "https://p3m.dev/cran/2026-04-27/src/contrib/pak_0.9.5.tar.gz",
                "fallback.tar.gz",
                None
            ),
            "src/pak_0.9.5.tar.gz"
        );
        // Linux binaries live under a second `src/contrib`, and the first
        // component we recognise is the right one; the second one goes away
        // along with the `contrib`.
        assert_eq!(
            target_path(
                "https://p3m.dev/cran/2026-04-27/bin/linux/jammy-x86_64/4.5/src/contrib/pak_0.9.5.tar.gz",
                "fallback.tar.gz",
                None
            ),
            "bin/linux/jammy-x86_64/4.5/pak_0.9.5.tar.gz"
        );
        assert_eq!(
            target_path("https://example.com/pak.tgz", "fallback.tgz", None),
            "fallback.tgz"
        );
    }

    #[test]
    fn target_path_puts_the_key_in_the_file_name() {
        assert_eq!(
            target_path(
                "https://p3m.dev/cran/2026-04-27/bin/macosx/big-sur-arm64/contrib/4.5/pak_0.9.5.tgz",
                "fallback.tgz",
                Some("3f9a1c2e")
            ),
            "bin/macosx/big-sur-arm64/4.5/pak_0.9.5-3f9a1c2e.tgz"
        );
        // The fallback is a file name, so it is keyed too.
        assert_eq!(
            target_path(
                "https://example.com/pak.tgz",
                "pak_0.9.5.tar.gz",
                Some("3f9a1c2e")
            ),
            "pak_0.9.5-3f9a1c2e.tar.gz"
        );
    }

    #[test]
    fn builds_of_one_version_get_different_targets() {
        let url =
            "https://p3m.dev/cran/2018-03-15/bin/linux/xenial-x86_64/3.4/src/contrib/dplyr_0.7.4.tar.gz";
        let one = target_path(
            url,
            "fallback.tar.gz",
            artifact_cache_key(Some(DPLYR_SHA), Some(DPLYR_PLOGR_01)).as_deref(),
        );
        let two = target_path(
            url,
            "fallback.tar.gz",
            artifact_cache_key(Some(DPLYR_SHA), Some(DPLYR_PLOGR_02)).as_deref(),
        );
        assert_ne!(one, two);
    }

    #[test]
    fn one_build_at_two_snapshots_gets_one_target() {
        let key = artifact_cache_key(Some(DPLYR_SHA), Some(DPLYR_PLOGR_01));
        assert_eq!(
            target_path(
                "https://p3m.dev/cran/2018-03-15/bin/linux/xenial-x86_64/3.4/src/contrib/dplyr_0.7.4.tar.gz",
                "fallback.tar.gz",
                key.as_deref()
            ),
            target_path(
                "https://p3m.dev/cran/2018-03-27/bin/linux/xenial-x86_64/3.4/src/contrib/dplyr_0.7.4.tar.gz",
                "fallback.tar.gz",
                key.as_deref()
            )
        );
    }

    #[test]
    fn a_source_artifact_is_keyed_on_its_hash_alone() {
        // `from_solution` passes no `linkingto` for a source artifact, so every
        // solve of one version reuses the one cached tarball.
        assert_eq!(
            artifact_cache_key(Some(DPLYR_SHA), None),
            artifact_cache_key(Some(DPLYR_SHA), None)
        );
        assert_ne!(
            artifact_cache_key(Some(DPLYR_SHA), None),
            artifact_cache_key(Some(DPLYR_SHA), Some(DPLYR_PLOGR_01))
        );
    }

    #[test]
    fn without_a_hash_there_is_no_key() {
        assert_eq!(artifact_cache_key(None, Some(DPLYR_PLOGR_01)), None);
    }

    #[test]
    fn keyed_file_name_keeps_the_archive_suffix() {
        assert_eq!(
            keyed_file_name("pak_0.9.5.tar.gz", "3f9a1c2e"),
            "pak_0.9.5-3f9a1c2e.tar.gz"
        );
        assert_eq!(
            keyed_file_name("pak_0.9.5.tgz", "3f9a1c2e"),
            "pak_0.9.5-3f9a1c2e.tgz"
        );
        assert_eq!(
            keyed_file_name("pak_0.9.5.zip", "3f9a1c2e"),
            "pak_0.9.5-3f9a1c2e.zip"
        );
        // Nothing recognisable to cut before: the key is appended.
        assert_eq!(keyed_file_name("pak", "3f9a1c2e"), "pak-3f9a1c2e");
    }
}

// There are no tests for get_download_dir() here: it reads RIG_DOWNLOAD_DIR
// and the real config file of whoever runs the tests, and `cargo test` is a
// single multi-threaded process, so setting the environment would leak into
// the other tests. That part is covered by the BATS tests instead, which run a
// fresh rig process for every case. create_download_dir_checked() takes the
// directory as an argument, so it can be tested here.
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn ephemeral_dir_is_private_and_reused() {
        let tmp = tempfile::tempdir().unwrap();
        let slot = Mutex::new(None);
        let dir = ephemeral_dir(&slot, tmp.path()).unwrap();
        assert_eq!(dir.parent(), Some(tmp.path()));
        let name = dir.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("rig-nocache-"), "{}", name);
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        assert_eq!(ephemeral_dir(&slot, tmp.path()).unwrap(), dir);

        // A second run gets its own directory.
        let other = ephemeral_dir(&Mutex::new(None), tmp.path()).unwrap();
        assert_ne!(other, dir);
    }

    #[test]
    fn creates_a_private_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("rig-42");
        create_download_dir_checked(&dir).unwrap();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);

        // and it accepts the directory it just created
        create_download_dir_checked(&dir).unwrap();
    }

    #[test]
    fn rejects_a_world_writable_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("rig-42");
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        let err = create_download_dir_checked(&dir).unwrap_err().to_string();
        assert!(err.contains("let other users write into it"), "{}", err);
    }

    #[test]
    fn rejects_a_symlink() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        let dir = tmp.path().join("rig-42");
        std::os::unix::fs::symlink(&target, &dir).unwrap();
        let err = create_download_dir_checked(&dir).unwrap_err().to_string();
        assert!(err.contains("not a directory"), "{}", err);
    }
}
