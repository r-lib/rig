#[cfg(target_os = "linux")]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::fs::File;
use std::io::{prelude::*, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use regex::Regex;
use sha2::{Digest, Sha256};

use log::debug;
use std::error::Error;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::rversion::*;

/// Set the modification time of a file. (`std::fs::set_times()` would do
/// this without opening the file, but it needs Rust 1.99.)
pub fn set_file_mtime<P: AsRef<Path>>(path: P, time: std::time::SystemTime) -> std::io::Result<()> {
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .set_modified(time)
}

pub fn os(x: &str) -> OsString {
    let mut ostr = OsString::new();
    ostr.push(x);
    ostr
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn osjoin(x: Vec<OsString>, sep: &str) -> String {
    let mut buffer = String::new();

    for (i, item) in x.iter().enumerate() {
        if i > 0 {
            buffer.push_str(sep);
        }
        let sitem = item.to_owned().into_string().unwrap_or("???".to_string());
        buffer.push_str(&sitem);
    }

    buffer
}

pub fn basename(path: &str) -> Option<&str> {
    path.rsplit('/').next()
}

pub fn read_file_string(path: &Path) -> Result<String, Box<dyn Error>> {
    let data = std::fs::read_to_string(path)?;
    Ok(data)
}

pub fn read_lines(path: &Path) -> Result<Vec<String>, Box<dyn Error>> {
    let file = File::open(path)?;
    let mut result: Vec<String> = vec![];
    let lines = BufReader::new(file).lines();
    for line in lines {
        result.push(line?);
    }
    Ok(result)
}

pub fn grep_lines(re: &Regex, lines: &[String]) -> Vec<usize> {
    lines
        .iter()
        .enumerate()
        .filter_map(|record| {
            let (no, line) = record;
            if re.is_match(line) {
                Some(no)
            } else {
                None
            }
        })
        .collect()
}

pub fn bak_file(path: &Path) -> PathBuf {
    let mut path2 = path.to_owned();
    let ext = path.extension().unwrap_or_else(|| std::ffi::OsStr::new(""));
    let mut new_ext = OsString::new();
    new_ext.push(ext);
    new_ext.push(".bak");
    path2.set_extension(new_ext);
    path2
}

#[cfg(target_os = "macos")]
pub fn replace_in_file(path: &Path, re: &Regex, sub: &str) -> Result<(), Box<dyn Error>> {
    let mut lines = read_lines(path)?;
    let mch = grep_lines(re, &lines);
    if !mch.is_empty() {
        debug!("Updating {:?}", path);
        for m in mch {
            lines[m] = re.replace(&lines[m], sub).to_string();
        }
        let path2 = bak_file(path);
        let mut f = File::create(&path2)?;
        for line in &lines {
            writeln!(f, "{}", line)?;
        }

        let perms = std::fs::metadata(path)?.permissions();
        std::fs::set_permissions(&path2, perms)?;
        std::fs::rename(path2, path)?;
    }

    Ok(())
}

pub fn append_to_file(path: &Path, extra: Vec<String>) -> Result<(), Box<dyn Error>> {
    debug!("Updating {:?}", path);
    let lines = read_lines(path)?;
    let path2 = bak_file(path);
    let mut f = File::create(&path2)?;
    for line in &lines {
        writeln!(f, "{}", line)?;
    }
    for line in &extra {
        writeln!(f, "{}", line)?;
    }
    let perms = std::fs::metadata(path)?.permissions();
    std::fs::set_permissions(&path2, perms)?;
    std::fs::rename(path2, path)?;

    Ok(())
}

pub fn temp_file_beside(path: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    temp_file_with_prefix(path, ".rig-")
}

fn temp_file_with_prefix(path: &Path, prefix: &str) -> std::io::Result<tempfile::NamedTempFile> {
    let dir = match path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let mut builder = tempfile::Builder::new();
    builder
        .prefix(prefix)
        .rand_bytes(TEMP_DOWNLOAD_RAND_LEN)
        .suffix(".tmp");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    builder.tempfile_in(dir)
}

const TEMP_DOWNLOAD_PREFIX: &str = ".rig-download-";
const TEMP_DOWNLOAD_RAND_LEN: usize = 6;

/// Whether `name` is the name of a file of [`temp_download_beside`].
fn is_temp_download_name(name: &str) -> bool {
    name.strip_prefix(TEMP_DOWNLOAD_PREFIX)
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .is_some_and(|id| {
            id.len() == TEMP_DOWNLOAD_RAND_LEN && id.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

/// A temporary file to download `path` into. See
/// [`remove_stale_temp_downloads`].
pub fn temp_download_beside(path: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    temp_file_with_prefix(path, TEMP_DOWNLOAD_PREFIX)
}

/// Remove the files of [`temp_download_beside`] in `dir` that nobody has
/// written to for a day: they were left by a rig that was killed while
/// writing them, e.g. by CTRL+C. Not fatal: errors are only logged.
pub fn remove_stale_temp_downloads(dir: &Path) {
    const MAX_AGE: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        if !entry
            .file_name()
            .to_str()
            .is_some_and(is_temp_download_name)
        {
            continue;
        }
        // Does not follow symlinks.
        let stale = entry.metadata().is_ok_and(|meta| {
            meta.is_file()
                && meta
                    .modified()
                    .ok()
                    .and_then(|mtime| mtime.elapsed().ok())
                    .is_some_and(|age| age > MAX_AGE)
        });
        if !stale {
            continue;
        }
        let path = entry.path();
        match std::fs::remove_file(&path) {
            Ok(()) => debug!("Removed stale temporary file {}", path.display()),
            Err(err) => debug!("Cannot remove {}: {}", path.display(), err),
        }
    }
}

pub fn write_atomically(path: &Path, bytes: &[u8]) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut tmp = temp_file_beside(path)?;
    tmp.write_all(bytes)?;
    tmp.persist(path).map_err(|err| err.error)?;
    Ok(())
}

/// Write an executable file, e.g. one of the `.rvenv/bin` wrapper scripts.
///
/// Same as [`write_atomically`], plus the executable bit. Unix only: Windows
/// has no such bit, the extension decides there, and the `.rvenv` wrappers
/// are `.exe` shims on Windows anyway.
#[cfg(unix)]
pub fn write_executable(path: &Path, bytes: &[u8]) -> Result<(), Box<dyn Error>> {
    use nix::sys::stat::{umask, Mode};
    use std::os::unix::fs::PermissionsExt;

    write_atomically(path, bytes)?;

    // 0o777 masked by the umask, like a compiler writing an executable:
    // whether the group may write is the user's decision, not ours.
    // `umask()` has no read-only form, so read it by setting it and putting
    // it back.
    let current = umask(Mode::from_bits_truncate(0o022));
    umask(current);
    // `Mode::bits()` is `mode_t`, which is u16 on macOS and u32 on Linux, so
    // the conversion is a no-op on Linux.
    #[allow(clippy::useless_conversion)]
    let mode = u32::from(0o777 & !current.bits());
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// Give everything below `dir` the modes R gives an installed package:
/// directories are 0755, and files are readable by everyone and writable only
/// by the owner, keeping whichever execute bits they have. This ignores the
/// umask, and clears any setuid, setgid and sticky bits. Symbolic links are
/// left alone, and not followed. `dir` itself is not changed.
#[cfg(unix)]
pub fn normalize_modes(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        if file_type.is_symlink() {
            continue;
        }
        let path = entry.path();
        let mode = if file_type.is_dir() {
            0o755
        } else {
            (entry.metadata()?.permissions().mode() | 0o644) & 0o755
        };
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
        if file_type.is_dir() {
            normalize_modes(&path)?;
        }
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn normalize_modes(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// A path in a form that R accepts on the command line.
///
/// On Windows `canonicalize()` returns a verbatim `\\?\C:\...` path, which R
/// does not handle: `R CMD INSTALL` joins `/DESCRIPTION` onto a package
/// directory, and Windows does not normalize `/` in a verbatim path, so the
/// package looks invalid. Older R versions do not know about verbatim paths
/// at all. So drop the `\\?\` prefix and use `/` as the separator, which every
/// R version supports. Elsewhere the path is returned unchanged.
pub fn r_path(path: &Path) -> PathBuf {
    if cfg!(windows) {
        match path.to_str() {
            Some(s) => PathBuf::from(windows_r_path(s)),
            None => path.to_path_buf(),
        }
    } else {
        path.to_path_buf()
    }
}

/// The longest path, in UTF-16 units, that Windows accepts without long path
/// support. `MAX_PATH` is 260, including the terminating NUL.
const WINDOWS_MAX_PATH: usize = 259;

/// A hint for a failed `R CMD INSTALL`, if one of `paths` is too long for a
/// Windows without long path support. Since `r_path()` gives R a plain path,
/// such a path only works with R 4.3.0 or later, and only if long paths are
/// enabled in Windows. Never a hint on other systems.
pub fn long_path_hint(paths: &[&Path]) -> Option<String> {
    if !cfg!(windows) {
        return None;
    }
    let long: Vec<String> = paths
        .iter()
        .filter(|p| is_too_long_for_windows(p))
        .map(|p| p.display().to_string())
        .collect();
    if long.is_empty() {
        return None;
    }
    Some(format!(
        "\n  These paths are longer than {} characters: {}\n  \
         R needs long path support to use them: R 4.3.0 or later, and\n  \
         `LongPathsEnabled` set in the Windows registry. Or use a shorter path.",
        WINDOWS_MAX_PATH,
        long.join(", ")
    ))
}

fn is_too_long_for_windows(path: &Path) -> bool {
    path.to_string_lossy().encode_utf16().count() > WINDOWS_MAX_PATH
}

fn windows_r_path(path: &str) -> String {
    let plain = if let Some(rest) = path.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{}", rest)
    } else if let Some(rest) = path.strip_prefix(r"\\?\") {
        rest.to_string()
    } else {
        path.to_string()
    };
    plain.replace('\\', "/")
}

pub fn calculate_hash(s: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(s);
    let hash = hasher.finalize();
    let string = format!("{:x}", hash);
    string
}

/// sha256 of a file's contents, hex-encoded like [`calculate_hash`], read in
/// chunks so hashing a large tarball does not load it into memory whole.
pub fn calculate_file_hash(path: &Path) -> std::io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 65536];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// Whether `name` is a valid R package name: an ASCII letter, then ASCII
/// letters, digits and dots, at least two characters, and not ending in a dot.
/// This is the same pattern pkgdepends uses (`pkg_rx()$pkg_name`).
///
/// Package names end up in file system paths and URLs, so this is also what
/// stops names like `../evil` from escaping a directory.
pub fn is_r_package_name(name: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-zA-Z][a-zA-Z0-9.]*[a-zA-Z0-9]$").unwrap())
        .is_match(name)
}

pub fn unquote(s: &str) -> String {
    let l = s.len();
    if l <= 2 {
        return s.to_string();
    }
    let first = &s[0..1];
    let last = &s[l - 1..l];
    if first == last && (first == "'" || first == "\"") {
        s[1..l - 1].to_string()
    } else {
        s.to_string()
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn read_version_link(path: &str) -> Result<Option<String>, Box<dyn Error>> {
    let linkpath = Path::new(path);
    if !linkpath.exists() {
        return Ok(None);
    }

    let tgt = std::fs::read_link(path)?;

    // file_name() might be None if tgt ends with ".."
    let fname = match tgt.file_name() {
        None => {
            debug!("Symlink for default version is invalid: {}", path);
            bail!("Symlink for default version is invalid")
        }
        Some(f) => f,
    };

    let fname = match fname.to_os_string().into_string() {
        Ok(x) => x,
        Err(x) => {
            let fpath = Path::new(&x);
            bail!(
                "Default version is not a Unicode string: {}",
                fpath.display()
            );
        }
    };

    Ok(Some(fname))
}

/// Whether an already downloaded file is recent enough
pub fn not_too_old(path: &std::path::PathBuf) -> bool {
    if crate::cache::no_cache() {
        return false;
    }
    let meta = std::fs::metadata(path);
    match meta {
        Err(_) => false,
        Ok(meta) => {
            let mtime = match meta.modified() {
                Err(_) => return false,
                Ok(mtime) => mtime,
            };
            let now = std::time::SystemTime::now();
            let age = match now.duration_since(mtime) {
                Err(_) => return false,
                Ok(age) => age,
            };
            let day = std::time::Duration::from_secs(60 * 60 * 24);
            age < day
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[allow(deprecated)]
// home_dir is no longer deprecated, actually, its behaviour was
// fixed in Rust 1.85 and the deprecation will be removed in 1.87.
pub fn get_user() -> Result<User, Box<dyn Error>> {
    let uid: u32;
    let gid: u32;
    let user;
    let sudo;

    fn parse_uid(str: Option<std::ffi::OsString>) -> Option<u32> {
        str.and_then(|x| x.into_string().ok())
            .and_then(|x| x.parse::<u32>().ok())
    }

    let euid = nix::unistd::geteuid();
    let sudo_uid: Option<u32> = parse_uid(std::env::var_os("SUDO_UID"));
    let sudo_gid: Option<u32> = parse_uid(std::env::var_os("SUDO_GID"));
    let sudo_user = std::env::var_os("SUDO_USER").and_then(|x| x.into_string().ok());
    if euid.is_root() && sudo_uid.is_some() && sudo_gid.is_some() && sudo_user.is_some() {
        sudo = true;
        uid = sudo_uid.unwrap_or_else(|| unreachable!());
        gid = sudo_gid.unwrap_or_else(|| unreachable!());
        user = sudo_user.unwrap_or_else(|| unreachable!());
    } else {
        sudo = false;
        uid = nix::unistd::getuid().as_raw();
        gid = nix::unistd::getgid().as_raw();
        user = std::env::var_os("USER")
            .and_then(|x: OsString| x.into_string().ok())
            .unwrap_or_else(|| "Current user".to_string());
    }

    let ouid = nix::unistd::Uid::from_raw(uid);
    let user_record = nix::unistd::User::from_uid(ouid);
    let dir;
    if let Ok(Some(d)) = user_record {
        dir = d.dir.into_os_string();
    } else {
        // home_dir is no longer deprecated, actually, its behaviour was
        // fixed in Rust 1.85 and the deprecation will be removed in 1.87.
        dir = std::env::home_dir()
            .map(|x| x.into_os_string())
            .ok_or(simple_error::SimpleError::new("Failed to find user HOME"))?;
    }

    Ok(User {
        user,
        uid,
        gid,
        dir,
        sudo,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    User,
    Admin,
}

impl std::fmt::Display for Mode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The same spellings parse_mode() accepts, so the reported mode can be
        // fed back into RIG_MODE or the `mode` config key.
        match self {
            Mode::User => write!(f, "user"),
            Mode::Admin => write!(f, "admin"),
        }
    }
}

fn parse_mode(s: &str) -> Option<Mode> {
    match s {
        "user" => Some(Mode::User),
        "admin" => Some(Mode::Admin),
        _ => None,
    }
}

static MODE_CACHE: OnceLock<Mode> = OnceLock::new();

pub fn set_mode(mode: Mode) -> Result<(), Box<dyn Error>> {
    match MODE_CACHE.set(mode) {
        Ok(()) => Ok(()),
        Err(existing) if existing == mode => Ok(()),
        Err(existing) => bail!(
            "Cannot set mode to {:?}, already set to {:?}",
            mode,
            existing
        ),
    }
}

pub fn get_mode() -> Result<Mode, Box<dyn Error>> {
    if let Some(cached) = MODE_CACHE.get() {
        return Ok(*cached);
    }

    let mode = if let Ok(val) = std::env::var("RIG_MODE") {
        match parse_mode(&val) {
            Some(m) => m,
            None => bail!(
                "Invalid RIG_MODE value: '{}', expected 'user' or 'admin'",
                val
            ),
        }
    } else if let Some(val) = crate::config::get_global_config_value("mode")? {
        match parse_mode(&val) {
            Some(m) => m,
            None => bail!(
                "Invalid 'mode' in rig config: '{}', expected 'user' or 'admin'",
                val
            ),
        }
    } else {
        Mode::Admin
    };

    let _ = MODE_CACHE.set(mode);
    Ok(mode)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn get_binary_dir() -> Result<String, Box<dyn Error>> {
    if let Ok(val) = std::env::var("RIG_BINARY_DIR") {
        return Ok(val.trim_end_matches('/').to_string());
    }

    if let Some(val) = crate::config::get_global_config_value("binary-dir")? {
        return Ok(val.trim_end_matches('/').to_string());
    }

    if get_mode()? == Mode::User {
        let home = std::env::var("HOME")?;
        return Ok(format!("{}/.local/bin", home));
    }

    Ok("/usr/local/bin".to_string())
}

#[cfg(target_os = "windows")]
pub fn get_binary_dir() -> Result<String, Box<dyn Error>> {
    if let Ok(val) = std::env::var("RIG_BINARY_DIR") {
        return Ok(val.trim_end_matches('\\').to_string());
    }

    if let Some(val) = crate::config::get_global_config_value("binary-dir")? {
        return Ok(val.trim_end_matches('\\').to_string());
    }

    if get_mode()? == Mode::User {
        let userprofile = std::env::var("USERPROFILE")?;
        return Ok(format!("{}\\.local\\bin", userprofile));
    }

    Ok("C:\\Program Files\\R\\bin".to_string())
}

// The rig data directory: where rig keeps the R installations (`r`) and, on
// Linux, the files shared by them (`lib`, `etc`, `fontconfig`). Set with
// `RIG_DATA_DIR` or the `data-dir` config key, defaults to
// `~/.local/share/rig` in user mode. `None` in admin mode, unless set: then
// R goes to the platform's system-wide location and the shared files on
// Linux into `/opt/rig`.
//
// This is not the platform's application data directory, that holds the
// config file, see `crate::cache::get_app_data_dir()`.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn get_rig_data_dir() -> Result<Option<String>, Box<dyn Error>> {
    if let Ok(val) = std::env::var("RIG_DATA_DIR") {
        return Ok(Some(val.trim_end_matches('/').to_string()));
    }

    if let Some(val) = crate::config::get_global_config_value("data-dir")? {
        return Ok(Some(val.trim_end_matches('/').to_string()));
    }

    if get_mode()? == Mode::User {
        let home = std::env::var("HOME")?;
        return Ok(Some(format!("{}/.local/share/rig", home)));
    }

    Ok(None)
}

// The R installation root. `RIG_R_INSTALL_DIR` and the `r-install-dir`
// config key set it directly, otherwise it is `r` in the rig data directory.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn get_r_install_dir() -> Result<Option<String>, Box<dyn Error>> {
    if let Ok(val) = std::env::var("RIG_R_INSTALL_DIR") {
        return Ok(Some(val.trim_end_matches('/').to_string()));
    }

    if let Some(val) = crate::config::get_global_config_value("r-install-dir")? {
        return Ok(Some(val.trim_end_matches('/').to_string()));
    }

    Ok(get_rig_data_dir()?.map(|dir| format!("{}/r", dir)))
}

// rig builds R paths and link targets with backslashes, so a root given
// with forward slashes (`C:/R`) gets backslashes, and loses its trailing
// separator, to compare equal to the same root written as `C:\R`.
#[cfg(any(target_os = "windows", test))]
fn normalize_windows_r_install_dir(val: &str) -> String {
    val.replace('/', "\\").trim_end_matches('\\').to_string()
}

#[cfg(target_os = "windows")]
pub fn get_r_install_dir() -> Result<Option<String>, Box<dyn Error>> {
    if let Ok(val) = std::env::var("RIG_R_INSTALL_DIR") {
        return Ok(Some(normalize_windows_r_install_dir(&val)));
    }

    if let Some(val) = crate::config::get_global_config_value("r-install-dir")? {
        return Ok(Some(normalize_windows_r_install_dir(&val)));
    }

    Ok(get_rig_data_dir()?.map(|dir| format!("{}\\r", dir)))
}

// See the Unix version above. Defaults to `%APPDATA%\rig\data` in user mode,
// and holds the R (`r`) and Rtools (`rtools`) installations. Always `None`
// in admin mode, where both have fixed system-wide locations.
#[cfg(target_os = "windows")]
pub fn get_rig_data_dir() -> Result<Option<String>, Box<dyn Error>> {
    if get_mode()? != Mode::User {
        return Ok(None);
    }

    if let Ok(val) = std::env::var("RIG_DATA_DIR") {
        return Ok(Some(normalize_windows_r_install_dir(&val)));
    }

    if let Some(val) = crate::config::get_global_config_value("data-dir")? {
        return Ok(Some(normalize_windows_r_install_dir(&val)));
    }

    let appdata = std::env::var("APPDATA")?;
    Ok(Some(format!("{}\\rig\\data", appdata)))
}

/// The default directory of the tools in admin mode, next to the R
/// installations.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub const ADMIN_TOOL_DIR: &str = "/opt/rig/tools";
#[cfg(target_os = "windows")]
pub const ADMIN_TOOL_DIR: &str = "C:\\Program Files\\R\\rig-tools";

/// The directory of the tools that `rig tool install` installs, see
/// `src/tool/`. `RIG_TOOL_DIR` and the `tool-dir` config key set it
/// directly. Otherwise it is `tools` in the rig data directory in user mode,
/// and [`ADMIN_TOOL_DIR`] in admin mode.
pub fn get_tool_dir() -> Result<PathBuf, Box<dyn Error>> {
    if let Ok(val) = std::env::var("RIG_TOOL_DIR") {
        if !val.is_empty() {
            return Ok(PathBuf::from(val));
        }
    }

    if let Some(val) = crate::config::get_global_config_value("tool-dir")? {
        if !val.is_empty() {
            return Ok(PathBuf::from(val));
        }
    }

    if get_mode()? == Mode::Admin {
        return Ok(PathBuf::from(ADMIN_TOOL_DIR));
    }

    match get_rig_data_dir()? {
        Some(dir) => Ok(Path::new(&dir).join("tools")),
        None => bail!("Cannot find the rig data directory for the tools"),
    }
}

/// The root directory for centralized `rig proj` package libraries, if
/// configured. `None` means no override: each project's library stays at
/// its default, in-project location.
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn get_proj_library_root() -> Result<Option<String>, Box<dyn Error>> {
    if IGNORE_PROJ_LIBRARY_ROOT.load(Ordering::Relaxed) {
        return Ok(None);
    }
    if let Ok(val) = std::env::var("RIG_PROJ_LIBRARY_ROOT") {
        return Ok(Some(val.trim_end_matches('/').to_string()));
    }

    if let Some(val) = crate::config::get_global_config_value("proj-library-root")? {
        return Ok(Some(val.trim_end_matches('/').to_string()));
    }

    Ok(None)
}

/// The root directory for centralized `rig proj` package libraries, if
/// configured. `None` means no override: each project's library stays at
/// its default, in-project location.
#[cfg(target_os = "windows")]
pub fn get_proj_library_root() -> Result<Option<String>, Box<dyn Error>> {
    if IGNORE_PROJ_LIBRARY_ROOT.load(Ordering::Relaxed) {
        return Ok(None);
    }
    if let Ok(val) = std::env::var("RIG_PROJ_LIBRARY_ROOT") {
        return Ok(Some(val.trim_end_matches('\\').to_string()));
    }

    if let Some(val) = crate::config::get_global_config_value("proj-library-root")? {
        return Ok(Some(val.trim_end_matches('\\').to_string()));
    }

    Ok(None)
}

#[cfg(target_os = "windows")]
pub fn get_rtools_install_dir() -> Result<Option<String>, Box<dyn Error>> {
    if let Ok(val) = std::env::var("RIG_RTOOLS_INSTALL_DIR") {
        return Ok(Some(val.trim_end_matches('\\').to_string()));
    }

    if let Some(val) = crate::config::get_global_config_value("rtools-install-dir")? {
        return Ok(Some(val.trim_end_matches('\\').to_string()));
    }

    Ok(get_rig_data_dir()?.map(|dir| format!("{}\\rtools", dir)))
}

pub fn get_concurrent_downloads() -> Result<usize, Box<dyn Error>> {
    if let Ok(val) = std::env::var("RIG_CONCURRENT_DOWNLOADS") {
        return val.trim().parse::<usize>().map_err(|_| {
            format!(
                "Invalid RIG_CONCURRENT_DOWNLOADS value: '{}', expected a positive integer",
                val
            )
            .into()
        });
    }

    if let Some(val) = crate::config::get_global_config_value("concurrent-downloads")? {
        return val.trim().parse::<usize>().map_err(|_| {
            format!(
                "Invalid 'concurrent-downloads' in rig config: '{}', expected a positive integer",
                val
            )
            .into()
        });
    }

    Ok(50)
}

pub fn get_concurrent_installs() -> Result<usize, Box<dyn Error>> {
    if let Ok(val) = std::env::var("RIG_CONCURRENT_INSTALLS") {
        return val.trim().parse::<usize>().map_err(|_| {
            format!(
                "Invalid RIG_CONCURRENT_INSTALLS value: '{}', expected a positive integer",
                val
            )
            .into()
        });
    }

    if let Some(val) = crate::config::get_global_config_value("concurrent-installs")? {
        return val.trim().parse::<usize>().map_err(|_| {
            format!(
                "Invalid 'concurrent-installs' in rig config: '{}', expected a positive integer",
                val
            )
            .into()
        });
    }

    Ok(std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1))
}

/// How long to wait for another rig process to finish updating the metadata
/// of a repository, from `RIG_METADATA_LOCK_TIMEOUT` or the
/// `metadata-lock-timeout` config entry, in seconds. Defaults to 10 minutes.
pub fn get_metadata_lock_timeout() -> Result<std::time::Duration, Box<dyn Error>> {
    match crate::config::get_setting("RIG_METADATA_LOCK_TIMEOUT", "metadata-lock-timeout")? {
        None => Ok(std::time::Duration::from_secs(10 * 60)),
        Some(val) => val
            .parse::<u64>()
            .map(std::time::Duration::from_secs)
            .map_err(|_| {
                format!(
                    "Invalid metadata-lock-timeout (RIG_METADATA_LOCK_TIMEOUT) value: '{}', \
                     expected a number of seconds",
                    val
                )
                .into()
            }),
    }
}

pub fn unset_r_envvars() {
    let evs = vec![
        "R_ARCH",
        "R_BROWSER",
        "R_BZIPCMD",
        "R_COMPILED_BY",
        "R_DOC_DIR",
        "R_GZIPCMD",
        "R_HOME",
        "R_INCLUDE_DIR",
        "R_LIBS_SITE",
        "R_LIBS_USER",
        "R_PAPERSIZE",
        "R_PDFVIEWER",
        "R_PLATFORM",
        "R_PRINTCMD",
        "R_RD4PDF",
        "R_SESSION_TMPDIR",
        "R_SHARE_DIR",
        "R_STRIP_SHARED_LIB",
        "R_STRIP_STATIC_LIB",
        "R_SYSTEM_ABI",
        "R_TEXI2DVICMD",
        "R_UNZIPCMD",
        "R_USER",
        "R_ZIPCMD",
    ];
    for ev in evs {
        std::env::remove_var(ev);
    }
}

#[cfg(target_os = "linux")]
pub fn format_cmd_args(x: Vec<String>, val: &OsStr) -> Vec<OsString> {
    let x2 = x.iter().map(|e| format_cmd_arg(e, val)).collect();
    x2
}

#[cfg(target_os = "linux")]
fn format_cmd_arg(x: &str, val: &OsStr) -> OsString {
    let parts: Vec<_> = x.split("{}").collect();
    let mut ox = OsString::new();
    let n = parts.len();
    for (idx, part) in parts.iter().enumerate() {
        ox.push(part);
        if idx != n - 1 {
            ox.push(val);
        }
    }

    ox
}

pub fn create_parent_dir_if_needed(path: &Path) -> Result<(), Box<dyn Error>> {
    if let Some(parent) = path.parent() {
        if !parent.exists() {
            std::fs::create_dir_all(parent)?;
        }
    }
    Ok(())
}

// we use our own rigenv file instead of the standard env file from
// axodotdev/cargo-dist, to work around
// https://github.com/axodotdev/cargo-dist/issues/2390
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn add_local_bin_to_path() -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::PermissionsExt;

    let home = match std::env::var("HOME") {
        Ok(x) => x,
        Err(_) => bail!("HOME environment variable is not set"),
    };
    let home_path = Path::new(&home);

    let local_bin = home_path.join(".local/bin");
    debug!("Ensuring {} exists", local_bin.display());
    std::fs::create_dir_all(&local_bin)?;

    let env_file = local_bin.join("rigenv");
    debug!("Writing rigenv script to {}", env_file.display());
    let content = "\
#!/bin/sh
# Ensure $HOME/.local/bin is on PATH and ahead of /usr/local/bin so that
# rig-managed binaries take precedence over system binaries.
_rigenv_path=\":${PATH}:\"
_rigenv_local=\"$HOME/.local/bin\"
_rigenv_prefix=\"${_rigenv_path%%:/usr/local/bin:*}\"
case \"${_rigenv_prefix}:\" in
    *:\"$_rigenv_local\":*) ;;
    *) export PATH=\"$_rigenv_local:$PATH\" ;;
esac
unset _rigenv_path _rigenv_local _rigenv_prefix
";
    std::fs::write(&env_file, content)?;
    let mut perms = std::fs::metadata(&env_file)?.permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&env_file, perms)?;

    let source_line = ". \"$HOME/.local/bin/rigenv\"";

    let candidates = [
        home_path.join(".profile"),
        home_path.join(".bash_profile"),
        home_path.join(".bashrc"),
        home_path.join(".zprofile"),
        home_path.join(".zshrc"),
    ];

    let mut any_found = false;
    for profile in &candidates {
        if profile.exists() {
            any_found = true;
            let content = std::fs::read_to_string(profile)?;
            if !content.contains(source_line) {
                debug!("Appending source line to {}", profile.display());
                let mut file = std::fs::OpenOptions::new().append(true).open(profile)?;
                writeln!(file, "\n{}", source_line)?;
            } else {
                debug!("Source line already present in {}", profile.display());
            }
        }
    }

    if !any_found {
        let profile = home_path.join(".profile");
        debug!("No existing profile found; creating {}", profile.display());
        std::fs::write(&profile, format!("{}\n", source_line))?;
    }

    let fish_dir = home_path.join(".config/fish");
    if fish_dir.exists() {
        let fish_confd = fish_dir.join("conf.d");
        std::fs::create_dir_all(&fish_confd)?;
        let fish_file = fish_confd.join("rigenv.fish");
        debug!("Writing fish snippet to {}", fish_file.display());
        let fish_content = "\
# Ensure $HOME/.local/bin is on PATH ahead of /usr/local/bin so that
# rig-managed binaries take precedence over system binaries.
fish_add_path --prepend --move \"$HOME/.local/bin\"
";
        std::fs::write(&fish_file, fish_content)?;
    }

    Ok(())
}

// `rig add --without-path`: leave the user's PATH setup (shell startup files
// on macOS and Linux, the user PATH on Windows) alone. Set once from the
// parsed arguments; the PATH is edited from helpers that take no arguments.
static SKIP_PATH_SETUP: AtomicBool = AtomicBool::new(false);

/// Set by `rig tool`: the library of an R package tool is always inside the
/// tool's directory, so [`get_proj_library_root`] ignores
/// `RIG_PROJ_LIBRARY_ROOT` and the `proj-library-root` config key then.
static IGNORE_PROJ_LIBRARY_ROOT: AtomicBool = AtomicBool::new(false);

pub fn ignore_proj_library_root() {
    IGNORE_PROJ_LIBRARY_ROOT.store(true, Ordering::Relaxed);
}

pub fn set_skip_path_setup(skip: bool) {
    SKIP_PATH_SETUP.store(skip, Ordering::Relaxed);
}

pub fn skip_path_setup() -> bool {
    SKIP_PATH_SETUP.load(Ordering::Relaxed)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
pub fn check_local_bin_path() -> Result<(), Box<dyn Error>> {
    use crate::output::OUTPUT;

    static ADD_DONE: AtomicBool = AtomicBool::new(false);
    static WARN_DONE: AtomicBool = AtomicBool::new(false);

    if skip_path_setup() {
        debug!("--without-path, not touching shell startup files");
        return Ok(());
    }

    let binary_dir = get_binary_dir()?;

    let home = match std::env::var("HOME") {
        Ok(x) => x,
        Err(_) => bail!("HOME environment variable is not set"),
    };
    let local_bin = Path::new(&home).join(".local/bin");

    let path_var = std::env::var("PATH").unwrap_or_default();
    let paths: Vec<PathBuf> = std::env::split_paths(&path_var).collect();

    let local_bin_idx = paths.iter().position(|p| p == &local_bin);
    let usr_local_bin_idx = paths.iter().position(|p| p == Path::new("/usr/local/bin"));
    debug!(
        "PATH check: {} at {:?}, /usr/local/bin at {:?}",
        local_bin.display(),
        local_bin_idx,
        usr_local_bin_idx
    );

    // Only user mode puts rig's quick links into ~/.local/bin, so only user
    // mode has a reason to edit the user's shell startup files. In admin mode
    // we merely warn below if the binary directory is not on the PATH.
    let mode = get_mode()?;
    let needs_add = mode == Mode::User
        && match (local_bin_idx, usr_local_bin_idx) {
            (None, _) => true,
            (Some(l), Some(u)) if l > u => true,
            _ => false,
        };

    if needs_add && !ADD_DONE.swap(true, Ordering::Relaxed) {
        debug!(
            "Updating shell profiles to put {} on PATH",
            local_bin.display()
        );
        add_local_bin_to_path()?;
    } else if mode == Mode::Admin {
        debug!("Admin mode, not touching shell startup files");
    } else if !needs_add {
        debug!(
            "{} is already correctly placed on PATH",
            local_bin.display()
        );
    }

    let on_path = paths.iter().any(|p| p == Path::new(&binary_dir));

    if !on_path && !WARN_DONE.swap(true, Ordering::Relaxed) {
        let is_local_bin = Path::new(&binary_dir) == local_bin;
        if is_local_bin {
            let shell = std::env::var("SHELL").unwrap_or_default();
            let is_fish = shell.contains("fish");
            OUTPUT.warn(&format!("{} is not on the PATH.", binary_dir));
            eprintln!("  To add it to the current session, run:");
            if is_fish {
                eprintln!("    fish_add_path \"$HOME/.local/bin\"          # fish");
            } else {
                eprintln!("    . \"$HOME/.local/bin/rigenv\"                # bash/zsh/sh");
                eprintln!("    fish_add_path \"$HOME/.local/bin\"           # fish");
            }
            eprintln!("  New shell sessions will pick it up automatically.");
        } else {
            OUTPUT.warn(&format!("{} is not on the PATH.", binary_dir));
        }
    }

    Ok(())
}

/// `User-Agent` header sent with every HTTP request rig makes.
pub const USER_AGENT: &str = concat!(
    "rig/",
    env!("CARGO_PKG_VERSION"),
    " (+https://github.com/r-lib/rig)"
);

/// A `reqwest::ClientBuilder` that sets rig's `User-Agent` and, on Linux,
/// adds a compiled-in Mozilla root CA bundle as extra trust roots, so TLS
/// still works on Linux systems/containers that have no system CA store
/// (`rustls-platform-verifier` otherwise errors with "No CA certificates were
/// loaded from the system"). On macOS and Windows the platform's own
/// certificate store is always available, so no extra roots are added there.
pub fn http_client_builder() -> reqwest::ClientBuilder {
    let builder = reqwest::Client::builder().user_agent(USER_AGENT);
    #[cfg(target_os = "linux")]
    let builder = {
        let mut builder = builder;
        for cert in webpki_root_certs::TLS_SERVER_ROOT_CERTS {
            match reqwest::Certificate::from_der(cert.as_ref()) {
                Ok(cert) => builder = builder.add_root_certificate(cert),
                Err(err) => debug!("Skipping unparsable embedded root certificate: {}", err),
            }
        }
        builder
    };
    builder
}

/// Run a future to completion on rig's one process-wide tokio runtime.
///
/// Use this instead of `#[tokio::main]` or a fresh `Runtime` for any async
/// work. A connection in the pool of [`http_client`] belongs to the runtime
/// that opened it and dies when that runtime is dropped, but it stays in the
/// pool. With a runtime per call, the next call takes that dead connection
/// and fails with "error sending request" or "error decoding response body".
/// One runtime that lives as long as the process avoids this.
///
/// Like `Runtime::block_on`, this panics if called from async code.
pub fn block_on<F: std::future::Future>(future: F) -> F::Output {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("failed to start the tokio runtime")
        })
        .block_on(future)
}

/// A shared `reqwest::Client` built via [`http_client_builder`]. The root
/// store is only assembled once per process; clones of the returned `Client`
/// share the same connection pool and configuration. Only use it inside
/// [`block_on`], see there why.
pub fn http_client() -> reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            http_client_builder()
                .build()
                .expect("failed to build HTTP client")
        })
        .clone()
}

