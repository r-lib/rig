//! The project virtual environment (`.rvenv`) layout.
//!
//! A rig project keeps its package library in `.rvenv/lib`, next to the
//! `rproj.toml` manifest and the `rproj.lock` lock file. `rig proj init`
//! creates the part of that layout which is committed to version control:
//!
//! ```text
//! project-root/
//!   rproj.toml              # tracked -- manifest
//!   .Renviron               # tracked -- in-session activation
//!   .gitignore              # tracked -- ignores /.rvenv/
//!   .rvenvlib/
//!     .gitignore            # tracked -- re-includes all of .rvenvlib
//!     rvenv/                # tracked -- the shim package
//! ```
//!
//! `rig proj sync` adds the machine-specific rest, none of which is
//! committed:
//!
//! ```text
//!   .rvenv/
//!     lib/...               # the real dependencies
//!     lib/.synced           # sync stamp, a copy of the lock file
//!     rvenv.cfg             # what this environment was built against
//!     onload.R              # rest of the shim package's `.onLoad()`
//!     etc/repositories      # what R_REPOSITORIES points at
//!     bin/R, bin/Rscript    # wrapper scripts (.exe shims + .shim configs
//!                           # on Windows)
//!     bin/activate*         # shell activation scripts
//! ```
//!
//! Two things here are less obvious than they look.
//!
//! `.rvenvlib` is rig's own half of the environment, kept out of `.rvenv`
//! entirely -- not just out of `.rvenv/lib` -- so that `.rvenv` holds nothing
//! but machine-specific output of `rig proj sync` and can be deleted and
//! rebuilt at any time without touching version control.
//!
//! The shim package in `.rvenvlib/rvenv` is committed, and written by
//! `rig proj init` rather than installed by `rig proj sync`, because its whole
//! job is to be there *before* the first sync: `.Renviron` names it in
//! `R_DEFAULT_PACKAGES`, so without it R prints its own unhelpful "package
//! 'rvenv' in options(\"defaultPackages\") was not found". That is also why
//! `.Renviron` points `R_LIBS_USER` at `.rvenvlib` rather than at the
//! project library: it is the one library R has to be able to load a package
//! from at startup. The shim then re-points `R_LIBS_USER` at the absolute
//! `.rvenv/lib` and makes that `.libPaths()[1]`. See `src/data/rvenv-pkg` for
//! the source, [`write_shim_package`] for what is written, and
//! `xtask/src/rvenv_shim.rs` for the two generated files it needs.
//!
//! Before the first `rig proj sync` there is no `.rvenv/lib` at all, and then
//! the shim does the opposite: it puts `R_LIBS_USER` and `.libPaths()` back to
//! what the session would have had outside the project, so that the user is
//! not left with rig's own directory as their library. `.Renviron` records the
//! original value in `RVENV_R_LIBS_USER` for it.
//!
//! Never write a file named `___default` into `.rvenv/lib`: that is the
//! sentinel of rig's own per-version library switching, in the same
//! `Rprofile.site` block.

use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};

use log::debug;

use crate::output::OUTPUT;

use crate::hardcoded::{
    HC_RVENV_PKG_CODE, HC_RVENV_PKG_DESCRIPTION, HC_RVENV_PKG_LICENSE, HC_RVENV_PKG_META,
    HC_RVENV_PKG_NAMESPACE,
};
use crate::platform::parse_platform_string;
use crate::repos::binaries::{ppm_url, PpmStatus, MANYLINUX};
use crate::repositories::{write_repositories_file, RepoFileEntry, RepositoriesContents};
use crate::rproj::{LockRepository, Rproj, Workspace, RPROJ_MANIFEST_FILE};
#[cfg(not(windows))]
use crate::utils::write_executable;
use crate::utils::{r_path, write_atomically};

pub const RVENV_DIR: &str = ".rvenv";
pub const RVENV_LIB_SUBDIR: &str = "lib";
pub const RVENV_BIN_SUBDIR: &str = "bin";
pub const RVENV_ETC_SUBDIR: &str = "etc";
pub const RVENV_SHIM_DIR: &str = ".rvenvlib";
pub const RVENV_SHIM_PKG: &str = "rvenv";
pub const RVENV_RENVIRON_FILE: &str = ".Renviron";
pub const RVENV_GITIGNORE_FILE: &str = ".gitignore";
pub const RVENV_CFG_FILE: &str = "rvenv.cfg";
pub const RVENV_ONLOAD_FILE: &str = "onload.R";
pub const RVENV_REPOS_FILE: &str = "repositories";
pub const RPROJ_LOCK_FILE: &str = "rproj.lock";

/// What `R_LIBS_SITE` is set to in an active environment.
///
/// Setting it empty does not reliably disable the site library on every R
/// version, so point it at a path that cannot exist instead.
pub const RVENV_NO_SITE: &str = "/nonexistent/rvenv-no-site";

/// The repository R uses when the project's manifest names none.
const RVENV_DEFAULT_REPO_URL: &str = "https://cloud.r-project.org";

/// The name the environment's main repository goes into the repositories
/// file under. R starts with an unresolved `CRAN = "@CRAN@"` entry in
/// `getOption("repos")`, and only a repository of that name replaces it.
const RVENV_CRAN_NAME: &str = "CRAN";

/// The menu name of the P3M entry in the repositories file.
const PPM_MENU_NAME: &str = "Posit Public Package Manager";

/// The menu name of the CRAN entry of a private Package Manager instance.
const INSTANCE_MENU_NAME: &str = "Posit Package Manager";

/// Where a lock file target's P3M binaries live: `Some(None)` for macOS and
/// Windows, which are served from the top-level repository, `Some(Some(name))`
/// for Linux, with P3M's name for the target, e.g. `jammy`, which goes into
/// the binary URL. `None` for a source-only lock file (`source`), which has
/// no P3M target.
///
/// The lock file's platform is a canonical platform string, e.g.
/// `x86_64-unknown-linux-gnu-ubuntu-22.04`, so a specific Linux distro is
/// looked up in P3M's status document. If that fails, the top-level
/// repository is used, which has source packages for Linux. A P3M target
/// name, e.g. `jammy-x86_64`, is used as is.
fn ppm_binary_path(platform: &str) -> Option<Option<String>> {
    if platform == "source" {
        return None;
    }
    let parsed = parse_platform_string(platform).ok()?;
    if !parsed.os.starts_with("linux") {
        return Some(None);
    }
    match (&parsed.distro, &parsed.version) {
        (None, _) => Some(Some(MANYLINUX.to_string())),
        (Some(name), None) => Some(Some(name.clone())),
        (Some(_), Some(_)) => Some(
            PpmStatus::load(None)
                .ok()
                .and_then(|status| status.ppm_target(&parsed))
                .map(|target| target.platform),
        ),
    }
}

/// The P3M repository a lock file target installs from, or `None` for a
/// source-only lock file, which has no P3M target, see [`ppm_binary_path`].
///
/// The URL is the `latest` snapshot rather than the dated snapshot the lock
/// file's package URLs point at: an `install.packages()` in the environment
/// is by definition installing something the lock file does not have, so it
/// should see current versions.
#[cfg(test)]
fn ppm_repo_url(platform: &str) -> Option<String> {
    ppm_snapshot_url(&format!("{}/cran", ppm_url()), platform, "latest")
}

/// [`ppm_repo_url`] for the Package Manager repository at `base`, e.g.
/// `https://p3m.dev/cran`, at `snapshot`.
fn ppm_snapshot_url(base: &str, platform: &str, snapshot: &str) -> Option<String> {
    match ppm_binary_path(platform)? {
        None => Some(format!("{}/{}", base, snapshot)),
        Some(linux) => Some(format!("{}/__linux__/{}/{}", base, linux, snapshot)),
    }
}

/// The snapshot of the built-in `cran` or `bioc` entry of a lock file in
/// the repositories file: [`lock_snapshot`] for a repository of a private
/// Package Manager, otherwise `latest`.
fn ppm_lock_snapshot(repo: &LockRepository) -> String {
    match instance_repo_url(repo) {
        Some(_) => lock_snapshot(repo),
        None => "latest".to_string(),
    }
}

/// The Package Manager repository of the built-in `cran` or `bioc` entry of
/// a lock file, without the snapshot, e.g. `https://p3m.dev/cran`. The
/// repository `default` of the configured Package Manager, unless the entry
/// has the URL of a repository of a private instance, see
/// [`crate::proj_repos::ProjRepos::with_instance`].
fn ppm_repo_base(repo: &LockRepository, default: &str) -> String {
    match instance_repo_url(repo) {
        Some(url) => strip_ppm_snapshot(url),
        None => format!("{}/{}", ppm_url(), default),
    }
}

/// The URL of a Package Manager repository without its snapshot (`latest`,
/// a transaction or a pinned snapshot) and its `__linux__/<distro>` part.
fn strip_ppm_snapshot(url: &str) -> String {
    let url = url.trim_end_matches('/');
    let url = match url.rsplit_once('/') {
        Some((rest, last)) if last == "latest" || crate::repos::detect::is_fixed_snapshot(last) => {
            rest
        }
        _ => url,
    };
    let mut segs: Vec<&str> = url.split('/').collect();
    if segs.len() >= 2 && segs[segs.len() - 2] == "__linux__" {
        segs.truncate(segs.len() - 2);
    }
    segs.join("/")
}

/// The snapshot of a Package Manager repository of a lock file in the
/// repositories file: the transaction of a curated repository, which the
/// lock file was solved at (see [`LockRepository::transaction`]), otherwise
/// `latest`.
fn lock_snapshot(repo: &LockRepository) -> String {
    if let Some(t) = repo.transaction {
        return t.to_string();
    }
    // A fixed snapshot in the URL itself, e.g. a pinned snapshot.
    let url = repo
        .url
        .as_deref()
        .unwrap_or_default()
        .trim_end_matches('/');
    match url.rsplit_once('/') {
        Some((_, last)) if crate::repos::detect::is_fixed_snapshot(last) => last.to_string(),
        _ => "latest".to_string(),
    }
}

/// The URL of the built-in `cran` or `bioc` entry of a lock file, if it is a
/// repository of a private Package Manager instance. Any other URL of these
/// entries is ignored, they are P3M.
fn instance_repo_url(repo: &LockRepository) -> Option<&str> {
    use crate::repos::detect::RepoType;
    let ppm = matches!(
        repo.repo_type,
        Some(
            RepoType::PpmCran
                | RepoType::PpmCranExtendedOffline
                | RepoType::PpmBioc
                | RepoType::PpmBiocExtendedOffline
                | RepoType::PpmCuratedCranExternal
                | RepoType::PpmCuratedBiocExternal
                | RepoType::PpmCuratedCranExtendedOffline
                | RepoType::PpmCuratedBiocExtendedOffline
                | RepoType::PpmMixedCranExternal
                | RepoType::PpmMixedCranExtendedOffline
                | RepoType::PpmOther
                | RepoType::PpmGit
                | RepoType::PpmLocal
        )
    );
    repo.url.as_deref().filter(|_| ppm)
}

/// The Bioconductor repositories of release `bioc_version` of the Package
/// Manager repository at `base`, see [`ppm_repo_base`], as `(name, URL)`,
/// under the names R and BiocManager use for them. Like [`ppm_repo_url`], the
/// `latest` snapshot, and on Linux the binary URL of the lock file's
/// platform.
fn bioc_repo_urls(
    platform: &str,
    base: &str,
    snapshot: &str,
    bioc_version: &str,
) -> Vec<(&'static str, String)> {
    let base = match ppm_binary_path(platform).flatten() {
        None => format!("{}/{}", base, snapshot),
        Some(linux) => format!("{}/__linux__/{}/{}", base, linux, snapshot),
    };
    bioc_mirror_urls(&base, bioc_version)
}

/// The Bioconductor repositories of release `bioc_version` under `base`,
/// e.g. a Bioconductor mirror, as `(name, URL)`, see [`bioc_repo_urls`].
fn bioc_mirror_urls(base: &str, bioc_version: &str) -> Vec<(&'static str, String)> {
    let base = base.trim_end_matches('/');
    [
        ("BioCsoft", "bioc"),
        ("BioCann", "data/annotation"),
        ("BioCexp", "data/experiment"),
        ("BioCworkflows", "workflows"),
        ("BioCbooks", "books"),
    ]
    .into_iter()
    .map(|(name, sub)| (name, format!("{}/packages/{}/{}", base, bioc_version, sub)))
    .collect()
}

/// The stamp file `rig proj sync` writes into the project library: a copy of
/// the lock file it installed from. The shim package compares it to
/// `rproj.lock` to decide whether to warn about an unsynced project. A copy
/// rather than a hash, so that both sides only need to read files: base R has
/// no sha256, and md5 would mean one more dependency on the rig side.
pub const RVENV_SYNC_STAMP: &str = ".synced";

/// Record that the project library now matches `lock_file`.
pub fn write_sync_stamp(lib: &Path, lock_file: &Path) -> Result<(), Box<dyn Error>> {
    let lock = fs::read(lock_file)?;
    write_atomically(&lib.join(RVENV_SYNC_STAMP), &lock)
}

/// The markers of the block rig manages in the project's `.gitignore` and
/// `.Renviron`. Both files use `#` for comments.
const BLOCK_START: &str = "# rig rvenv start";
const BLOCK_END: &str = "# rig rvenv end";

/// The first line of the project `.Renviron` older rig versions wrote, which
/// was all rig's, without block markers.
const LEGACY_RENVIRON_HEADER: &str = "# Managed by rig (rig proj init).";

// -------------------------------------------------------------- file bodies --

/// The block rig manages in the tracked project `.Renviron`.
///
/// This is the "in-session activation" leg: IDEs (RStudio, Positron, VS Code)
/// start R themselves, so there is no wrapper script and no `PATH` entry to
/// hook into. A project `.Rprofile` would be the obvious alternative, but it
/// *shadows* the user's `~/.Rprofile` entirely, which is renv's most
/// complained-about behavior. A project `.Renviron` shadows `~/.Renviron` the
/// same way, but the shim package restores it with `readRenviron()`.
///
/// The project `.Renviron` may have the user's own settings as well, so rig
/// only manages a marked block in it, see [`update_project_renviron`].
///
/// `R_DEFAULT_PACKAGES` *replaces* the default package list rather than
/// prepending to it, so the whole list has to be spelled out here; leaving
/// out e.g. `stats` would silently drop it from `search()`.
///
/// `RVENV_R_LIBS_USER` is quoted: R expands `${R_LIBS_USER}` first and then
/// removes backslashes outside of quotes, turning `D:\a\_temp\Library` into
/// the drive-relative `D:a_tempLibrary`. A value that ends with a backslash
/// still breaks, because that escapes the closing quote, but R does not set
/// such a value itself.
fn renviron_block() -> String {
    format!(
        "\
{}
# Managed by rig (rig proj init). rig rewrites the lines between the
# `rig rvenv` markers, put your own settings outside of them. Settings after
# this block that set R_LIBS_USER or R_DEFAULT_PACKAGES break the project
# setup.
#
# R_LIBS_USER names rig's own library, not the project library: it only has to
# get R far enough to load the `rvenv` package below. That package points
# R_LIBS_USER at the project library, as an absolute path, so that child R
# processes started from a subdirectory still see it. The path here is
# deliberately relative, because this file is committed to version control.
#
# RVENV_R_LIBS_USER keeps the R_LIBS_USER this R installation had set by the
# time this file is read, so that the `rvenv` package can put it back if the
# project has no library yet. It is still unexpanded at this point, e.g. `%U`;
# R expands the %-specs later, and so does the package. The value is quoted
# because R drops unquoted backslashes, which would break Windows paths.
#
# R_DEFAULT_PACKAGES replaces R's default package list rather than adding to
# it, so the whole list has to be spelled out.
#
# The two VSCODE_R_SESS_ variables turn off the session watcher of the VS Code
# R extension in its R profile, which runs before the project library is set
# up, so the watcher could not load its packages. `.rvenv/onload.R` puts them
# back from the RVENV_ copies, and starts the watcher.
#
# For child processes set R_DEFAULT_PACKAGES to the default, so .Renviron
# does not override it to load rvenv.
#
# This file is committed to version control, so do not put secrets in it.
# Put them in .Renviron.rig instead, which `rig proj init` adds to
# .gitignore, and R reads at startup in a synced project, after ~/.Renviron.
#
# Note that `R --vanilla` ignores this file entirely.
RVENV_R_LIBS_USER=\"${{R_LIBS_USER}}\"
R_LIBS_USER=\"${{RVENV_CHILD_R_LIBS_USER:-.rvenvlib}}\"
R_DEFAULT_PACKAGES=${{R_DEFAULT_PACKAGES:-rvenv,datasets,utils,grDevices,graphics,stats,methods}}
RVENV_VSCODE_R_SESS_STARTUP_FILE=\"${{VSCODE_R_SESS_STARTUP_FILE}}\"
VSCODE_R_SESS_STARTUP_FILE=\"${{RVENV_CHILD_VSCODE_R_SESS_STARTUP_FILE}}\"
RVENV_VSCODE_R_SESS_PKG_PATH=\"${{VSCODE_R_SESS_PKG_PATH}}\"
VSCODE_R_SESS_PKG_PATH=\"${{RVENV_CHILD_VSCODE_R_SESS_PKG_PATH}}\"
{}
",
        BLOCK_START, BLOCK_END
    )
}

/// The comment line in rig's `.gitignore` block that says that
/// `rproj.lock` is committed. Every block
/// has this line or [`GITIGNORE_LOCK_IGNORED`]. rig reads it back when
/// it rewrites the block, so the choice survives, see
/// [`update_root_gitignore`].
const GITIGNORE_LOCK_COMMITTED: &str = "# rig: commit rproj.lock: yes";

/// The comment line in rig's `.gitignore` block that says that
/// `rproj.lock` is ignored, as `rig proj import` sets it up for R packages. See [`GITIGNORE_LOCK_COMMITTED`].
const GITIGNORE_LOCK_IGNORED: &str = "# rig: commit rproj.lock: no (R package)";

/// The block rig manages in the project's root `.gitignore`. Everything in
/// `.rvenv` is machine-specific; the pre-built rvenv package a fresh clone
/// needs before the first `rig proj sync` lives in `.rvenvlib` instead, which
/// is tracked. `.rvenvlib` has its own `.gitignore`, see
/// [`shim_gitignore_body`].
///
/// `.Renviron.rig` is the project's untracked environment file, for secrets
/// and other per-machine settings, which `.rvenv/onload.R` reads at startup.
///
/// With `ignore_lock` the block also ignores `rproj.lock`, the default for
/// R packages. A package is checked against many versions of its
/// dependencies, so it should not commit a lock file. A fresh clone runs
/// `rig proj sync`, which locks first if there is no `rproj.lock`.
fn root_gitignore_block(ignore_lock: bool) -> String {
    let (mode, extra) = if ignore_lock {
        (
            GITIGNORE_LOCK_IGNORED,
            "\
# Not committed for this R package, run `rig proj sync` after cloning.
/rproj.lock
",
        )
    } else {
        (GITIGNORE_LOCK_COMMITTED, "")
    };
    format!(
        "\
{}
{}
# Everything in .rvenv is machine-specific output of `rig proj sync`; it can
# be deleted and rebuilt at any time.
/.rvenv/
# Project environment variables that must not be committed, e.g. secrets.
/.Renviron.rig
{}{}
",
        BLOCK_START, mode, extra, BLOCK_END
    )
}

/// The `.gitignore` in `.rvenvlib`. It un-ignores everything in there, so
/// that the user's own ignore rules cannot drop part of the shim package
/// from version control. R projects often ignore `*.rds`, which would leave
/// out `Meta/package.rds`, and then R cannot load the shim in a fresh clone.
/// A `.gitignore` in a subdirectory takes precedence over the ones above it
/// and over the global excludes file. It cannot help if `.rvenvlib` itself is
/// ignored, because then git never looks inside it.
fn shim_gitignore_body() -> &'static str {
    "\
# Managed by rig. Everything in .rvenvlib must be committed, so this
# overrides ignore rules from elsewhere, e.g. *.rds.
!*
"
}

// -------------------------------------------------------------------- paths --

/// `<root>/.rvenv`, the project environment.
pub fn project_venv(root: &Path) -> PathBuf {
    root.join(RVENV_DIR)
}

/// `<root>/.rvenv/lib`, the project package library's default, in-project
/// location. Also where a compatibility symlink is written when the library
/// is centralized, see [`project_library`].
pub fn project_library_in_tree(root: &Path) -> PathBuf {
    root.join(RVENV_DIR).join(RVENV_LIB_SUBDIR)
}

/// The project package library: `<root>/.rvenv/lib`, unless
/// `RIG_PROJ_LIBRARY_ROOT` (or the `proj-library-root` config key) names a
/// centralized root, in which case it is `<root of that>/<project subdir>`
/// instead. [`crate::proj::proj_sync`] leaves a compatibility symlink at
/// [`project_library_in_tree`] pointing here when centralized, mirroring
/// uv's `.venv` junction for its own `centralized-project-envs` feature.
pub fn project_library(root: &Path) -> Result<PathBuf, Box<dyn Error>> {
    match crate::utils::get_proj_library_root()? {
        Some(base) => Ok(PathBuf::from(base).join(project_library_subdir(root)?)),
        None => Ok(project_library_in_tree(root)),
    }
}

/// A stable, collision-resistant directory name for `root`'s library under a
/// centralized library root: the project directory's own name, plus a short
/// hash of its canonicalized absolute path, so that two different projects
/// that happen to share a basename do not collide.
///
/// Like renv's and uv's own project-hash caches, this is keyed on the
/// project's current location: moving or renaming the project directory
/// gets it a fresh, empty library on the next sync.
fn project_library_subdir(root: &Path) -> Result<String, Box<dyn Error>> {
    let canonical = root.canonicalize()?;
    let hash = &crate::utils::calculate_hash(&canonical.to_string_lossy())[..16];
    let name = canonical
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("project");
    Ok(format!("{}-{}", name, hash))
}

/// `<root>/.rvenvlib`, rig's own library inside the project.
///
/// It holds nothing but the shim package, and is the only committed part of
/// the environment. Keeping it out of `.rvenv` entirely means `.rvenv` holds
/// only machine-specific output, and [`project_library`] contains only the
/// project's own packages.
pub fn project_shim_library(root: &Path) -> PathBuf {
    root.join(RVENV_SHIM_DIR)
}

/// `<root>/.rvenvlib/rvenv`, the shim package.
///
/// Also the marker of an initialized project: `rig proj init` writes it, and
/// nothing else creates it.
pub fn project_shim_package(root: &Path) -> PathBuf {
    project_shim_library(root).join(RVENV_SHIM_PKG)
}

/// `<root>/.rvenvlib/.gitignore`, see [`shim_gitignore_body`].
pub fn project_shim_gitignore(root: &Path) -> PathBuf {
    project_shim_library(root).join(RVENV_GITIGNORE_FILE)
}

/// Leave a compatibility symlink at `link_path` (`.rvenv/lib`) pointing at
/// `target`, the real library, when it has been centralized elsewhere. Called
/// on every sync, so any stale entry is replaced first.
///
/// R itself never reads this path when the library is centralized -- the
/// shim package points `R_LIBS_USER` straight at `target` -- this exists
/// purely so that anything else that still expects a real `.rvenv/lib`
/// (manual inspection, other tools) keeps working, the same way uv's
/// `centralized-project-envs` feature leaves a `.venv` junction behind.
pub fn link_library_compat_symlink(link_path: &Path, target: &Path) -> Result<(), Box<dyn Error>> {
    if link_path.exists() || link_path.is_symlink() {
        #[cfg(unix)]
        {
            // Unix symlinks -- to a file or a directory -- are always
            // removed with `remove_file`; `remove_dir` on one fails with
            // `ENOTDIR`.
            if link_path.is_symlink() || link_path.is_file() {
                fs::remove_file(link_path)?;
            } else {
                fs::remove_dir_all(link_path)?;
            }
        }
        #[cfg(windows)]
        {
            // A Windows symlink to a directory has to go through
            // `remove_dir` -- `remove_file` on it fails with "Access is
            // denied" even though `is_symlink()` is true.
            if link_path.is_symlink() {
                if link_path.is_dir() {
                    fs::remove_dir(link_path)?;
                } else {
                    fs::remove_file(link_path)?;
                }
            } else if link_path.is_file() {
                fs::remove_file(link_path)?;
            } else {
                fs::remove_dir_all(link_path)?;
            }
        }
    }
    if let Some(parent) = link_path.parent() {
        fs::create_dir_all(parent)?;
    }

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link_path)?;
    }
    #[cfg(windows)]
    {
        // A directory symlink needs an elevated account or Developer Mode on
        // older Windows; when refused, warn and skip rather than fail the
        // sync -- the library is still fully usable at `target`, just not
        // discoverable at the old `.rvenv/lib` path.
        if let Err(err) = std::os::windows::fs::symlink_dir(target, link_path) {
            OUTPUT.warn(&format!(
                "Could not create a compatibility link at {}: {}. \
                 The library is still usable at {}.",
                link_path.display(),
                err,
                target.display()
            ));
        }
    }
    Ok(())
}

/// `<root>/.rvenv/bin`, the wrapper scripts and the activation scripts.
pub fn project_bin(root: &Path) -> PathBuf {
    root.join(RVENV_DIR).join(RVENV_BIN_SUBDIR)
}

/// `<root>/.rvenv/etc`, the environment's own R configuration files.
pub fn project_etc(root: &Path) -> PathBuf {
    root.join(RVENV_DIR).join(RVENV_ETC_SUBDIR)
}

/// `<root>/.rvenv/bin/R`, the wrapper that starts the environment's R.
///
/// This is what `rig run` executes instead of the default R: the wrapper
/// carries the environment of [`rvenv_env_vars`], which a plain R binary or a
/// symlink would not.
pub fn project_r_wrapper(root: &Path) -> PathBuf {
    project_bin(root).join(if cfg!(windows) { "R.exe" } else { "R" })
}

/// The real R binary an rvenv wrapper forwards to, and the environment
/// variables it sets. See [`rvenv_wrapper_target`].
pub type WrapperTarget = (PathBuf, Vec<(String, String)>);

/// What the `.rvenv/bin/R` or `.rvenv/bin/Rscript` wrapper at `wrapper` would
/// run: the real R binary it forwards to, and the environment variables it
/// sets (see [`rvenv_env_vars`]). `None` if `wrapper` is not such a wrapper,
/// or if its environment has no usable `rvenv.cfg`.
///
/// `rig run` uses this to start the real R directly, which saves a shell
/// start (Unix) or a shim start (Windows) on every run. The result is the
/// same as running the wrapper, both come from the same `rvenv.cfg`.
pub fn rvenv_wrapper_target(wrapper: &Path) -> Result<Option<WrapperTarget>, Box<dyn Error>> {
    let Some(bin) = wrapper.parent() else {
        return Ok(None);
    };
    let Some(venv) = bin.parent() else {
        return Ok(None);
    };
    if bin.file_name() != Some(RVENV_BIN_SUBDIR.as_ref())
        || venv.file_name() != Some(RVENV_DIR.as_ref())
    {
        return Ok(None);
    }
    let Some(root) = venv.parent() else {
        return Ok(None);
    };
    let Some(cfg) = read_rvenv_cfg(root)? else {
        return Ok(None);
    };
    let target = match wrapper.file_stem().and_then(|s| s.to_str()) {
        Some("R") => cfg.r_binary,
        Some("Rscript") => rscript_of(&cfg.r_binary),
        _ => return Ok(None),
    };
    if !target.exists() {
        return Ok(None);
    }
    Ok(Some((target, rvenv_env_vars(venv))))
}

/// Why the project environment in `root` is not usable as it is, or `None` if
/// it is up to date. Callers use this both to decide whether to run
/// `rig proj sync` and to tell the user why they are waiting for one.
pub fn rvenv_sync_needed(root: &Path) -> Result<Option<String>, Box<dyn Error>> {
    let cfg = match read_rvenv_cfg(root)? {
        None => return Ok(Some("the environment has not been created yet".to_string())),
        Some(cfg) => cfg,
    };

    if !cfg.r_binary.exists() {
        return Ok(Some(format!(
            "R {} is not installed at {} any more",
            cfg.r_version,
            cfg.r_binary.display()
        )));
    }

    let wrapper = project_r_wrapper(root);
    if !wrapper.exists() {
        return Ok(Some(format!("{} is missing", wrapper.display())));
    }

    let lock_path = root.join(RPROJ_LOCK_FILE);
    if !lock_path.exists() {
        return Ok(Some(format!("there is no {} yet", RPROJ_LOCK_FILE)));
    }

    let stamp_path = project_library(root)?.join(RVENV_SYNC_STAMP);
    if !stamp_path.exists() {
        return Ok(Some(
            "the project library has not been synced yet".to_string(),
        ));
    }

    // The stamp is a copy of the lock file `rig proj sync` installed from, so
    // comparing the bytes is the whole staleness check.
    if fs::read(&stamp_path)? != fs::read(&lock_path)? {
        return Ok(Some(format!(
            "{} has changed since the last sync",
            RPROJ_LOCK_FILE
        )));
    }

    Ok(None)
}

/// The project root at or above `start`: the nearest directory holding an
/// `rproj.toml`, an `rproj.lock`, an `.rvenv` directory or an `.rvenvlib`
/// directory.
pub fn find_project_root(start: &Path) -> Option<PathBuf> {
    let mut dir = start;
    loop {
        if dir.join(RPROJ_MANIFEST_FILE).exists()
            || dir.join(RPROJ_LOCK_FILE).exists()
            || dir.join(RVENV_DIR).is_dir()
            || dir.join(RVENV_SHIM_DIR).is_dir()
        {
            return Some(dir.to_path_buf());
        }
        dir = dir.parent()?;
    }
}