#[cfg(test)]
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Mutex;

    // Serialize tests that mutate env vars to avoid races.
    static ENV_MUTEX: Mutex<()> = Mutex::new(());

    /// Puts back the env vars `with_temp_home` tests change, even if the test
    /// panics. Other tests in the process run R scripts that need `PATH`.
    struct RestoreEnv(Vec<(&'static str, Option<std::ffi::OsString>)>);

    impl Drop for RestoreEnv {
        fn drop(&mut self) {
            for (name, value) in &self.0 {
                unsafe {
                    match value {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
    }

    fn with_temp_home<F: FnOnce(&Path)>(f: F) {
        let dir = tempfile::tempdir().unwrap();
        let _guard = ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _restore = RestoreEnv(
            ["HOME", "PATH", "RIG_BINARY_DIR", "RIG_MODE"]
                .into_iter()
                .map(|name| (name, std::env::var_os(name)))
                .collect(),
        );
        unsafe {
            std::env::set_var("HOME", dir.path());
            std::env::remove_var("RIG_BINARY_DIR");
            std::env::remove_var("RIG_MODE");
        }
        f(dir.path());
    }

    #[test]
    fn test_temp_file_beside_is_short_unique_and_cleaned_up() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x".repeat(250));
        let a = temp_file_beside(&path).unwrap();
        let b = temp_file_beside(&path).unwrap();
        assert_ne!(a.path(), b.path());
        assert_eq!(a.path().parent(), Some(dir.path()));
        assert!(a.path().file_name().unwrap().len() < 32);
        drop(a);
        drop(b);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn test_remove_stale_temp_downloads_keeps_recent_and_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 24 * 60 * 60);
        let make = |name: &str, mtime: Option<std::time::SystemTime>| {
            let path = dir.path().join(name);
            let file = std::fs::File::create(&path).unwrap();
            if let Some(mtime) = mtime {
                file.set_modified(mtime).unwrap();
            }
            path
        };
        let stale = make(".rig-download-abc123.tmp", Some(old));
        let recent = make(".rig-download-def456.tmp", None);
        let other = make("R-4.5.1.pkg", Some(old));
        // Not rig's, even if the names look alike.
        let not_a_download = make(".rig-abc123.tmp", Some(old));
        let other_shape = make(".rig-download-notes.txt.tmp", Some(old));
        let stale_dir = dir.path().join(".rig-download-ghi789.tmp");
        std::fs::create_dir(&stale_dir).unwrap();

        remove_stale_temp_downloads(dir.path());

        assert!(!stale.exists());
        assert!(recent.exists());
        assert!(other.exists());
        assert!(not_a_download.exists());
        assert!(other_shape.exists());
        assert!(stale_dir.exists());
    }

    #[test]
    fn test_temp_download_beside_matches_the_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let file = temp_download_beside(&dir.path().join("R.pkg")).unwrap();
        let name = file.path().file_name().unwrap().to_str().unwrap();
        assert!(is_temp_download_name(name), "{}", name);
    }

    #[cfg(unix)]
    #[test]
    fn test_write_atomically_uses_the_umask_mode() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("file");
        write_atomically(&path, b"hello").unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"hello");
        let reference = dir.path().join("reference");
        std::fs::write(&reference, b"").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), mode(&reference));
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("file")]);
    }

    #[test]
    fn test_add_local_bin_creates_directory() {
        with_temp_home(|home| {
            add_local_bin_to_path().unwrap();
            assert!(home.join(".local/bin").is_dir());
        });
    }

    #[test]
    fn test_add_local_bin_creates_env_script() {
        with_temp_home(|home| {
            add_local_bin_to_path().unwrap();
            let env_file = home.join(".local/bin/rigenv");
            assert!(env_file.exists());
            let content = fs::read_to_string(&env_file).unwrap();
            assert!(content.contains("$HOME/.local/bin"));
            assert!(content.contains("/usr/local/bin"));
        });
    }

    #[test]
    fn test_add_local_bin_env_script_is_executable() {
        with_temp_home(|home| {
            add_local_bin_to_path().unwrap();
            let env_file = home.join(".local/bin/rigenv");
            let perms = fs::metadata(&env_file).unwrap().permissions();
            assert!(perms.mode() & 0o111 != 0);
        });
    }

    #[test]
    fn test_add_local_bin_creates_profile_when_none_exist() {
        with_temp_home(|home| {
            add_local_bin_to_path().unwrap();
            let profile = home.join(".profile");
            assert!(profile.exists());
            let content = fs::read_to_string(&profile).unwrap();
            assert!(content.contains(". \"$HOME/.local/bin/rigenv\""));
        });
    }

    #[test]
    fn test_add_local_bin_appends_to_existing_bash_profile() {
        with_temp_home(|home| {
            let bash_profile = home.join(".bash_profile");
            fs::write(&bash_profile, "# existing\n").unwrap();
            add_local_bin_to_path().unwrap();
            let content = fs::read_to_string(&bash_profile).unwrap();
            assert!(content.contains("# existing"));
            assert!(content.contains(". \"$HOME/.local/bin/rigenv\""));
            // .profile should not be created since a profile was found
            assert!(!home.join(".profile").exists());
        });
    }

    #[test]
    fn test_add_local_bin_does_not_duplicate_source_line() {
        with_temp_home(|home| {
            let profile = home.join(".profile");
            fs::write(&profile, ". \"$HOME/.local/bin/rigenv\"\n").unwrap();
            add_local_bin_to_path().unwrap();
            let content = fs::read_to_string(&profile).unwrap();
            assert_eq!(content.matches(". \"$HOME/.local/bin/rigenv\"").count(), 1);
        });
    }

    #[test]
    fn test_add_local_bin_refreshes_stale_env_script() {
        with_temp_home(|home| {
            fs::create_dir_all(home.join(".local/bin")).unwrap();
            let env_file = home.join(".local/bin/rigenv");
            fs::write(&env_file, "stale content").unwrap();
            add_local_bin_to_path().unwrap();
            let content = fs::read_to_string(&env_file).unwrap();
            assert_ne!(content, "stale content");
            assert!(content.contains("$HOME/.local/bin"));
            assert!(content.contains("/usr/local/bin"));
        });
    }

    #[test]
    fn test_add_local_bin_appends_to_all_existing_profiles() {
        with_temp_home(|home| {
            let zprofile = home.join(".zprofile");
            let bash_profile = home.join(".bash_profile");
            fs::write(&zprofile, "# zsh\n").unwrap();
            fs::write(&bash_profile, "# bash\n").unwrap();
            add_local_bin_to_path().unwrap();
            for p in [&zprofile, &bash_profile] {
                let content = fs::read_to_string(p).unwrap();
                assert!(
                    content.contains(". \"$HOME/.local/bin/rigenv\""),
                    "{p:?} missing source line"
                );
            }
        });
    }

    #[test]
    fn test_add_local_bin_does_not_add_path_line_to_profile() {
        with_temp_home(|home| {
            add_local_bin_to_path().unwrap();
            let profile = home.join(".profile");
            let content = fs::read_to_string(&profile).unwrap();
            assert!(!content.contains("export PATH="));
            assert!(!content.contains("cargo-dist"));
        });
    }

    #[test]
    fn test_add_local_bin_skips_fish_when_not_configured() {
        with_temp_home(|home| {
            add_local_bin_to_path().unwrap();
            assert!(!home.join(".config/fish").exists());
        });
    }

    #[test]
    fn test_add_local_bin_writes_fish_snippet_when_fish_configured() {
        with_temp_home(|home| {
            fs::create_dir_all(home.join(".config/fish")).unwrap();
            add_local_bin_to_path().unwrap();
            let fish_file = home.join(".config/fish/conf.d/rigenv.fish");
            assert!(fish_file.exists());
            let content = fs::read_to_string(&fish_file).unwrap();
            assert!(content.contains("fish_add_path"));
            assert!(content.contains("$HOME/.local/bin"));
        });
    }

    #[test]
    fn test_add_local_bin_refreshes_stale_fish_snippet() {
        with_temp_home(|home| {
            let fish_confd = home.join(".config/fish/conf.d");
            fs::create_dir_all(&fish_confd).unwrap();
            let fish_file = fish_confd.join("rigenv.fish");
            fs::write(&fish_file, "stale fish content").unwrap();
            add_local_bin_to_path().unwrap();
            let content = fs::read_to_string(&fish_file).unwrap();
            assert_ne!(content, "stale fish content");
            assert!(content.contains("fish_add_path"));
        });
    }

    #[test]
    fn test_check_local_bin_path_ok_when_binary_dir_on_path() {
        with_temp_home(|home| {
            let bin_dir = home.join("mybin");
            fs::create_dir_all(&bin_dir).unwrap();
            let bin_str = bin_dir.to_str().unwrap().to_string();
            // Keep the system directories on `PATH`: tests running at the
            // same time still need `sh`, `mkdir`, etc.
            let path = format!("{}:/usr/local/bin:/usr/bin:/bin", bin_str);
            unsafe {
                std::env::set_var("RIG_BINARY_DIR", &bin_str);
                std::env::set_var("PATH", &path);
            }
            // Should succeed without error regardless of WARN_DONE state.
            check_local_bin_path().unwrap();
        });
    }

    #[test]
    fn test_check_local_bin_path_admin_mode_does_not_touch_dotfiles() {
        with_temp_home(|home| {
            let zshrc = home.join(".zshrc");
            fs::write(&zshrc, "# existing\n").unwrap();
            unsafe {
                std::env::set_var("PATH", "/usr/local/bin:/usr/bin:/bin");
            }
            set_mode(Mode::Admin).unwrap();

            check_local_bin_path().unwrap();

            // ~/.local/bin is not on the PATH here, but in admin mode rig has
            // no business editing the user's shell startup files.
            assert_eq!(fs::read_to_string(&zshrc).unwrap(), "# existing\n");
            assert!(!home.join(".local/bin/rigenv").exists());
            assert!(!home.join(".profile").exists());
        });
    }

    #[test]
    fn os_converts_to_osstring() {
        assert_eq!(os("hello"), OsString::from("hello"));
        assert_eq!(os(""), OsString::from(""));
    }

    #[test]
    fn basename_last_component() {
        assert_eq!(basename("/usr/local/bin/R"), Some("R"));
        assert_eq!(basename("R"), Some("R"));
    }

    #[test]
    fn basename_trailing_slash_returns_empty() {
        assert_eq!(basename("/usr/local/"), Some(""));
    }

    #[test]
    fn basename_empty_string() {
        assert_eq!(basename(""), Some(""));
    }

    #[test]
    fn unquote_single_quotes() {
        assert_eq!(unquote("'hello'"), "hello");
    }

    #[test]
    fn unquote_double_quotes() {
        assert_eq!(unquote("\"world\""), "world");
    }

    #[test]
    fn unquote_mismatched_quotes_unchanged() {
        assert_eq!(unquote("'hello\""), "'hello\"");
    }

    #[test]
    fn unquote_too_short_unchanged() {
        assert_eq!(unquote("'"), "'");
        assert_eq!(unquote(""), "");
        assert_eq!(unquote("ab"), "ab");
    }

    #[test]
    fn grep_lines_no_match() {
        let re = Regex::new("^xyz").unwrap();
        let lines = vec!["hello".to_string(), "world".to_string()];
        assert_eq!(grep_lines(&re, &lines), Vec::<usize>::new());
    }

    #[test]
    fn grep_lines_all_match() {
        let re = Regex::new(".*").unwrap();
        let lines = vec!["a".to_string(), "b".to_string()];
        assert_eq!(grep_lines(&re, &lines), vec![0, 1]);
    }

    #[test]
    fn grep_lines_partial_match() {
        let re = Regex::new("^Built:").unwrap();
        let lines = vec![
            "Package: stats".to_string(),
            "Built: R 4.4.0; x86_64-pc-linux-gnu".to_string(),
            "Version: 4.4.0".to_string(),
        ];
        assert_eq!(grep_lines(&re, &lines), vec![1]);
    }

    #[test]
    fn calculate_hash_known_value() {
        assert_eq!(
            calculate_hash("hello"),
            "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824"
        );
    }

    #[test]
    fn calculate_hash_empty_string() {
        assert_eq!(
            calculate_hash(""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
    }

    #[test]
    fn bak_file_preserves_extension() {
        let result = bak_file(Path::new("/etc/R/Renviron.site"));
        assert_eq!(result, PathBuf::from("/etc/R/Renviron.site.bak"));
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn osjoin_multiple() {
        let parts = vec![
            OsString::from("a"),
            OsString::from("b"),
            OsString::from("c"),
        ];
        assert_eq!(osjoin(parts, ","), "a,b,c");
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn osjoin_single() {
        assert_eq!(osjoin(vec![OsString::from("only")], ","), "only");
    }

    #[cfg(any(target_os = "macos", target_os = "windows"))]
    #[test]
    fn osjoin_empty() {
        assert_eq!(osjoin(vec![], ","), "");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn format_cmd_args_substitutes_placeholder() {
        use std::ffi::OsStr;
        let args = vec![
            "install-{}".to_string(),
            "--prefix={}".to_string(),
            "--verbose".to_string(),
        ];
        let result = format_cmd_args(args, OsStr::new("libcurl"));
        assert_eq!(result[0], OsString::from("install-libcurl"));
        assert_eq!(result[1], OsString::from("--prefix=libcurl"));
        assert_eq!(result[2], OsString::from("--verbose"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn format_cmd_args_no_placeholder_unchanged() {
        use std::ffi::OsStr;
        let result = format_cmd_args(vec!["--help".to_string()], OsStr::new("anything"));
        assert_eq!(result[0], OsString::from("--help"));
    }

    #[cfg(unix)]
    #[test]
    fn modes_are_normalized_without_following_links() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::write(&outside, "x").unwrap();
        for name in ["sub/plain", "sub/exec", "sub/private", "sub/setuid"] {
            std::fs::write(root.join(name), "x").unwrap();
        }
        std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
        let set = |p: &Path, mode| {
            std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap()
        };
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        set(&outside, 0o666);
        set(&root.join("sub/plain"), 0o664);
        set(&root.join("sub/exec"), 0o770);
        set(&root.join("sub/private"), 0o400);
        set(&root.join("sub/setuid"), 0o4777);
        set(&root.join("sub"), 0o700);
        set(&root, 0o700);

        normalize_modes(&root).unwrap();
        assert_eq!(mode(&root.join("sub/plain")), 0o644);
        assert_eq!(mode(&root.join("sub/exec")), 0o754);
        assert_eq!(mode(&root.join("sub/private")), 0o644);
        assert_eq!(mode(&root.join("sub/setuid")), 0o755);
        assert_eq!(mode(&root.join("sub")), 0o755);
        // Not the directory it was pointed at.
        assert_eq!(mode(&root), 0o700);
        // Not what a link points to.
        assert_eq!(mode(&outside), 0o666);
    }
}

#[cfg(test)]
mod r_path_tests {
    use super::*;

    #[test]
    fn test_windows_r_path() {
        assert_eq!(
            windows_r_path(r"\\?\C:\Users\me\AppData\Local\pkg"),
            "C:/Users/me/AppData/Local/pkg"
        );
        assert_eq!(
            windows_r_path(r"\\?\UNC\server\share\lib"),
            "//server/share/lib"
        );
        assert_eq!(windows_r_path(r"C:\Temp\lib"), "C:/Temp/lib");
        assert_eq!(windows_r_path("C:/Temp/lib"), "C:/Temp/lib");
    }

    #[test]
    fn test_is_too_long_for_windows() {
        let ok = format!("C:/{}", "a".repeat(WINDOWS_MAX_PATH - 3));
        assert!(!is_too_long_for_windows(Path::new(&ok)));
        let long = format!("{}a", ok);
        assert!(is_too_long_for_windows(Path::new(&long)));
    }

    #[test]
    fn test_normalize_windows_r_install_dir() {
        assert_eq!(normalize_windows_r_install_dir("C:\\R"), "C:\\R");
        assert_eq!(normalize_windows_r_install_dir("C:/R"), "C:\\R");
        assert_eq!(normalize_windows_r_install_dir("C:/R/"), "C:\\R");
        assert_eq!(normalize_windows_r_install_dir("C:\\R\\"), "C:\\R");
        assert_eq!(
            normalize_windows_r_install_dir("D:/tools\\rig/r"),
            "D:\\tools\\rig\\r"
        );
    }
}

#[cfg(test)]
mod package_name_tests {
    use super::*;

    #[test]
    fn r_package_names() {
        for good in ["dplyr", "R6", "data.table", "A3", "ab", "a.b", "x1.2"] {
            assert!(is_r_package_name(good), "rejected '{}'", good);
        }
        for bad in [
            "",
            "a",
            "1abc",
            ".hidden",
            "foo.",
            "a_b",
            "a-b",
            "a b",
            "../evil",
            "..\\evil",
            "a/b",
            "a\\b",
            "/abs",
            "C:\\abs",
            "C:abs",
            "dplyr\n",
            "pkg\u{e9}",
        ] {
            assert!(!is_r_package_name(bad), "accepted '{}'", bad.escape_debug());
        }
    }
}