/// The workspace root at or above `start`, if `start` belongs to one.
///
/// Two ways to belong: the project at or above `start` declares
/// `[workspace]` itself, or one of its ancestors declares a `[workspace]`
/// whose `members` cover it. The nearest such ancestor wins, so a workspace
/// nested inside another workspace claims its own members.
///
/// A manifest that does not parse is not an error here: this runs before the
/// command has decided which manifest it cares about, and an ancestor
/// directory that happens to hold a broken `rproj.toml` should not stop a
/// perfectly good project below it from being used. The manifest of the root
/// that is actually picked is read again, and reported, by the caller.
pub fn find_workspace_root(start: &Path) -> Result<Option<PathBuf>, Box<dyn Error>> {
    let Some(project) = find_project_root(start) else {
        return Ok(None);
    };

    if let Some(ws) = read_workspace(&project) {
        if !ws.members.is_empty() {
            return Ok(Some(project));
        }
    }

    let mut dir = project.parent();
    while let Some(candidate) = dir {
        if let Some(ws) = read_workspace(candidate) {
            if expand_workspace_members(candidate, &ws)?.contains(&project) {
                return Ok(Some(candidate.to_path_buf()));
            }
        }
        dir = candidate.parent();
    }

    Ok(None)
}

/// The `[workspace]` table of the manifest in `dir`, if there is a manifest
/// with one and it parses. See [`find_workspace_root`] on why an unparsable
/// manifest is `None` rather than an error.
fn read_workspace(dir: &Path) -> Option<Workspace> {
    let text = fs::read_to_string(dir.join(RPROJ_MANIFEST_FILE)).ok()?;
    toml::from_str::<Rproj>(&text).ok()?.workspace
}

/// The directories of a workspace's members: the `members` patterns expanded,
/// minus the `exclude` ones, plus `root` itself, which is always a member of
/// its own workspace.
///
/// Only path work, no manifest reading, so that [`find_workspace_root`] can
/// use it to probe an ancestor without failing on a member that is missing a
/// manifest. Use [`workspace_members`] to get members that are usable.
pub fn expand_workspace_members(
    root: &Path,
    ws: &Workspace,
) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let mut members: Vec<PathBuf> = vec![root.to_path_buf()];
    for pattern in &ws.members {
        members.extend(expand_member_pattern(root, pattern)?);
    }

    let exclude = pattern_matcher(&ws.exclude)?;
    let mut kept: Vec<PathBuf> = vec![];
    for member in members {
        // A pattern is written relative to the root, so that is what it is
        // matched against. The root itself is "", which no pattern matches,
        // so `exclude` cannot remove it -- and should not: the root manifest
        // is the one that declares the workspace.
        let relative = member
            .strip_prefix(root)
            .map(slash_path)
            .unwrap_or_default();
        if !relative.is_empty() && exclude.is_match(&relative) {
            continue;
        }
        if !kept.contains(&member) {
            kept.push(member);
        }
    }

    // Deterministic order regardless of readdir order, with the root first:
    // this is the order members are solved and reported in.
    kept[1..].sort();
    Ok(kept)
}

/// The directories of a workspace's members, each verified to hold a
/// manifest. `root` is the workspace root, `ws` its `[workspace]` table.
pub fn workspace_members(root: &Path, ws: &Workspace) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let members = expand_workspace_members(root, ws)?;
    for member in &members {
        if !member.join(RPROJ_MANIFEST_FILE).exists() {
            bail!(
                "Workspace member {} has no {}",
                member.display(),
                RPROJ_MANIFEST_FILE
            );
        }
    }
    Ok(members)
}

/// One `members` pattern expanded to the directories it matches.
///
/// The pattern is matched one path component at a time, so a `*` never
/// reaches across a directory separator, and only the directories a pattern
/// can actually match are read -- as opposed to walking the whole tree and
/// matching paths against it, which in a monorepo means walking every
/// member's `.rvenv` too.
///
/// A pattern with no wildcards names one directory and has to match it: a
/// misspelled member is a mistake worth reporting. A wildcard pattern that
/// matches nothing is not an error, the same way `packages/*` in an empty
/// monorepo is not.
fn expand_member_pattern(root: &Path, pattern: &str) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let mut dirs: Vec<PathBuf> = vec![root.to_path_buf()];
    // Of the whole pattern, not of the component being matched: the
    // `packages` of `packages/*` is a literal, but a monorepo that has not
    // grown a `packages` directory yet is not misconfigured.
    let wildcard = pattern.contains(['*', '?', '[']);

    for component in pattern.split(['/', '\\']) {
        if component.is_empty() || component == "." {
            continue;
        }
        if component == ".." {
            bail!(
                "Invalid workspace member `{}`: a member cannot be outside the \
                 workspace root, they all share one project library",
                pattern
            );
        }

        let mut next: Vec<PathBuf> = vec![];
        if component.contains(['*', '?', '[']) {
            let glob = GlobBuilder::new(component)
                .literal_separator(true)
                .build()?
                .compile_matcher();
            for dir in &dirs {
                let Ok(entries) = fs::read_dir(dir) else {
                    continue;
                };
                for entry in entries {
                    let entry = entry?;
                    if !entry.file_type()?.is_dir() {
                        continue;
                    }
                    let name = entry.file_name().to_string_lossy().into_owned();
                    // `.rvenv`, `.rvenvlib`, `.git`: a wildcard member pattern
                    // is about the monorepo's own directories, never about the
                    // tooling's.
                    if name.starts_with('.') {
                        continue;
                    }
                    if glob.is_match(&name) {
                        next.push(entry.path());
                    }
                }
            }
        } else {
            for dir in &dirs {
                let path = dir.join(component);
                if path.is_dir() {
                    next.push(path);
                }
            }
            if next.is_empty() && !wildcard {
                bail!(
                    "Workspace member `{}` is not a directory in {}",
                    pattern,
                    root.display()
                );
            }
        }
        dirs = next;
    }

    Ok(dirs)
}

/// One matcher for a list of member patterns, matched against root-relative
/// slash-separated paths. `*` matches within one path component only, so
/// `packages/*` does not match `packages/a/b`.
fn pattern_matcher(patterns: &[String]) -> Result<GlobSet, Box<dyn Error>> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(
            GlobBuilder::new(&pattern.replace('\\', "/"))
                .literal_separator(true)
                .build()?,
        );
    }
    Ok(builder.build()?)
}

/// A relative path with `/` separators, which is how member patterns are
/// written on every platform.
fn slash_path(path: &Path) -> String {
    path.components()
        .map(|c| c.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

/// Everything `rig proj init` writes, in write order.
pub fn init_targets(root: &Path) -> Vec<PathBuf> {
    vec![
        root.join(RPROJ_MANIFEST_FILE),
        root.join(RVENV_RENVIRON_FILE),
        root.join(RVENV_GITIGNORE_FILE),
        project_shim_gitignore(root),
        project_shim_package(root),
    ]
}

/// The paths from [`init_targets`] that are already there, so that the
/// caller can name all of them at once instead of failing on the first.
///
/// The root `.gitignore` and `.Renviron` are special: rig only ever merges a
/// marked block into them (see [`update_root_gitignore`] and
/// [`update_project_renviron`]), never overwrites the rest of the file, so an
/// existing `.gitignore` or `.Renviron` -- with or without rig's block -- is
/// never a conflict. Neither is `.rvenvlib/.gitignore`, which is rig's alone.
pub fn existing_targets(root: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let gitignore = root.join(RVENV_GITIGNORE_FILE);
    let renviron = root.join(RVENV_RENVIRON_FILE);
    let shim_gitignore = project_shim_gitignore(root);
    Ok(init_targets(root)
        .into_iter()
        .filter(|p| p.exists())
        .filter(|p| *p != gitignore && *p != renviron && *p != shim_gitignore)
        .collect())
}

// ----------------------------------------------------- .gitignore, .Renviron --

/// The line range of rig's block in `text`, the contents of `path`, if it has
/// one.
fn marked_block(path: &Path, text: &str) -> Result<Option<(usize, usize)>, Box<dyn Error>> {
    let starts: Vec<usize> = text
        .lines()
        .enumerate()
        .filter(|(_, l)| l.trim() == BLOCK_START)
        .map(|(i, _)| i)
        .collect();
    let ends: Vec<usize> = text
        .lines()
        .enumerate()
        .filter(|(_, l)| l.trim() == BLOCK_END)
        .map(|(i, _)| i)
        .collect();
    match (starts.len(), ends.len()) {
        (0, 0) => Ok(None),
        (1, 1) if starts[0] < ends[0] => Ok(Some((starts[0], ends[0]))),
        _ => bail!(
            "{} has a malformed `{}` / `{}` block, fix it by hand",
            path.display(),
            BLOCK_START,
            BLOCK_END
        ),
    }
}

/// Create the project's root `.gitignore`, or add rig's block to it.
///
/// Never rewrites the whole file: an existing `.gitignore` is a file the user
/// (or `usethis`, or a git template) wrote, and clobbering it would drop
/// their ignore rules. Same fenced-block approach as
/// `library_update_rprofile` uses for `Rprofile.site`. Running this twice is
/// a no-op.
///
/// `ignore_lock` says whether the block ignores `rproj.lock`,
/// `.Renviron` and `.rvenvlib`, see [`root_gitignore_block`]. `None` keeps
/// what the existing block says, see [`gitignore_ignores_lock`], and a
/// new block commits them.
pub fn update_root_gitignore(root: &Path, ignore_lock: Option<bool>) -> Result<(), Box<dyn Error>> {
    let ignore = match ignore_lock {
        Some(x) => x,
        None => gitignore_ignores_lock(root)?,
    };
    update_marked_block(
        &root.join(RVENV_GITIGNORE_FILE),
        &root_gitignore_block(ignore),
    )
}

/// Whether rig's block in the root `.gitignore` ignores `rproj.lock`,
/// `.Renviron` and `.rvenvlib`, i.e. it has the
/// [`GITIGNORE_LOCK_IGNORED`] comment. False if there is no
/// `.gitignore`, no block, or a block from an older rig, without a mode
/// comment.
pub fn gitignore_ignores_lock(root: &Path) -> Result<bool, Box<dyn Error>> {
    let path = root.join(RVENV_GITIGNORE_FILE);
    if !path.exists() {
        return Ok(false);
    }
    let text = fs::read_to_string(&path)?;
    let Some((start, end)) = marked_block(&path, &text)? else {
        return Ok(false);
    };
    Ok(text
        .lines()
        .skip(start)
        .take(end - start)
        .any(|l| l.trim() == GITIGNORE_LOCK_IGNORED))
}

/// Set up rig's block in the root `.gitignore` for an R package: ignore
/// `rproj.lock`. Used by `rig proj import`.
/// Returns whether the file changed.
pub fn set_package_gitignore(root: &Path) -> Result<bool, Box<dyn Error>> {
    let path = root.join(RVENV_GITIGNORE_FILE);
    let before = fs::read_to_string(&path).ok();
    update_root_gitignore(root, Some(true))?;
    Ok(fs::read_to_string(&path).ok() != before)
}

/// Create the project's `.Renviron`, or add rig's block to it.
///
/// Like [`update_root_gitignore`], this keeps the user's own settings. The
/// block goes to the end of a file that does not have it yet, so that it
/// overrides an `R_LIBS_USER` set earlier in the file, and records that in
/// `RVENV_R_LIBS_USER`. A `.Renviron` written by an older rig, which was all
/// rig's and had no markers, is replaced.
pub fn update_project_renviron(root: &Path) -> Result<(), Box<dyn Error>> {
    let path = root.join(RVENV_RENVIRON_FILE);
    let block = renviron_block();
    if path.exists() {
        let text = fs::read_to_string(&path)?;
        let legacy = text.lines().next().map(str::trim) == Some(LEGACY_RENVIRON_HEADER);
        if legacy && marked_block(&path, &text)?.is_none() {
            return write_atomically(&path, block.as_bytes());
        }
    }
    update_marked_block(&path, &block)
}

/// Create `path` with `block`, or replace rig's block in it with `block`, or
/// append `block` to it, keeping everything else.
fn update_marked_block(path: &Path, block: &str) -> Result<(), Box<dyn Error>> {
    if !path.exists() {
        write_atomically(path, block.as_bytes())?;
        return Ok(());
    }

    let text = fs::read_to_string(path)?;
    let new = match marked_block(path, &text)? {
        Some((start, end)) => {
            let lines: Vec<&str> = text.lines().collect();
            let mut out = lines[..start].join("\n");
            if start > 0 {
                out.push('\n');
            }
            out.push_str(block);
            if end + 1 < lines.len() {
                out.push_str(&lines[end + 1..].join("\n"));
                out.push('\n');
            }
            out
        }
        None => {
            let mut out = text.clone();
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            if !out.is_empty() {
                out.push('\n');
            }
            out.push_str(block);
            out
        }
    };
    if new == text {
        return Ok(());
    }
    write_atomically(path, new.as_bytes())
}

// ------------------------------------------------------------ .Rbuildignore --

pub const RBUILDIGNORE_FILE: &str = ".Rbuildignore";

/// The `.Rbuildignore` patterns of rig's project files. None of them belong
/// in a package tarball: `rproj.toml` and `rproj.lock` are rig's manifest
/// and lock file, `.rvenv` and `.rvenvlib` the project environment, and
/// `.Renviron` / `.Renviron.rig` set up that environment (the latter may
/// also hold secrets).
const RBUILDIGNORE_PATTERNS: [&str; 6] = [
    r"^rproj\.toml$",
    r"^rproj\.lock$",
    r"^\.rvenv$",
    r"^\.rvenvlib$",
    r"^\.Renviron$",
    r"^\.Renviron\.rig$",
];

/// Add rig's project files to `<root>/.Rbuildignore`, creating it if
/// needed. Like `usethis::use_build_ignore()`, this appends each pattern
/// that is not in the file yet, as its own line, and leaves the rest of the
/// file alone. No block markers: R reads every line of `.Rbuildignore` as a
/// regex, it has no comments. Returns whether the file changed.
pub fn update_rbuildignore(root: &Path) -> Result<bool, Box<dyn Error>> {
    let path = root.join(RBUILDIGNORE_FILE);
    let text = if path.exists() {
        fs::read_to_string(&path)?
    } else {
        String::new()
    };
    let existing: Vec<&str> = text.lines().map(str::trim).collect();
    let missing: Vec<&str> = RBUILDIGNORE_PATTERNS
        .iter()
        .copied()
        .filter(|p| !existing.contains(p))
        .collect();
    if missing.is_empty() {
        return Ok(false);
    }
    let mut new = text.clone();
    if !new.is_empty() && !new.ends_with('\n') {
        new.push('\n');
    }
    for p in missing {
        new.push_str(p);
        new.push('\n');
    }
    write_atomically(&path, new.as_bytes())?;
    Ok(true)
}

// -------------------------------------------------------------- shim package --

/// The files of the shim package, relative to `<lib>/rvenv`, with their
/// contents.
const SHIM_FILES: [(&str, &str); 4] = [
    ("DESCRIPTION", HC_RVENV_PKG_DESCRIPTION),
    ("NAMESPACE", HC_RVENV_PKG_NAMESPACE),
    ("LICENSE", HC_RVENV_PKG_LICENSE),
    // No extension: this is the file `loadNamespace()` sources, and it is
    // named after the package.
    ("R/rvenv", HC_RVENV_PKG_CODE),
];

/// The binary file of the shim package, relative to `<lib>/rvenv`.
const SHIM_META_FILE: &str = "Meta/package.rds";

/// Write the shim package into `<lib>/rvenv`, replacing whatever is there,
/// and `<lib>/.gitignore` next to it, see [`shim_gitignore_body`].
///
/// This writes an *installed* R package without running R, which works
/// because the shim needs no lazy-load database: `loadNamespace()` sources
/// `<pkg>/R/<pkg>` if it finds it, so that file is the package's R source
/// verbatim. What is left of an install is `Meta/package.rds`, which
/// `library()` insists on, and the `Built:` field of `DESCRIPTION`. Both are
/// generated and committed, see `xtask/src/rvenv_shim.rs` for how, and why
/// they claim to have been built by R 4.0.0.
///
/// One copy has to work with every R the project may be opened with, because
/// the result is committed to version control -- so this deliberately does not
/// depend on the project's R version.
pub fn write_shim_package(lib: &Path) -> Result<(), Box<dyn Error>> {
    let pkg = lib.join(RVENV_SHIM_PKG);
    if pkg.exists() {
        fs::remove_dir_all(&pkg)?;
    }
    fs::create_dir_all(pkg.join("R"))?;
    fs::create_dir_all(pkg.join("Meta"))?;
    // The embedded text files may be checked out with CRLF, e.g. on Windows
    // without a .gitattributes rule. R reads either, but the project keeps a
    // copy of them under version control, so write the same bytes everywhere.
    for (path, contents) in SHIM_FILES {
        write_atomically(&pkg.join(path), contents.replace("\r\n", "\n").as_bytes())?;
    }
    write_atomically(&pkg.join(SHIM_META_FILE), HC_RVENV_PKG_META)?;
    write_atomically(
        &lib.join(RVENV_GITIGNORE_FILE),
        shim_gitignore_body().as_bytes(),
    )?;
    Ok(())
}

/// The files of the shim library at `lib` that are missing, relative to
/// `lib`. Empty if the shim is complete. A file can go missing without the
/// rest if the user's ignore rules kept it out of version control, typically
/// `*.rds` dropping `Meta/package.rds`.
pub fn missing_shim_files(lib: &Path) -> Vec<String> {
    let pkg = Path::new(RVENV_SHIM_PKG);
    let mut paths: Vec<PathBuf> = SHIM_FILES.iter().map(|(p, _)| pkg.join(p)).collect();
    paths.push(pkg.join(SHIM_META_FILE));
    paths.push(PathBuf::from(RVENV_GITIGNORE_FILE));
    paths
        .into_iter()
        .filter(|p| !lib.join(p).exists())
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .collect()
}

// --------------------------------------------------------------------- init --

/// Write the tracked part of the `.rvenv` layout, and return what was
/// written. Does not write `rproj.toml`, that is the manifest half of
/// `rig proj init`.
///
/// The caller is expected to have run the [`existing_targets`] check first.
pub fn rvenv_init(root: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let shim_lib = project_shim_library(root);

    let renviron = root.join(RVENV_RENVIRON_FILE);
    update_project_renviron(root)?;

    update_root_gitignore(root, None)?;

    // The project library itself is not created here: `rig proj sync` makes
    // it, and until then there is nothing to put in it.
    write_shim_package(&shim_lib)?;

    Ok(vec![
        renviron,
        root.join(RVENV_GITIGNORE_FILE),
        project_shim_gitignore(root),
        project_shim_package(root),
    ])
}

/// Fill in `.Renviron` and `.rvenvlib` for a project that already has an
/// `rproj.toml` but is missing them -- deleted locally, or a manifest that
/// predates rvenv. Every `rig proj` subcommand that operates on an existing
/// project calls this, so that R started directly (terminal, RStudio,
/// Positron) keeps working: those commands never read either file
/// themselves, they set `R_LIBS_USER` on their own. A no-op if the manifest
/// is missing (nothing to fill in).
///
/// If the shim package is there, but some of its files are not, e.g.
/// because the user's ignore rules kept `Meta/package.rds` out of version
/// control, this writes it again and says which files were missing. Projects
/// set up by an older rig also get `.rvenvlib/.gitignore` this way.
///
/// If the shim package is complete, this still creates or updates
/// rig's block in `.Renviron`, so that a deleted `.Renviron` comes back and
/// projects set up by an older rig pick up fixes to it, e.g. quoting
/// `RVENV_R_LIBS_USER` for Windows paths.
pub fn ensure_rvenv_files(root: &Path) -> Result<(), Box<dyn Error>> {
    if !root.join(RPROJ_MANIFEST_FILE).exists() {
        return Ok(());
    }
    if project_shim_package(root).exists() {
        let missing = missing_shim_files(&project_shim_library(root));
        if !missing.is_empty() {
            write_shim_package(&project_shim_library(root))?;
            let what = missing
                .iter()
                .map(|p| format!("{}/{}", RVENV_SHIM_DIR, p))
                .collect::<Vec<_>>()
                .join(", ");
            // A project from an older rig only lacks the `.gitignore`; the
            // rest going missing points at the user's ignore rules.
            let hint = if missing == [RVENV_GITIGNORE_FILE] {
                String::new()
            } else {
                " If these were missing from a fresh clone, your ignore \
                 rules (e.g. *.rds) probably kept them out of git."
                    .to_string()
            };
            OUTPUT.info(&format!(
                "Filled in missing {}. Commit all of {}.{}",
                what, RVENV_SHIM_DIR, hint
            ));
            debug!("Filled in missing {} in {}", what, root.display());
        }
    } else {
        rvenv_init(root)?;
        OUTPUT.info("Filled in missing .Renviron/.rvenvlib for this project");
        debug!(
            "Filled in missing .Renviron/.rvenvlib in {}",
            root.display()
        );
        return Ok(());
    }
    refresh_project_renviron(root)
}

/// What [`ensure_rvenv_files`] would fill in, without writing anything:
/// `None` if the project's `.Renviron` and shim package are all there, or the
/// project has no `rproj.toml`. For `rig proj sync --dry-run` and `--check`.
pub fn rvenv_files_missing(root: &Path) -> Option<String> {
    if !root.join(RPROJ_MANIFEST_FILE).exists() {
        return None;
    }
    if !project_shim_package(root).exists() {
        return Some(".Renviron/.rvenvlib".to_string());
    }
    let mut missing: Vec<String> = missing_shim_files(&project_shim_library(root))
        .iter()
        .map(|p| format!("{}/{}", RVENV_SHIM_DIR, p))
        .collect();
    if !root.join(RVENV_RENVIRON_FILE).exists() {
        missing.insert(0, RVENV_RENVIRON_FILE.to_string());
    }
    (!missing.is_empty()).then(|| missing.join(", "))
}

/// Create the project's `.Renviron`, or add or update rig's block in it, and
/// say so if anything changed.
fn refresh_project_renviron(root: &Path) -> Result<(), Box<dyn Error>> {
    let path = root.join(RVENV_RENVIRON_FILE);
    let old = if path.exists() {
        Some(fs::read_to_string(&path)?)
    } else {
        None
    };
    update_project_renviron(root)?;
    match old {
        None => {
            OUTPUT.info("Created missing .Renviron for this project");
            debug!("Created missing {}", path.display());
        }
        Some(old) if fs::read_to_string(&path)? != old => {
            OUTPUT.info("Updated rig's settings in the project .Renviron");
            debug!("Updated rig's block in {}", path.display());
        }
        Some(_) => {}
    }
    Ok(())
}

// --------------------------------------------------------------------- sync --

/// What an environment was built against, written to `.rvenv/rvenv.cfg`.
///
/// The `pyvenv.cfg` analog, and load bearing in the same way: installed R
/// packages are tied to the R *minor* version, the platform and the
/// architecture, so an environment that is used with a different R than it
/// was solved for is broken, not merely stale.
///
/// `rig proj sync` rewrites this file every time: the lock file decides what
/// the environment is, so there is nothing here to preserve. It carries no
/// timestamp for the same reason -- two syncs in a row write the same bytes.
#[derive(Debug, Clone, PartialEq)]
pub struct RvenvCfg {
    /// The name of the R installation, as `rig list` shows it, e.g. `4.6` or
    /// `4.6-arm64`.
    pub r_version: String,
    /// `<major>.<minor>`, the version R packages are actually tied to.
    pub r_minor: String,
    /// The absolute path of the R binary the wrappers forward to.
    pub r_binary: PathBuf,
    /// The platform the lock file was solved for.
    pub platform: String,
    /// The architecture of the R installation.
    pub r_arch: String,
    /// The version of rig that wrote this file.
    pub rig_version: String,
    /// The shared dev-tools library for `r_version`, `<user library>/__tools`
    /// (see [`crate::library::get_library_path`]). Computed once here,
    /// rather than derived by the shim from `RVENV_R_LIBS_USER` at R
    /// startup, because `rig run`'s wrapper sets `R_LIBS_USER` to the
    /// project library before R starts, and R's own `.Renviron` handling
    /// then captures that already-overridden value into
    /// `RVENV_R_LIBS_USER`, not the genuine per-R-version default.
    pub tools_lib: PathBuf,
}

impl RvenvCfg {
    /// The `rvenv.cfg` body: `key = value` lines, like `pyvenv.cfg`.
    pub fn body(&self) -> String {
        format!(
            "\
# Managed by rig (rig proj sync). Do not edit, `rig proj sync` rewrites it.
#
# R packages are tied to the R minor version, the platform and the
# architecture, so this file records all three.
r-version = {}
r-minor = {}
r-binary = {}
platform = {}
r-arch = {}
rig = {}
tools-lib = {}
",
            self.r_version,
            self.r_minor,
            self.r_binary.display(),
            self.platform,
            self.r_arch,
            self.rig_version,
            self.tools_lib.display()
        )
    }

    /// Parse an `rvenv.cfg` body. Unknown keys are ignored, so that an older
    /// rig can still read a file a newer one wrote.
    pub fn parse(text: &str) -> Result<RvenvCfg, Box<dyn Error>> {
        let mut fields: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            match line.split_once('=') {
                Some((key, value)) => {
                    fields.insert(key.trim(), value.trim());
                }
                None => bail!("Malformed line in {}: {}", RVENV_CFG_FILE, line),
            }
        }
        let get = |key: &str| -> Result<String, Box<dyn Error>> {
            match fields.get(key) {
                Some(value) => Ok((*value).to_string()),
                None => bail!("Missing `{}` from {}", key, RVENV_CFG_FILE),
            }
        };
        Ok(RvenvCfg {
            r_version: get("r-version")?,
            r_minor: get("r-minor")?,
            r_binary: PathBuf::from(get("r-binary")?),
            platform: get("platform")?,
            r_arch: get("r-arch")?,
            rig_version: get("rig")?,
            // Missing, not an error: a file written before this key existed.
            // `rig proj sync` rewrites the file every time anyway.
            tools_lib: PathBuf::from(fields.get("tools-lib").copied().unwrap_or("")),
        })
    }
}

/// Read `<root>/.rvenv/rvenv.cfg`, or `None` if the environment has never
/// been synced.
pub fn read_rvenv_cfg(root: &Path) -> Result<Option<RvenvCfg>, Box<dyn Error>> {
    let path = project_venv(root).join(RVENV_CFG_FILE);
    if !path.exists() {
        return Ok(None);
    }
    Ok(Some(RvenvCfg::parse(&fs::read_to_string(&path)?)?))
}

/// The environment variables that make an R session use the project.
///
/// The one source of truth for the activation environment: the `.shim`
/// config files of the Windows `.exe` shims list it verbatim, and the Unix
/// wrapper and the activation scripts spell out the same variables, relative
/// to `$RVENV`.
///
/// `R_LIBS` is deliberately empty, so that the project library stays
/// `.libPaths()[1]`, which is where `install.packages()` writes.
///
/// The paths always use `/` as the separator, on Windows too, see
/// [`r_path`].
pub fn rvenv_env_vars(venv: &Path) -> Vec<(String, String)> {
    let venv = r_path(venv).display().to_string();
    vec![
        ("RVENV".to_string(), venv.clone()),
        (
            "R_LIBS_USER".to_string(),
            format!("{}/{}", venv, RVENV_LIB_SUBDIR),
        ),
        ("R_LIBS".to_string(), String::new()),
        ("R_LIBS_SITE".to_string(), RVENV_NO_SITE.to_string()),
        (
            "R_REPOSITORIES".to_string(),
            format!("{}/{}/{}", venv, RVENV_ETC_SUBDIR, RVENV_REPOS_FILE),
        ),
    ]
}

/// The repositories the environment installs from, as `R_REPOSITORIES`
/// entries. `repos` are the repositories the lock file was solved with, the
/// ones that are on, in order of precedence, see
/// [`crate::rproj::RprojLockOptions::repositories`].
///
/// `R_REPOSITORIES` is a plain environment variable R reads at startup, so it
/// survives `--vanilla` and is inherited by child processes -- unlike
/// `options(repos = )`, which neither does.
fn repositories_contents(
    platform: &str,
    repos: &[LockRepository],
    bioc_version: Option<&str>,
) -> RepositoriesContents {
    let entry = |name: &str, url: &str, menu: &str| RepoFileEntry {
        name: name.to_string(),
        description: menu.to_string(),
        url: url.to_string(),
        default: true,
        source: true,
        win_binary: true,
        mac_binary: true,
    };

    // The first entry goes into the file as `CRAN`, keeping its own name as
    // the menu name. R starts with an unresolved `CRAN = "@CRAN@"`
    // placeholder in `getOption("repos")`, and only an entry of that name
    // replaces it -- leave the placeholder in, and `install.packages()`
    // fails with "trying to use CRAN without setting a mirror". Naming the
    // main repository `CRAN` is the usual R idiom for this, the same thing
    // `options(repos = c(CRAN = ...))` does.
    let mut data = vec![];
    // The lock file only lists the repositories that are on. Without `cran`
    // the first of the project's own repositories is the main one.
    let cran = repos.iter().find(|r| r.is_cran());
    let cran_enabled = cran.is_some();
    let url_repos: Vec<&LockRepository> = repos
        .iter()
        .filter(|r| !r.is_cran() && !r.is_bioc() && r.url.is_some())
        .collect();
    // A `cran` entry with the URL of a server that is not Package Manager,
    // e.g. an internal CRAN mirror, is the main repository as it is.
    let cran_mirror =
        cran.and_then(|c| c.url.as_deref().filter(|_| instance_repo_url(c).is_none()));
    match cran
        .filter(|_| cran_mirror.is_none())
        .and_then(|c| ppm_snapshot_url(&ppm_repo_base(c, "cran"), platform, &ppm_lock_snapshot(c)))
    {
        // `rig proj sync` installs P3M binaries for the lock file's target,
        // so an `install.packages()` in the environment should reach the
        // same packages. That means P3M first, at the target's own binary
        // URL -- the project's own repositories keep their names and follow
        // it at lower precedence.
        Some(url) => {
            let menu = if cran.and_then(instance_repo_url).is_some() {
                INSTANCE_MENU_NAME
            } else {
                PPM_MENU_NAME
            };
            data.push(entry(RVENV_CRAN_NAME, &url, menu))
        }
        // A source-only lock file has no P3M target, so there is nothing to
        // prefer over what the project asks for. A private Package Manager's
        // CRAN repository is still the main one.
        None if cran_mirror.is_some() => {
            let url = cran_mirror.unwrap_or(RVENV_DEFAULT_REPO_URL);
            data.push(entry(RVENV_CRAN_NAME, url, "CRAN"))
        }
        None if url_repos.is_empty() && cran_enabled => {
            let url = cran
                .and_then(|c| instance_repo_url(c).and(c.snapshot_url.as_deref()))
                .or_else(|| cran.and_then(instance_repo_url))
                .unwrap_or(RVENV_DEFAULT_REPO_URL);
            data.push(entry(RVENV_CRAN_NAME, url, "CRAN"))
        }
        None => {}
    }
    let first_is_ppm = !data.is_empty();
    for r in repos {
        // The Bioconductor repositories go where the lock file's `bioc` entry
        // is.
        if r.is_bioc() {
            if let Some(v) = bioc_version {
                // A Bioconductor mirror, not Package Manager, has the
                // releases at its root, without snapshots.
                let urls = match r.url.as_deref().filter(|_| instance_repo_url(r).is_none()) {
                    Some(mirror) => bioc_mirror_urls(mirror, v),
                    None => bioc_repo_urls(
                        platform,
                        &ppm_repo_base(r, "bioconductor"),
                        &ppm_lock_snapshot(r),
                        v,
                    ),
                };
                for (name, url) in urls {
                    data.push(entry(name, &url, name));
                }
            }
            continue;
        }
        // CRAN is above: P3M or the Package Manager or mirror of the entry.
        if r.is_cran() {
            continue;
        }
        let Some(url) = &r.url else {
            continue;
        };
        // A Bioconductor repository of a private Package Manager, e.g. a
        // curated one, has R's Bioconductor repositories below it.
        if matches!(
            r.repo_type,
            Some(
                crate::repos::detect::RepoType::PpmBioc
                    | crate::repos::detect::RepoType::PpmBiocExtendedOffline
                    | crate::repos::detect::RepoType::PpmCuratedBiocExternal
                    | crate::repos::detect::RepoType::PpmCuratedBiocExtendedOffline
            )
        ) {
            if let Some(v) = bioc_version {
                let base = strip_ppm_snapshot(url);
                for (sub, url) in bioc_repo_urls(platform, &base, &lock_snapshot(r), v) {
                    let name = format!("{}-{}", r.name, sub);
                    if !data.iter().any(|e: &RepoFileEntry| e.name == name) {
                        data.push(entry(&name, &url, &name));
                    }
                }
            }
            continue;
        }
        // A curated repository is at the transaction the lock file was
        // solved at, so `install.packages()` sees the same packages.
        let url = r.snapshot_url.as_ref().unwrap_or(url);
        let is_first = url_repos.first().is_some_and(|f| std::ptr::eq(*f, r));
        let name = if is_first && !first_is_ppm {
            RVENV_CRAN_NAME
        } else {
            &r.name
        };
        // A repositories file with two entries of the same name is a
        // `getOption("repos")` with a duplicated name, which R handles
        // badly. The higher-precedence entry wins; a project repository
        // called `CRAN` is dropped in favor of P3M, which serves the same
        // packages.
        if data.iter().any(|e: &RepoFileEntry| e.name == name) {
            continue;
        }
        data.push(entry(name, url, &r.name));
    }
    RepositoriesContents {
        data,
        comments: vec![(
            1,
            "# Managed by rig (rig proj sync). Do not edit, `rig proj sync` rewrites it."
                .to_string(),
        )],
    }
}

/// Substitute the placeholders of an `src/data/rvenv` template.
fn render(template: &str, venv: &Path, name: &str, r_binary: &Path) -> String {
    template
        .replace("@RVENV@", &r_path(venv).display().to_string())
        .replace("@RVENV_NAME@", name)
        .replace("@R_BINARY@", &r_binary.display().to_string())
        .replace("@R_HOME@", &r_home_of(r_binary).display().to_string())
        .replace("@RVENV_EXPORTS@", shell_exports().trim_end())
}

/// The R home directory (`R.home()`) of the R installation that `r_binary`
/// (its `bin/R` or `bin/Rscript`) belongs to. The `.rvenv/bin/R` wrapper
/// writes it into an `R_HOME_DIR=` line, which is what Positron reads to
/// find the R installation behind a `bin/R` script.
///
/// If the installation cannot be inspected, guess from the usual layout:
/// `lib/R` under the installation directory on Linux, the installation
/// directory itself on macOS.
fn r_home_of(r_binary: &Path) -> PathBuf {
    let base = r_binary
        .parent()
        .and_then(|bin| bin.parent())
        .unwrap_or_else(|| Path::new(""));
    if let Some(home) = crate::common::installed_r_home(&base.to_string_lossy()) {
        // Rebuilt from its components, to drop the trailing `/` that
        // `installed_r_home` leaves when the R home is `base` itself.
        return home.components().collect();
    }
    if cfg!(target_os = "linux") {
        base.join("lib").join("R")
    } else {
        base.to_path_buf()
    }
}

/// The `export` lines of the `.rvenv/bin/R` wrapper, from
/// [`rvenv_env_vars`], so that the wrapper and the Windows shims cannot
/// drift apart.
///
/// The paths are relative to `$RVENV`, which the wrapper works out from its
/// own location -- that is what keeps the environment relocatable. `RVENV`
/// itself is left out for the same reason: the wrapper sets it.
#[cfg(not(windows))]
fn shell_exports() -> String {
    rvenv_env_vars(Path::new("$RVENV"))
        .into_iter()
        .filter(|(name, _)| name != "RVENV")
        .map(|(name, value)| format!("export {}=\"{}\"\n", name, value))
        .collect()
}

#[cfg(windows)]
fn shell_exports() -> String {
    // The Windows wrappers are `.exe` shims with the same variables in their
    // `.shim` config files, so there is no shell wrapper to fill in here.
    String::new()
}

/// The `Rscript` next to an `R` binary.
pub(crate) fn rscript_of(r_binary: &Path) -> PathBuf {
    let name = if cfg!(windows) {
        "Rscript.exe"
    } else {
        "Rscript"
    };
    match r_binary.parent() {
        Some(dir) => dir.join(name),
        None => PathBuf::from(name),
    }
}

/// Runs `write`, a closure that (over)writes `path`, and reports `path` back
/// only if its bytes actually changed (or it did not exist before).
///
/// Every file `rvenv_sync` touches is derived from `cfg` and the manifest, so
/// an already up-to-date project would otherwise rewrite the same bytes on
/// every `rig proj sync` and still be reported as "written" -- which is what
/// drove `rig proj sync`'s "Updated the project environment" message to fire
/// on every run, even a pure no-op one.
fn write_if_changed(
    path: PathBuf,
    write: impl FnOnce() -> Result<(), Box<dyn Error>>,
) -> Result<Option<PathBuf>, Box<dyn Error>> {
    let before = fs::read(&path).ok();
    write()?;
    let after = fs::read(&path)?;
    Ok((before.as_deref() != Some(after.as_slice())).then_some(path))
}

/// Write the machine-specific part of the `.rvenv` layout -- `rvenv.cfg`,
/// `etc/repositories`, the `bin/` wrappers and the activation scripts -- and
/// return what actually changed.
///
/// Everything here is derived from `cfg` and the lock file's repositories,
/// `repos` and `bioc_version`, so this is
/// idempotent: running it twice writes the same bytes, and the second run
/// reports nothing changed.
pub fn rvenv_sync(
    root: &Path,
    cfg: &RvenvCfg,
    repos: &[LockRepository],
    bioc_version: Option<&str>,
) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let venv = project_venv(root);
    let bin = project_bin(root);
    let etc = project_etc(root);
    fs::create_dir_all(&bin)?;
    fs::create_dir_all(&etc)?;

    // The name in the shell prompt of an activated environment. The project
    // directory's name, like Python's, not the manifest's project name: a
    // prompt is about where you are.
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| RVENV_DIR.to_string());

    let mut written = vec![];

    let cfg_path = venv.join(RVENV_CFG_FILE);
    if let Some(p) = write_if_changed(cfg_path.clone(), || {
        write_atomically(&cfg_path, cfg.body().as_bytes())
    })? {
        written.push(p);
    }

    let onload_path = venv.join(RVENV_ONLOAD_FILE);
    if let Some(p) = write_if_changed(onload_path.clone(), || {
        write_atomically(&onload_path, RVENV_ONLOAD_TEMPLATE.as_bytes())
    })? {
        written.push(p);
    }

    let repos_path = etc.join(RVENV_REPOS_FILE);
    let repos_path_str = repos_path
        .to_str()
        .ok_or("The project path is not valid Unicode")?
        .to_string();
    if let Some(p) = write_if_changed(repos_path.clone(), || {
        write_repositories_file(
            repositories_contents(&cfg.platform, repos, bioc_version),
            &repos_path_str,
        )
    })? {
        written.push(p);
    }

    written.extend(write_wrappers(&venv, &bin, &cfg.r_binary)?);

    for (file, template) in ACTIVATE_TEMPLATES {
        let path = bin.join(file);
        let bytes = render(template, &venv, &name, &cfg.r_binary);
        if let Some(p) =
            write_if_changed(path.clone(), || write_atomically(&path, bytes.as_bytes()))?
        {
            written.push(p);
        }
    }

    Ok(written)
}

/// The activation scripts, one per shell. These are sourced, not run, so
/// they do not need the executable bit -- except `activate.bat`, which is
/// run, and which needs no bit on Windows anyway.
const RVENV_ONLOAD_TEMPLATE: &str = include_str!("data/rvenv/onload.R");

const ACTIVATE_TEMPLATES: &[(&str, &str)] = &[
    ("activate", include_str!("data/rvenv/activate.sh")),
    ("activate.csh", include_str!("data/rvenv/activate.csh")),
    ("activate.fish", include_str!("data/rvenv/activate.fish")),
    ("activate.bat", include_str!("data/rvenv/activate.bat")),
    ("deactivate.bat", include_str!("data/rvenv/deactivate.bat")),
    ("Activate.ps1", include_str!("data/rvenv/Activate.ps1")),
];

/// `.rvenv/bin/R` and `.rvenv/bin/Rscript`: wrapper scripts on Unix, `.exe`
/// shims on Windows. Either way they set the environment of
/// [`rvenv_env_vars`] and then hand over to the real R.
///
/// A symlink would not do: it resolves `R_HOME` correctly, but it carries no
/// environment, so putting `.rvenv/bin` on `PATH` would install into the
/// user's own library.
#[cfg(not(windows))]
fn write_wrappers(
    venv: &Path,
    bin: &Path,
    r_binary: &Path,
) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let template = include_str!("data/rvenv/R.sh");
    let mut written = vec![];
    for (file, target) in [
        ("R", r_binary.to_path_buf()),
        ("Rscript", rscript_of(r_binary)),
    ] {
        let path = bin.join(file);
        let bytes = render(template, venv, "", &target);
        if let Some(p) =
            write_if_changed(path.clone(), || write_executable(&path, bytes.as_bytes()))?
        {
            written.push(p);
        }
    }
    Ok(written)
}

#[cfg(windows)]
fn write_wrappers(
    venv: &Path,
    bin: &Path,
    r_binary: &Path,
) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let envs = rvenv_env_vars(venv);
    let mut written = vec![];
    for (file, target) in [
        ("R.exe", r_binary.to_path_buf()),
        ("Rscript.exe", rscript_of(r_binary)),
    ] {
        let path = bin.join(file);
        let config = crate::shim_format::config_path(&path);
        let target_str = target
            .to_str()
            .ok_or("The R installation path is not valid Unicode")?
            .to_string();
        // The shim `.exe` is an unmodified copy of `rig-shim.exe`, and the
        // project's settings go into its `.shim` config file, so check both
        // for changes.
        let exe_before = fs::read(&path).ok();
        let config_before = fs::read(&config).ok();
        // No marker: these shims are not rig's default-version quick links,
        // they belong to one project and one R installation.
        crate::windows::write_shim_link_env(&path, &target_str, "", &envs)?;
        if exe_before != Some(fs::read(&path)?) {
            written.push(path);
        }
        if config_before != Some(fs::read(&config)?) {
            written.push(config);
        }
    }
    Ok(written)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renviron_block_is_what_the_shim_expects() {
        let body = renviron_block();
        assert!(body.starts_with(&format!("{}\n", BLOCK_START)));
        assert!(body.ends_with(&format!("\n{}\n", BLOCK_END)));
        // Not the project library: this is the library the shim itself is
        // loaded from, the shim switches to the project library. Child R
        // processes of an R that loaded the shim get the parent's library
        // path from RVENV_CHILD_R_LIBS_USER instead.
        assert!(body.contains("\nR_LIBS_USER=\"${RVENV_CHILD_R_LIBS_USER:-.rvenvlib}\"\n"));
        // Recorded before R_LIBS_USER is overwritten, so that the shim can
        // restore it for a project that has no library yet. Quoted, because
        // R drops unquoted backslashes, which breaks Windows paths.
        assert!(body.contains("\nRVENV_R_LIBS_USER=\"${R_LIBS_USER}\"\nR_LIBS_USER="));
        // The VS Code session watcher is turned off until `onload.R`, which
        // restores these from the RVENV_ copies, recorded first. In child R
        // processes they keep the parent's values, from the RVENV_CHILD_
        // copies.
        for var in ["VSCODE_R_SESS_STARTUP_FILE", "VSCODE_R_SESS_PKG_PATH"] {
            assert!(body.contains(&format!(
                "\nRVENV_{var}=\"${{{var}}}\"\n{var}=\"${{RVENV_CHILD_{var}}}\"\n",
                var = var
            )));
        }
        // The shim package has to come first, and the rest of R's default
        // package list has to be spelled out. Only if it is not set yet:
        // the shim sets it without `rvenv` for child R processes.
        assert!(body.contains(
            "\nR_DEFAULT_PACKAGES=${R_DEFAULT_PACKAGES:-rvenv,datasets,utils,grDevices,graphics,stats,methods}\n"
        ));
    }

    #[test]
    fn the_gitignore_block_ignores_all_of_rvenv() {
        let root = root_gitignore_block(false);
        assert!(root.contains("\n/.rvenv/\n"));
        // The shim package lives outside .rvenv entirely, so there is no
        // exception to carve out.
        assert!(!root.contains("!/.rvenv"));
    }

    #[test]
    fn the_gitignore_block_ignores_renviron_rig() {
        assert!(root_gitignore_block(false).contains("\n/.Renviron.rig\n"));
    }

    #[test]
    fn the_gitignore_block_says_whether_the_lock_file_is_committed() {
        let commit = root_gitignore_block(false);
        assert!(commit.contains(&format!("\n{}\n", GITIGNORE_LOCK_COMMITTED)));
        assert!(!commit.contains(GITIGNORE_LOCK_IGNORED));
        assert!(!commit.lines().any(|l| l == "/rproj.lock"));

        let ignore = root_gitignore_block(true);
        assert!(ignore.contains(&format!("\n{}\n", GITIGNORE_LOCK_IGNORED)));
        assert!(!ignore.contains(GITIGNORE_LOCK_COMMITTED));
        assert!(ignore.lines().any(|l| l == "/rproj.lock"));

        // `.Renviron` and `.rvenvlib` are committed either way.
        for block in [&commit, &ignore] {
            for p in [".Renviron", ".rvenvlib"] {
                assert!(
                    !block.lines().any(|l| !l.starts_with('#')
                        && l.contains(p)
                        && !l.contains(".Renviron.rig")),
                    "{} ignored",
                    p
                );
            }
        }
    }

    #[test]
    fn package_gitignore_survives_a_rewrite() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".gitignore");
        fs::write(&path, "*.log\n").unwrap();
        assert!(!gitignore_ignores_lock(tmp.path()).unwrap());
        assert!(set_package_gitignore(tmp.path()).unwrap());
        assert!(gitignore_ignores_lock(tmp.path()).unwrap());
        let once = fs::read_to_string(&path).unwrap();
        assert!(once.starts_with("*.log\n"));
        assert!(once.contains("\n/rproj.lock\n"));
        assert_eq!(once.matches(BLOCK_START).count(), 1);

        // Idempotent.
        assert!(!set_package_gitignore(tmp.path()).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), once);

        // `rvenv_init()` rewrites the block keeping the mode, e.g. in a
        // fresh clone, where `.rvenvlib` is missing.
        rvenv_init(tmp.path()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), once);

        // Switching back drops the pattern.
        update_root_gitignore(tmp.path(), Some(false)).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("\n/rproj.lock\n"));
        assert!(!gitignore_ignores_lock(tmp.path()).unwrap());
    }

    #[test]
    fn old_gitignore_block_without_mode_commits_the_lock_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".gitignore");
        fs::write(
            &path,
            format!("{}\n/.rvenv/\n/.Renviron.rig\n{}\n", BLOCK_START, BLOCK_END),
        )
        .unwrap();
        assert!(!gitignore_ignores_lock(tmp.path()).unwrap());
        update_root_gitignore(tmp.path(), None).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            root_gitignore_block(false)
        );
    }

    #[test]
    fn rbuildignore_is_created_when_missing() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(update_rbuildignore(tmp.path()).unwrap());
        let text = fs::read_to_string(tmp.path().join(".Rbuildignore")).unwrap();
        assert_eq!(text, RBUILDIGNORE_PATTERNS.join("\n") + "\n");
    }

    #[test]
    fn rbuildignore_keeps_user_patterns_and_adds_only_missing_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".Rbuildignore");
        fs::write(&path, "^.*\\.Rproj$\n^\\.rvenv$").unwrap();
        assert!(update_rbuildignore(tmp.path()).unwrap());
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("^.*\\.Rproj$\n^\\.rvenv$\n"));
        assert_eq!(text.matches("^\\.rvenv$").count(), 1);
        for p in RBUILDIGNORE_PATTERNS {
            assert!(text.lines().any(|l| l == p), "{} missing", p);
        }
    }

    #[test]
    fn rbuildignore_update_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".Rbuildignore");
        update_rbuildignore(tmp.path()).unwrap();
        let first = fs::read_to_string(&path).unwrap();
        assert!(!update_rbuildignore(tmp.path()).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), first);
    }

    #[test]
    fn rbuildignore_patterns_match_only_rig_files() {
        let res: Vec<regex::Regex> = RBUILDIGNORE_PATTERNS
            .iter()
            .map(|p| regex::Regex::new(p).unwrap())
            .collect();
        let ignored = |f: &str| res.iter().any(|r| r.is_match(f));
        for f in [
            "rproj.toml",
            "rproj.lock",
            ".rvenv",
            ".rvenvlib",
            ".Renviron",
            ".Renviron.rig",
        ] {
            assert!(ignored(f), "{} not ignored", f);
        }
        for f in ["R/rproj.R", "DESCRIPTION", "inst/.Renviron", "xrproj.toml"] {
            assert!(!ignored(f), "{} ignored", f);
        }
    }

    #[test]
    fn gitignore_is_created_when_missing() {
        let tmp = tempfile::tempdir().unwrap();
        update_root_gitignore(tmp.path(), None).unwrap();
        let text = fs::read_to_string(tmp.path().join(".gitignore")).unwrap();
        assert_eq!(text, root_gitignore_block(false));
    }

    #[test]
    fn gitignore_keeps_user_rules() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".gitignore");
        fs::write(&path, "*.Rproj\n.Rhistory\n").unwrap();
        update_root_gitignore(tmp.path(), None).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("*.Rproj\n.Rhistory\n"));
        assert!(text.contains("/.rvenv/"));
    }

    #[test]
    fn gitignore_update_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".gitignore");
        fs::write(&path, "*.log\n").unwrap();
        update_root_gitignore(tmp.path(), None).unwrap();
        let once = fs::read_to_string(&path).unwrap();
        update_root_gitignore(tmp.path(), None).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), once);
    }

    #[test]
    fn gitignore_block_is_replaced_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".gitignore");
        fs::write(
            &path,
            format!(
                "before\n{}\nstale content\n{}\nafter\n",
                BLOCK_START, BLOCK_END
            ),
        )
        .unwrap();
        update_root_gitignore(tmp.path(), None).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("before\n"));
        assert!(text.ends_with("after\n"));
        assert!(!text.contains("stale content"));
        assert_eq!(text.matches(BLOCK_START).count(), 1);
    }

    #[test]
    fn gitignore_with_a_broken_block_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".gitignore");
        fs::write(&path, format!("{}\nno end marker\n", BLOCK_START)).unwrap();
        assert!(update_root_gitignore(tmp.path(), None).is_err());
    }

    #[test]
    fn renviron_is_created_when_missing() {
        let tmp = tempfile::tempdir().unwrap();
        update_project_renviron(tmp.path()).unwrap();
        let text = fs::read_to_string(tmp.path().join(".Renviron")).unwrap();
        assert_eq!(text, renviron_block());
    }

    #[test]
    fn renviron_keeps_user_settings() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".Renviron");
        fs::write(&path, "GITHUB_PAT=secret\nR_LIBS_USER=~/mylib").unwrap();
        update_project_renviron(tmp.path()).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        // rig's block comes last, so that it overrides the user's
        // R_LIBS_USER, and records it in RVENV_R_LIBS_USER.
        assert_eq!(
            text,
            format!(
                "GITHUB_PAT=secret\nR_LIBS_USER=~/mylib\n\n{}",
                renviron_block()
            )
        );
    }

    #[test]
    fn renviron_update_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".Renviron");
        fs::write(&path, "FOO=bar\n").unwrap();
        update_project_renviron(tmp.path()).unwrap();
        let once = fs::read_to_string(&path).unwrap();
        update_project_renviron(tmp.path()).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), once);
    }

    #[test]
    fn renviron_block_is_replaced_in_place() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".Renviron");
        fs::write(
            &path,
            format!(
                "BEFORE=1\n{}\nR_LIBS_USER=stale\n{}\nAFTER=1\n",
                BLOCK_START, BLOCK_END
            ),
        )
        .unwrap();
        update_project_renviron(tmp.path()).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with("BEFORE=1\n"));
        assert!(text.ends_with("AFTER=1\n"));
        assert!(!text.contains("stale"));
        assert!(text.contains("\nR_LIBS_USER=\"${RVENV_CHILD_R_LIBS_USER:-.rvenvlib}\"\n"));
        assert_eq!(text.matches(BLOCK_START).count(), 1);
    }

    #[test]
    fn a_legacy_renviron_is_replaced() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(".Renviron");
        fs::write(
            &path,
            format!(
                "{}\nRVENV_R_LIBS_USER=${{R_LIBS_USER}}\nR_LIBS_USER=.rvenvlib\n",
                LEGACY_RENVIRON_HEADER
            ),
        )
        .unwrap();
        update_project_renviron(tmp.path()).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text, renviron_block());
    }

    #[test]
    fn a_renviron_is_never_a_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join(".Renviron"), "FOO=bar\n").unwrap();
        assert!(existing_targets(tmp.path()).unwrap().is_empty());
        update_project_renviron(tmp.path()).unwrap();
        assert!(existing_targets(tmp.path()).unwrap().is_empty());
    }

    #[test]
    fn ensure_rvenv_files_recreates_a_deleted_renviron() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join(RPROJ_MANIFEST_FILE), "").unwrap();
        rvenv_init(root).unwrap();
        fs::remove_file(root.join(".Renviron")).unwrap();
        ensure_rvenv_files(root).unwrap();
        let text = fs::read_to_string(root.join(".Renviron")).unwrap();
        assert_eq!(text, renviron_block());
    }

    #[test]
    fn ensure_rvenv_files_updates_an_old_renviron_block() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join(RPROJ_MANIFEST_FILE), "").unwrap();
        rvenv_init(root).unwrap();
        let path = root.join(".Renviron");
        fs::write(
            &path,
            format!(
                "FOO=bar\n{}\nRVENV_R_LIBS_USER=${{R_LIBS_USER}}\nR_LIBS_USER=.rvenvlib\n{}\n",
                BLOCK_START, BLOCK_END
            ),
        )
        .unwrap();
        ensure_rvenv_files(root).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert_eq!(text, format!("FOO=bar\n{}", renviron_block()));
    }

    #[test]
    fn ensure_rvenv_files_fills_in_a_partial_shim() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::write(root.join(RPROJ_MANIFEST_FILE), "").unwrap();
        rvenv_init(root).unwrap();
        let meta = root.join(".rvenvlib/rvenv/Meta/package.rds");
        let gitignore = root.join(".rvenvlib/.gitignore");
        fs::remove_file(&meta).unwrap();
        fs::remove_file(&gitignore).unwrap();
        assert_eq!(
            missing_shim_files(&project_shim_library(root)),
            ["rvenv/Meta/package.rds", ".gitignore"]
        );
        ensure_rvenv_files(root).unwrap();
        assert!(meta.exists());
        assert!(gitignore.exists());
        assert!(missing_shim_files(&project_shim_library(root)).is_empty());
    }

    #[test]
    fn a_gitignore_is_never_a_conflict() {
        let tmp = tempfile::tempdir().unwrap();
        update_root_gitignore(tmp.path(), None).unwrap();
        assert!(existing_targets(tmp.path()).unwrap().is_empty());

        let path = tmp.path().join(".gitignore");
        fs::write(&path, "*.log\n").unwrap();
        assert!(existing_targets(tmp.path()).unwrap().is_empty());
    }

    #[test]
    fn find_project_root_walks_up() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        let deep = root.join("R/sub/sub");
        fs::create_dir_all(&deep).unwrap();
        fs::write(root.join(RPROJ_MANIFEST_FILE), "").unwrap();
        assert_eq!(find_project_root(&deep).as_deref(), Some(root.as_path()));
        assert_eq!(find_project_root(&root).as_deref(), Some(root.as_path()));
    }

    #[test]
    fn find_project_root_finds_the_lock_file_and_the_venv() {
        let tmp = tempfile::tempdir().unwrap();
        let lock = tmp.path().join("lock/sub");
        fs::create_dir_all(&lock).unwrap();
        fs::write(lock.parent().unwrap().join(RPROJ_LOCK_FILE), "").unwrap();
        assert_eq!(find_project_root(&lock).unwrap(), lock.parent().unwrap());

        let venv = tmp.path().join("venv/sub");
        fs::create_dir_all(venv.parent().unwrap().join(RVENV_DIR)).unwrap();
        fs::create_dir_all(&venv).unwrap();
        assert_eq!(find_project_root(&venv).unwrap(), venv.parent().unwrap());
    }

    #[test]
    fn find_project_root_gives_up_at_the_filesystem_root() {
        let tmp = tempfile::tempdir().unwrap();
        let deep = tmp.path().join("a/b/c");
        fs::create_dir_all(&deep).unwrap();
        assert_eq!(find_project_root(&deep), None);
    }

    /// A workspace root at `root` with the given `members` patterns, plus a
    /// manifest in each of `dirs`.
    fn workspace_tree(root: &Path, members: &[&str], dirs: &[&str]) -> Workspace {
        fs::create_dir_all(root).unwrap();
        fs::write(root.join(RPROJ_MANIFEST_FILE), "").unwrap();
        for dir in dirs {
            let dir = root.join(dir);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join(RPROJ_MANIFEST_FILE), "").unwrap();
        }
        Workspace {
            members: members.iter().map(|m| m.to_string()).collect(),
            ..Default::default()
        }
    }

    #[test]
    fn member_globs_match_one_path_component() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let ws = workspace_tree(root, &["packages/*"], &["packages/a", "packages/b/deep"]);
        assert_eq!(
            expand_workspace_members(root, &ws).unwrap(),
            vec![
                root.to_path_buf(),
                root.join("packages/a"),
                root.join("packages/b"),
            ]
        );
    }

    #[test]
    fn a_literal_member_pattern_needs_its_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let ws = workspace_tree(root, &["packages/a", "packages/nope"], &["packages/a"]);
        let err = expand_workspace_members(root, &ws).unwrap_err().to_string();
        assert!(err.contains("packages/nope"), "{}", err);
    }

    #[test]
    fn a_wildcard_member_pattern_may_match_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let ws = workspace_tree(root, &["packages/*"], &[]);
        assert_eq!(
            expand_workspace_members(root, &ws).unwrap(),
            vec![root.to_path_buf()]
        );
    }

    #[test]
    fn exclude_removes_a_matched_member() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let mut ws = workspace_tree(root, &["packages/*"], &["packages/a", "packages/old"]);
        ws.exclude = vec!["packages/old".to_string()];
        assert_eq!(
            expand_workspace_members(root, &ws).unwrap(),
            vec![root.to_path_buf(), root.join("packages/a")]
        );
    }

    #[test]
    fn a_member_pattern_reaching_outside_the_root_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("ws");
        let ws = workspace_tree(&root, &["../outside"], &[]);
        let err = expand_workspace_members(&root, &ws)
            .unwrap_err()
            .to_string();
        assert!(err.contains("outside the workspace root"), "{}", err);
    }

    #[test]
    fn the_tooling_directories_are_never_members() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let ws = workspace_tree(root, &["*"], &["a"]);
        fs::create_dir_all(root.join(RVENV_DIR).join("lib")).unwrap();
        fs::create_dir_all(root.join(RVENV_SHIM_DIR)).unwrap();
        assert_eq!(
            expand_workspace_members(root, &ws).unwrap(),
            vec![root.to_path_buf(), root.join("a")]
        );
    }

    #[test]
    fn a_member_without_a_manifest_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let ws = workspace_tree(root, &["packages/*"], &["packages/a"]);
        fs::create_dir_all(root.join("packages/b")).unwrap();
        let err = workspace_members(root, &ws).unwrap_err().to_string();
        assert!(err.contains("packages"), "{}", err);
        assert!(err.contains("b"), "{}", err);
        assert!(err.contains(RPROJ_MANIFEST_FILE), "{}", err);
    }

    /// Write a workspace root manifest that declares `members`.
    fn write_workspace_manifest(root: &Path, members: &[&str]) {
        let patterns = members
            .iter()
            .map(|m| format!("\"{}\"", m))
            .collect::<Vec<_>>()
            .join(", ");
        fs::create_dir_all(root).unwrap();
        fs::write(
            root.join(RPROJ_MANIFEST_FILE),
            format!(
                "[project]\nname = \"ws\"\nversion = \"1.0.0\"\n\n\
                 [workspace]\nmembers = [{}]\n",
                patterns
            ),
        )
        .unwrap();
    }

    #[test]
    fn find_workspace_root_walks_up_past_the_member_manifest() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_workspace_manifest(root, &["packages/*"]);
        let member = root.join("packages/a");
        let deep = member.join("R");
        fs::create_dir_all(&deep).unwrap();
        fs::write(member.join(RPROJ_MANIFEST_FILE), "").unwrap();

        // From the member, from below it, and from the root itself.
        assert_eq!(find_workspace_root(&member).unwrap().as_deref(), Some(root));
        assert_eq!(find_workspace_root(&deep).unwrap().as_deref(), Some(root));
        assert_eq!(find_workspace_root(root).unwrap().as_deref(), Some(root));
    }

    #[test]
    fn a_project_outside_every_member_pattern_is_not_in_the_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        write_workspace_manifest(root, &["packages/*"]);
        let other = root.join("elsewhere/proj");
        fs::create_dir_all(&other).unwrap();
        fs::write(other.join(RPROJ_MANIFEST_FILE), "").unwrap();
        assert_eq!(find_workspace_root(&other).unwrap(), None);
    }

    #[test]
    fn a_plain_project_has_no_workspace_root() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("proj");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(RPROJ_MANIFEST_FILE), "").unwrap();
        assert_eq!(find_workspace_root(&root).unwrap(), None);
    }

    #[test]
    fn the_nearest_workspace_wins() {
        let tmp = tempfile::tempdir().unwrap();
        let outer = tmp.path();
        write_workspace_manifest(outer, &["inner", "inner/packages/*"]);
        let inner = outer.join("inner");
        write_workspace_manifest(&inner, &["packages/*"]);
        let member = inner.join("packages/a");
        fs::create_dir_all(&member).unwrap();
        fs::write(member.join(RPROJ_MANIFEST_FILE), "").unwrap();
        assert_eq!(
            find_workspace_root(&member).unwrap().as_deref(),
            Some(inner.as_path())
        );
    }

    #[test]
    fn the_shim_package_is_a_loadable_installed_package() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("lib");
        write_shim_package(&lib).unwrap();
        let pkg = lib.join("rvenv");
        let entries = |dir: &Path| {
            let mut names: Vec<String> = fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        assert_eq!(
            entries(&pkg),
            ["DESCRIPTION", "LICENSE", "Meta", "NAMESPACE", "R"]
        );
        assert_eq!(entries(&pkg.join("R")), ["rvenv"]);
        assert_eq!(entries(&pkg.join("Meta")), ["package.rds"]);
        assert_eq!(entries(&lib), [".gitignore", "rvenv"]);
        assert!(fs::read_to_string(lib.join(".gitignore"))
            .unwrap()
            .contains("\n!*\n"));

        let desc = fs::read_to_string(pkg.join("DESCRIPTION")).unwrap();
        assert!(desc.contains("Package: rvenv\n"));
        // What lets a single committed copy load on every R, see
        // `write_shim_package()`. `library()` reads the same stamp out of
        // Meta/package.rds, which `cargo xtask gen-rvenv-shim --check` checks.
        assert!(desc.contains("\nBuilt: R 4.0.0;"));
        // The R code is the package source verbatim, not a lazy-load stub.
        assert!(fs::read_to_string(pkg.join("R/rvenv"))
            .unwrap()
            .contains(".onLoad <- function("));
    }

    #[test]
    fn writing_the_shim_twice_replaces_it() {
        let tmp = tempfile::tempdir().unwrap();
        let lib = tmp.path().join("lib");
        write_shim_package(&lib).unwrap();
        let stray = lib.join("rvenv/stray-file");
        fs::write(&stray, "x").unwrap();
        write_shim_package(&lib).unwrap();
        assert!(!stray.exists());
        assert!(lib.join("rvenv/DESCRIPTION").exists());
    }

    #[test]
    fn project_library_subdir_disambiguates_same_named_projects() {
        let tmp = tempfile::tempdir().unwrap();
        let a = tmp.path().join("a").join("myproj");
        let b = tmp.path().join("b").join("myproj");
        fs::create_dir_all(&a).unwrap();
        fs::create_dir_all(&b).unwrap();

        let sub_a = project_library_subdir(&a).unwrap();
        let sub_b = project_library_subdir(&b).unwrap();
        assert_ne!(sub_a, sub_b);
        assert!(sub_a.starts_with("myproj-"));
        assert!(sub_b.starts_with("myproj-"));

        // Stable across repeated calls for the same root.
        assert_eq!(sub_a, project_library_subdir(&a).unwrap());
    }

    #[test]
    fn link_library_compat_symlink_points_at_the_target() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("central").join("myproj-abcdef");
        fs::create_dir_all(&target).unwrap();
        fs::write(target.join("marker"), "x").unwrap();

        let link_path = tmp
            .path()
            .join("proj")
            .join(RVENV_DIR)
            .join(RVENV_LIB_SUBDIR);
        link_library_compat_symlink(&link_path, &target).unwrap();
        assert!(link_path.join("marker").exists());

        // Recreating it (e.g. a second sync, or after the root changed)
        // replaces the old link rather than erroring out or nesting.
        let other_target = tmp.path().join("central").join("myproj-123456");
        fs::create_dir_all(&other_target).unwrap();
        fs::write(other_target.join("other-marker"), "y").unwrap();
        link_library_compat_symlink(&link_path, &other_target).unwrap();
        assert!(link_path.join("other-marker").exists());
        assert!(!link_path.join("marker").exists());
    }

    #[test]
    fn rvenv_init_writes_the_tracked_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let written = rvenv_init(tmp.path()).unwrap();
        for path in &written {
            assert!(path.exists(), "{} was not written", path.display());
        }
        // Everything init_targets() promises, except the manifest, which
        // `rig proj init` writes itself.
        let mut expected = init_targets(tmp.path());
        expected.retain(|p| !p.ends_with(RPROJ_MANIFEST_FILE));
        expected.sort();
        let mut written = written;
        written.sort();
        assert_eq!(written, expected);
        assert!(tmp.path().join(".rvenvlib/rvenv/DESCRIPTION").exists());
        // The project library is `rig proj sync`'s to create.
        assert!(!project_library(tmp.path()).unwrap().exists());
    }

    // ------------------------------------------------------------- sync --

    /// The scripts use `@` themselves (`"$@"`, `@echo off`), so look for the
    /// template's placeholders by name rather than for a stray `@`.
    #[test]
    fn r_home_of_finds_the_r_home_of_an_installation() {
        let tmp = tempfile::tempdir().unwrap();
        let header = |home: &Path| {
            let inc = home.join("include");
            fs::create_dir_all(&inc).unwrap();
            fs::write(inc.join("Rversion.h"), "").unwrap();
        };

        // Linux: `<root>/<version>/bin/R`, R home in `lib/R`.
        let linux = tmp.path().join("linux").join("4.6.1");
        header(&linux.join("lib").join("R"));
        assert_eq!(
            r_home_of(&linux.join("bin").join("R")),
            linux.join("lib").join("R")
        );
        assert_eq!(
            r_home_of(&linux.join("bin").join("Rscript")),
            linux.join("lib").join("R")
        );

        // macOS: `bin/R` right in the R home.
        let macos = tmp.path().join("macos").join("4.6-arm64");
        header(&macos);
        assert_eq!(r_home_of(&macos.join("bin").join("R")), macos);
    }

    #[test]
    fn r_home_of_guesses_for_a_missing_installation() {
        let base = Path::new("/no/such/R/4.6");
        let expected = if cfg!(target_os = "linux") {
            base.join("lib").join("R")
        } else {
            base.to_path_buf()
        };
        assert_eq!(r_home_of(&base.join("bin").join("R")), expected);
    }

    fn assert_no_placeholders(body: &str, file: &str) {
        for placeholder in [
            "@RVENV@",
            "@RVENV_NAME@",
            "@R_BINARY@",
            "@R_HOME@",
            "@RVENV_EXPORTS@",
        ] {
            assert!(
                !body.contains(placeholder),
                "{} is still in {}",
                placeholder,
                file
            );
        }
    }

    fn test_cfg() -> RvenvCfg {
        RvenvCfg {
            r_version: "4.6-arm64".to_string(),
            r_minor: "4.6".to_string(),
            r_binary: PathBuf::from("/opt/R/4.6/bin/R"),
            platform: "macos-arm64".to_string(),
            r_arch: "arm64".to_string(),
            rig_version: "0.10.0".to_string(),
            tools_lib: PathBuf::from("/Users/x/Library/R/arm64/4.6/library/__tools"),
        }
    }

    #[test]
    fn rvenv_cfg_roundtrips() {
        let cfg = test_cfg();
        assert_eq!(RvenvCfg::parse(&cfg.body()).unwrap(), cfg);
    }

    #[test]
    fn rvenv_cfg_needs_every_field() {
        assert!(RvenvCfg::parse("r-version = 4.6\n").is_err());
        // An unknown key is not an error: an older rig has to be able to read
        // what a newer one wrote.
        let mut text = test_cfg().body();
        text.push_str("something-new = 1\n");
        assert_eq!(RvenvCfg::parse(&text).unwrap(), test_cfg());
        // but a line that is not a comment and not a key = value is
        assert!(RvenvCfg::parse("r-version\n").is_err());
    }

    #[test]
    fn read_rvenv_cfg_is_none_before_the_first_sync() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(read_rvenv_cfg(tmp.path()).unwrap().is_none());
    }

    #[test]
    fn rvenv_sync_writes_the_machine_specific_layout() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let written = rvenv_sync(root, &test_cfg(), &default_repos(), None).unwrap();
        for path in &written {
            assert!(path.exists(), "{} was not written", path.display());
        }

        let wrappers: Vec<&str> = if cfg!(windows) {
            vec!["R.exe", "R.shim", "Rscript.exe", "Rscript.shim"]
        } else {
            vec!["R", "Rscript"]
        };
        let mut expected: Vec<PathBuf> = vec![
            project_venv(root).join(RVENV_CFG_FILE),
            project_venv(root).join(RVENV_ONLOAD_FILE),
            project_etc(root).join(RVENV_REPOS_FILE),
        ];
        expected.extend(wrappers.iter().map(|f| project_bin(root).join(f)));
        expected.extend(
            ACTIVATE_TEMPLATES
                .iter()
                .map(|(f, _)| project_bin(root).join(f)),
        );
        let mut written = written;
        written.sort();
        expected.sort();
        assert_eq!(written, expected);

        assert_eq!(read_rvenv_cfg(root).unwrap(), Some(test_cfg()));
    }

    #[test]
    fn rvenv_sync_is_idempotent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let written = rvenv_sync(root, &test_cfg(), &default_repos(), None).unwrap();
        let before: Vec<Vec<u8>> = written.iter().map(|p| fs::read(p).unwrap()).collect();
        rvenv_sync(root, &test_cfg(), &default_repos(), None).unwrap();
        let after: Vec<Vec<u8>> = written.iter().map(|p| fs::read(p).unwrap()).collect();
        assert_eq!(before, after);
    }

    #[test]
    fn rvenv_sync_reports_nothing_written_when_nothing_changed() {
        // `rig proj sync` prints "Updated the project environment" for every
        // path `rvenv_sync` reports back, so a second, no-op sync must come
        // back empty -- otherwise the message fires on every run.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let first = rvenv_sync(root, &test_cfg(), &default_repos(), None).unwrap();
        assert!(!first.is_empty());
        let second = rvenv_sync(root, &test_cfg(), &default_repos(), None).unwrap();
        assert!(second.is_empty());
    }

    #[cfg(not(windows))]
    #[test]
    fn the_wrapper_sets_the_environment_and_execs_the_real_r() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cfg = test_cfg();
        rvenv_sync(root, &cfg, &default_repos(), None).unwrap();

        for (file, binary) in [
            ("R", "/opt/R/4.6/bin/R"),
            ("Rscript", "/opt/R/4.6/bin/Rscript"),
        ] {
            let path = project_bin(root).join(file);
            let body = fs::read_to_string(&path).unwrap();
            // Absolute path, so that the wrapper pins the R version, and
            // "$@" so that `R CMD INSTALL` and friends pass through.
            assert!(
                body.contains(&format!("exec \"{}\" \"$@\"", binary)),
                "{}",
                body
            );
            // The environment comes from `rvenv_env_vars`, relative to
            // $RVENV, which the wrapper works out from its own location.
            assert!(body.contains("RVENV=$(cd \"$RVENV/..\" && pwd)"));
            // Positron reads the first `R_HOME_DIR=` line of a `bin/R`
            // script to find the R installation.
            let r_home_line = body
                .lines()
                .find(|l| l.starts_with("R_HOME_DIR="))
                .expect("the wrapper has an R_HOME_DIR line");
            assert_eq!(
                r_home_line,
                format!("R_HOME_DIR=\"{}\"", r_home_of(&cfg.r_binary).display())
            );
            // Exporting it would hand it to R, which sets its own.
            assert!(!body.contains("export R_HOME"));
            for (name, value) in rvenv_env_vars(Path::new("$RVENV")) {
                if name == "RVENV" {
                    continue;
                }
                assert!(
                    body.contains(&format!("export {}=\"{}\"", name, value)),
                    "{} is not exported by {}",
                    name,
                    file
                );
            }
            assert_no_placeholders(&body, file);

            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert!(mode & 0o111 != 0, "{} is not executable ({:o})", file, mode);
        }
    }

    #[test]
    fn every_activation_script_sets_the_same_variables() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        rvenv_sync(root, &test_cfg(), &default_repos(), None).unwrap();
        for (file, _) in ACTIVATE_TEMPLATES {
            if *file == "deactivate.bat" {
                continue;
            }
            let body = fs::read_to_string(project_bin(root).join(file)).unwrap();
            for (name, _) in rvenv_env_vars(Path::new("/x")) {
                assert!(
                    body.contains(name.as_str()),
                    "{} does not set {}",
                    file,
                    name
                );
            }
            // The project path is baked in: a sourced script cannot find its
            // own location portably.
            assert!(body.contains(&r_path(&project_venv(root)).display().to_string()));
            assert_no_placeholders(&body, file);
        }
    }

    /// The repositories of a lock file solved with the default repositories,
    /// as `rig proj lock` writes them.
    fn default_repos() -> Vec<LockRepository> {
        crate::proj_repos::ProjRepos::default().lock_repositories()
    }

    /// A lock file repository at `url`.
    fn repo_at(name: &str, url: &str) -> LockRepository {
        LockRepository {
            name: name.to_string(),
            url: Some(url.to_string()),
            ..Default::default()
        }
    }

    /// A built-in lock file repository, `cran` or `bioc`.
    fn builtin(name: &str) -> LockRepository {
        LockRepository {
            name: name.to_string(),
            ..Default::default()
        }
    }

    /// The data rows of a written repositories file, as
    /// `(name, menu name, url)`. The first two lines are the comment and the
    /// header.
    fn written_repositories(root: &Path) -> Vec<(String, String, String)> {
        fs::read_to_string(project_etc(root).join(RVENV_REPOS_FILE))
            .unwrap()
            .lines()
            .skip(2)
            .map(|line| {
                // Fields with a space in them are quoted in the file, as
                // base R's own `repositories` is.
                let f: Vec<String> = line
                    .split('\t')
                    .map(|v| v.trim_matches('"').to_string())
                    .collect();
                (f[0].clone(), f[1].clone(), f[2].clone())
            })
            .collect()
    }

    /// A [`RvenvCfg`] for another P3M target.
    fn test_cfg_for(platform: &str) -> RvenvCfg {
        RvenvCfg {
            platform: platform.to_string(),
            ..test_cfg()
        }
    }

    #[test]
    fn the_default_repository_is_the_targets_ppm() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        rvenv_sync(root, &test_cfg(), &default_repos(), None).unwrap();
        assert_eq!(
            written_repositories(root),
            vec![(
                "CRAN".to_string(),
                PPM_MENU_NAME.to_string(),
                format!("{}/cran/latest", ppm_url())
            )]
        );
    }

    #[test]
    fn a_cran_and_bioc_mirror_replace_ppm() {
        use crate::repos::detect::RepoType;
        let repos = vec![
            LockRepository {
                repo_type: Some(RepoType::Bioc),
                ..repo_at("bioc", "https://bioc.example.com/")
            },
            LockRepository {
                repo_type: Some(RepoType::Cran),
                ..repo_at("cran", "https://cran.example.com")
            },
        ];
        let c = repositories_contents("jammy-x86_64", &repos, Some("3.22"));
        let rows: Vec<(&str, &str)> = c
            .data
            .iter()
            .map(|e| (e.name.as_str(), e.url.as_str()))
            .collect();
        assert_eq!(
            rows,
            vec![
                ("CRAN", "https://cran.example.com"),
                ("BioCsoft", "https://bioc.example.com/packages/3.22/bioc"),
                (
                    "BioCann",
                    "https://bioc.example.com/packages/3.22/data/annotation"
                ),
                (
                    "BioCexp",
                    "https://bioc.example.com/packages/3.22/data/experiment"
                ),
                (
                    "BioCworkflows",
                    "https://bioc.example.com/packages/3.22/workflows"
                ),
                ("BioCbooks", "https://bioc.example.com/packages/3.22/books"),
            ]
        );
    }

    #[test]
    fn a_linux_target_gets_its_own_binary_url() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        rvenv_sync(root, &test_cfg_for("jammy-x86_64"), &default_repos(), None).unwrap();
        assert_eq!(
            written_repositories(root)[0].2,
            format!("{}/cran/__linux__/jammy/latest", ppm_url())
        );
    }

    #[test]
    fn a_source_only_target_falls_back_to_cran() {
        // A source-only lock file records the machine's architecture, not a
        // P3M target, so there are no binaries to install from.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        rvenv_sync(root, &test_cfg_for("x86_64"), &default_repos(), None).unwrap();
        assert_eq!(
            written_repositories(root),
            vec![(
                "CRAN".to_string(),
                "CRAN".to_string(),
                RVENV_DEFAULT_REPO_URL.to_string()
            )]
        );
    }

    #[test]
    fn ppm_urls_for_canonical_platforms() {
        let latest = format!("{}/cran/latest", ppm_url());
        assert_eq!(ppm_repo_url("aarch64-apple-darwin"), Some(latest.clone()));
        assert_eq!(ppm_repo_url("x86_64-w64-mingw32"), Some(latest));
        for generic in [
            "x86_64-unknown-linux-gnu-manylinux_2_28",
            "x86_64-unknown-linux-gnu",
        ] {
            assert_eq!(
                ppm_repo_url(generic),
                Some(format!("{}/cran/__linux__/{}/latest", ppm_url(), MANYLINUX))
            );
        }
        assert_eq!(
            ppm_repo_url("jammy-x86_64"),
            Some(format!("{}/cran/__linux__/jammy/latest", ppm_url()))
        );
        assert_eq!(ppm_repo_url("source"), None);
    }

    #[test]
    fn the_project_repositories_follow_ppm() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let repos = vec![
            repo_at("internal", "https://example.com/internal"),
            repo_at("extra", "https://example.com/extra"),
            builtin("bioc"),
            builtin("cran"),
        ];
        rvenv_sync(root, &test_cfg(), &repos, None).unwrap();
        // `rig proj sync` installs P3M binaries, so an `install.packages()`
        // in the environment installs from P3M as well. The project's own
        // repositories keep their names and follow it.
        assert_eq!(
            written_repositories(root),
            vec![
                (
                    "CRAN".to_string(),
                    PPM_MENU_NAME.to_string(),
                    format!("{}/cran/latest", ppm_url())
                ),
                (
                    "internal".to_string(),
                    "internal".to_string(),
                    "https://example.com/internal".to_string()
                ),
                (
                    "extra".to_string(),
                    "extra".to_string(),
                    "https://example.com/extra".to_string()
                ),
            ]
        );
    }

    #[test]
    fn private_instance_repositories_are_used_for_cran_and_bioc() {
        use crate::repos::detect::RepoType;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let typed = |name: &str, url: &str, t: RepoType| LockRepository {
            repo_type: Some(t),
            ..repo_at(name, url)
        };
        let repos = vec![
            typed(
                "bioc",
                "https://ppm.acme.com/bioconductor/latest",
                RepoType::PpmBioc,
            ),
            typed(
                "cran",
                "https://ppm.acme.com/all/latest",
                RepoType::PpmOther,
            ),
        ];
        rvenv_sync(root, &test_cfg_for("jammy-x86_64"), &repos, Some("3.23")).unwrap();
        let written = written_repositories(root);
        assert_eq!(
            written[0].2,
            "https://ppm.acme.com/all/__linux__/jammy/latest"
        );
        assert_eq!(
            written[1].2,
            "https://ppm.acme.com/bioconductor/__linux__/jammy/latest/packages/3.23/bioc"
        );
        assert_eq!(written[0].1, INSTANCE_MENU_NAME);
    }

    #[test]
    fn curated_repositories_are_at_the_locked_transaction() {
        use crate::repos::detect::RepoType;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let curated = |name: &str, url: &str, t: i64| LockRepository {
            repo_type: Some(RepoType::PpmCuratedCranExternal),
            transaction: Some(t),
            snapshot_url: Some(format!("{}/{}", url.strip_suffix("/latest").unwrap(), t)),
            ..repo_at(name, url)
        };
        // The built-in `cran` entry of a private instance, at its binary
        // URL, and a project repository.
        let repos = vec![
            curated("cran", "https://ppm.acme.com/curated/latest", 63),
            curated("cc", "https://ppm.acme.com/cc/latest", 70),
        ];
        rvenv_sync(root, &test_cfg_for("jammy-x86_64"), &repos, None).unwrap();
        let written = written_repositories(root);
        assert_eq!(
            written[0].2,
            "https://ppm.acme.com/curated/__linux__/jammy/63"
        );
        assert_eq!(written[1].2, "https://ppm.acme.com/cc/70");
    }

    #[test]
    fn ppm_urls_lose_their_snapshot() {
        for url in [
            "https://ppm.acme.com/cb",
            "https://ppm.acme.com/cb/latest",
            "https://ppm.acme.com/cb/25/",
            "https://ppm.acme.com/cb/__linux__/jammy/latest",
            "https://ppm.acme.com/cb/2026-12-11+NeSUXTUR",
        ] {
            assert_eq!(
                strip_ppm_snapshot(url),
                "https://ppm.acme.com/cb",
                "{}",
                url
            );
        }
    }

    #[test]
    fn curated_bioc_repositories_are_at_the_locked_transaction() {
        use crate::repos::detect::RepoType;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let repos = vec![
            builtin("cran"),
            LockRepository {
                repo_type: Some(RepoType::PpmCuratedBiocExternal),
                transaction: Some(25),
                snapshot_url: Some("https://ppm.acme.com/cb/25".to_string()),
                ..repo_at("cb", "https://ppm.acme.com/cb/latest")
            },
            // A pinned snapshot in the URL, without a transaction.
            LockRepository {
                repo_type: Some(RepoType::PpmCuratedBiocExternal),
                ..repo_at("pinned", "https://ppm.acme.com/pinned/2026-12-11+NeSUXTUR")
            },
        ];
        rvenv_sync(root, &test_cfg(), &repos, Some("3.23")).unwrap();
        let written = written_repositories(root);
        let url = |name: &str| {
            written
                .iter()
                .find(|w| w.0 == name)
                .map(|w| w.2.clone())
                .unwrap()
        };
        assert_eq!(
            url("cb-BioCsoft"),
            "https://ppm.acme.com/cb/25/packages/3.23/bioc"
        );
        assert_eq!(
            url("pinned-BioCsoft"),
            "https://ppm.acme.com/pinned/2026-12-11+NeSUXTUR/packages/3.23/bioc"
        );
    }

    #[test]
    fn a_private_bioc_repository_has_the_bioc_subrepositories() {
        use crate::repos::detect::RepoType;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let repos = vec![
            builtin("cran"),
            LockRepository {
                repo_type: Some(RepoType::PpmBioc),
                ..repo_at("curated-bioc", "https://ppm.acme.com/curated-bioc/latest")
            },
        ];
        rvenv_sync(root, &test_cfg(), &repos, Some("3.23")).unwrap();
        let written = written_repositories(root);
        assert_eq!(written.len(), 6);
        assert_eq!(written[1].0, "curated-bioc-BioCsoft");
        assert_eq!(
            written[1].2,
            "https://ppm.acme.com/curated-bioc/latest/packages/3.23/bioc"
        );
    }

    #[test]
    fn bioc_repositories_can_come_before_the_project_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let repos = vec![
            builtin("bioc"),
            repo_at("internal", "https://example.com/internal"),
            builtin("cran"),
        ];
        rvenv_sync(root, &test_cfg_for("jammy-x86_64"), &repos, Some("3.23")).unwrap();
        let names: Vec<String> = written_repositories(root)
            .into_iter()
            .map(|(name, _, _)| name)
            .collect();
        assert_eq!(
            names,
            vec![
                "CRAN",
                "BioCsoft",
                "BioCann",
                "BioCexp",
                "BioCworkflows",
                "BioCbooks",
                "internal"
            ]
        );
        let soft = &written_repositories(root)[1].2;
        assert!(
            soft.ends_with("/bioconductor/__linux__/jammy/latest/packages/3.23/bioc"),
            "{}",
            soft
        );
    }

    #[test]
    fn bioc_repositories_go_where_the_bioc_entry_is() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        // As `rig proj lock` writes them for a manifest that only lists
        // `internal`: the built-in repositories come after it.
        let repos = vec![
            repo_at("internal", "https://example.com/internal"),
            builtin("bioc"),
            builtin("cran"),
        ];
        rvenv_sync(root, &test_cfg_for("macos-arm64"), &repos, Some("3.23")).unwrap();
        let written = written_repositories(root);
        let names: Vec<&str> = written.iter().map(|(name, _, _)| name.as_str()).collect();
        assert_eq!(names[..3], ["CRAN", "internal", "BioCsoft"]);
        assert!(written[2]
            .2
            .ends_with("/bioconductor/latest/packages/3.23/bioc"));

        // Without a Bioconductor release, the entry writes nothing.
        rvenv_sync(root, &test_cfg_for("macos-arm64"), &repos, None).unwrap();
        assert_eq!(written_repositories(root).len(), 2);
    }

    #[test]
    fn no_cran_entry_drops_ppm() {
        // The lock file only lists the repositories that are on, so CRAN is
        // off if it has no `cran` entry.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let repos = vec![
            repo_at("internal", "https://example.com/internal"),
            builtin("bioc"),
        ];
        rvenv_sync(root, &test_cfg_for("macos-arm64"), &repos, None).unwrap();
        let written = written_repositories(root);
        assert_eq!(written.len(), 1);
        assert_eq!(written[0].0, "CRAN");
        assert_eq!(written[0].2, "https://example.com/internal");

        // Only Bioconductor, CRAN is off: no CRAN entry at all.
        let repos = vec![builtin("bioc")];
        rvenv_sync(root, &test_cfg_for("macos-arm64"), &repos, Some("3.23")).unwrap();
        let written = written_repositories(root);
        assert!(written.iter().all(|(name, _, _)| name != "CRAN"));
        assert!(!written.is_empty());
    }

    #[test]
    fn the_first_repository_is_written_as_cran_without_ppm() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let repos = vec![
            repo_at("internal", "https://example.com/internal"),
            repo_at("extra", "https://example.com/extra"),
            builtin("bioc"),
            builtin("cran"),
        ];
        rvenv_sync(root, &test_cfg_for("x86_64"), &repos, None).unwrap();
        // Without a P3M entry the first project repository is called CRAN in
        // the file, whatever the manifest calls it: R replaces its own
        // `@CRAN@` placeholder with an entry of that name only, and a
        // leftover placeholder breaks `install.packages()`. Its own name
        // survives as the menu name.
        assert_eq!(
            written_repositories(root),
            vec![
                (
                    "CRAN".to_string(),
                    "internal".to_string(),
                    "https://example.com/internal".to_string()
                ),
                (
                    "extra".to_string(),
                    "extra".to_string(),
                    "https://example.com/extra".to_string()
                ),
            ]
        );
    }

    #[test]
    fn a_cran_entry_with_a_url_does_not_duplicate_the_name() {
        // The `cran` entry with the URL of a CRAN mirror is the main
        // repository, instead of P3M, and it is there only once.
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let repos = vec![
            repo_at("CRAN", "https://cran.r-project.org"),
            builtin("bioc"),
        ];
        rvenv_sync(root, &test_cfg(), &repos, None).unwrap();
        assert_eq!(
            written_repositories(root),
            vec![(
                "CRAN".to_string(),
                "CRAN".to_string(),
                "https://cran.r-project.org".to_string()
            )]
        );
    }

    #[test]
    fn the_environment_is_not_the_users_library() {
        // The three things that keep an active session out of the user's own
        // library, all of which have to survive `--vanilla`.
        let vars: std::collections::HashMap<String, String> =
            rvenv_env_vars(Path::new("/p/.rvenv")).into_iter().collect();
        assert_eq!(vars["RVENV"], "/p/.rvenv");
        assert_eq!(vars["R_LIBS_USER"], "/p/.rvenv/lib");
        // Empty, so that the project library stays .libPaths()[1].
        assert_eq!(vars["R_LIBS"], "");
        // Not empty: an empty R_LIBS_SITE does not disable the site library
        // on every R version.
        assert_eq!(vars["R_LIBS_SITE"], RVENV_NO_SITE);
        assert_eq!(vars["R_REPOSITORIES"], "/p/.rvenv/etc/repositories");
    }

    #[cfg(windows)]
    #[test]
    fn the_environment_uses_forward_slashes() {
        let vars = rvenv_env_vars(Path::new(r"C:\p\x/.rvenv"));
        let vars: std::collections::HashMap<String, String> = vars.into_iter().collect();
        assert_eq!(vars["RVENV"], "C:/p/x/.rvenv");
        assert_eq!(vars["R_LIBS_USER"], "C:/p/x/.rvenv/lib");
        assert_eq!(vars["R_REPOSITORIES"], "C:/p/x/.rvenv/etc/repositories");
    }
}
