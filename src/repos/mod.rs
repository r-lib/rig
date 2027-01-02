use std::env;
use std::error::Error;
use std::sync::OnceLock;

use clap::ArgMatches;

use crate::common::{check_installed, sc_get_default_or_fail};
use crate::escalate::escalate;
use crate::hardcoded::*;
use log::debug;

#[cfg(target_os = "macos")]
use crate::macos::*;

#[cfg(target_os = "windows")]
use crate::windows::*;

#[cfg(target_os = "linux")]
use crate::linux::*;

mod config;
pub use config::{get_custom_repos, get_repos_config, repo_metadata_urls, RepoEntry, Repository};
pub(crate) mod configured;
pub(crate) use configured::{configured_repos, resolve_bioc_vars};
pub(crate) mod interpret_repos_args;
mod repos_add;
use repos_add::sc_repos_add;
pub mod detect;
pub mod instance;
pub mod ppm_git;
pub mod protocol;
pub mod r_universe;
pub mod repo_types;
mod repos_enable;
use repos_enable::{sc_repos_disable, sc_repos_enable};
mod repos_rm;
use repos_rm::sc_repos_rm;
pub mod state;
pub use interpret_repos_args::{interpret_pkg_repos_args, interpret_repos_args, PkgReposArgs};
mod repos_available;
use repos_available::sc_repos_available;
mod repos_list;
use repos_list::sc_repos_list;
mod repos_status;
use repos_status::sc_repos_status;
pub mod allpackages_embed;
pub mod blocks;
pub mod cranlike_metadata;
pub mod curated;
pub mod feed;
pub mod format_version;
pub mod mixed;
pub mod offline;
pub mod policy;
pub mod vulns;
pub use cranlike_metadata::DbSourcePackageLoader;
pub mod binaries;
mod setup;
use binaries::{PpmBiocVersion, PpmStatus};
pub use setup::repos_setup;
pub(crate) use setup::repos_with_setup;

pub fn sc_repos(args: &ArgMatches, mainargs: &ArgMatches) -> Result<(), Box<dyn Error>> {
    match args.subcommand() {
        Some(("add", s)) => sc_repos_add(s, args, mainargs),
        Some(("available", s)) => sc_repos_available(s, args, mainargs),
        Some(("disable", s)) => sc_repos_disable(s, args, mainargs),
        Some(("enable", s)) => sc_repos_enable(s, args, mainargs),
        Some(("list", s)) => sc_repos_list(s, args, mainargs),
        Some(("rm", s)) => sc_repos_rm(s, args, mainargs),
        Some(("setup", s)) => sc_repos_setup(s, args, mainargs),
        Some(("status", s)) => sc_repos_status(s, args, mainargs),
        _ => Ok(()), // unreachable
    }
}

/// The Bioconductor mirror: `R_BIOC_MIRROR` if set, like R itself, else
/// <https://bioconductor.org>. Without a trailing `/`.
pub fn bioc_mirror() -> String {
    env::var("R_BIOC_MIRROR")
        .map(|m| m.trim_end_matches('/').to_string())
        .unwrap_or_else(|_| "https://bioconductor.org".to_string())
}

pub fn r_version_to_bioc_version(rver: &str) -> Result<String, Box<dyn Error>> {
    match env::var("R_BIOC_VERSION") {
        Ok(biocver) => Ok(biocver),
        Err(_) => match bioc_version_for_r_minor(rver, &today()) {
            Some(biocver) => Ok(biocver),
            None => {
                bail!(
                    "Cannot determine Bioconductor version for R version {}, \n\
                    set R_BIOC_VERSION environment variable to override.",
                    rver
                );
            }
        },
    }
}

/// The Bioconductor version to use with R version `rver`: `R_BIOC_VERSION`
/// if set, else `pinned` (the manifest's choice), else the release for
/// the R version, see [`bioc_version_for_r_minor`]. `cutoff` is the
/// `--exclude-newer` day, `YYYY-MM-DD`, it defaults to today. `None` if R
/// version has no Bioconductor release.
pub fn bioc_version_for(rver: &str, pinned: Option<&str>, cutoff: Option<&str>) -> Option<String> {
    if let Ok(biocver) = env::var("R_BIOC_VERSION") {
        return Some(biocver);
    }
    if let Some(biocver) = pinned {
        return Some(biocver.to_string());
    }
    let date = cutoff.map(|c| c.to_string()).unwrap_or_else(today);
    bioc_version_for_r_minor(rver, &date)
}

/// The Bioconductor release for the minor version of `rver`, as of `date`
/// (`YYYY-MM-DD`), see [`pick_bioc_version`]. Uses the hard-coded mapping if
/// that is complete for the R version, and otherwise also the releases that
/// Posit Package Manager knows about, see [`current_bioc_versions`].
fn bioc_version_for_r_minor(rver: &str, date: &str) -> Option<String> {
    let minor = r_minor(rver)?;
    if bioc_mapping_is_complete(&HC_BIOC_VERSIONS, &minor) {
        pick_bioc_version(&HC_BIOC_VERSIONS, &minor, date)
    } else {
        pick_bioc_version(current_bioc_versions(), &minor, date)
    }
}

/// The Bioconductor release of R minor version `minor` in `versions`, as of
/// `date`. The date only chooses between the releases of the same R minor
/// version: the newest one released by `date`, or the oldest one, if none of
/// them is. It never picks the release of another R minor version.
fn pick_bioc_version(versions: &[BiocVersionMapping], minor: &str, date: &str) -> Option<String> {
    let releases: Vec<&BiocVersionMapping> =
        versions.iter().filter(|m| m.r_version == minor).collect();
    let released = releases
        .iter()
        .rev()
        .find(|m| m.release_date.as_deref().is_some_and(|d| d <= date));
    released
        .or(releases.first())
        .map(|m| m.bioc_version.clone())
}

/// Whether `versions` has every Bioconductor release of R minor version
/// `minor`, so there is no need to ask Posit Package Manager: an R minor
/// version has two releases, and no new ones once the next R minor version
/// has one.
fn bioc_mapping_is_complete(versions: &[BiocVersionMapping], minor: &str) -> bool {
    let released = versions
        .iter()
        .filter(|m| m.r_version == minor && m.release_date.is_some())
        .count();
    let newest = versions.last().and_then(|m| version_key(&m.r_version));
    released >= 2 || version_key(minor) < newest
}

/// The newest Bioconductor release, as of today. For commands that have no
/// R version to go by. Do not call it from async code, it may download the
/// status of Posit Package Manager.
pub fn latest_bioc_release() -> Option<String> {
    let date = today();
    current_bioc_versions()
        .iter()
        .rev()
        .find(|m| {
            m.release_date
                .as_deref()
                .is_some_and(|d| d <= date.as_str())
        })
        .map(|m| m.bioc_version.clone())
}

/// The hard-coded Bioconductor releases, updated from the status document of
/// Posit Package Manager, so rig knows about the releases that are newer than
/// rig itself. Only the hard-coded ones if the status is not available. The
/// status is looked up once per process.
fn current_bioc_versions() -> &'static [BiocVersionMapping] {
    static VERSIONS: OnceLock<Vec<BiocVersionMapping>> = OnceLock::new();
    VERSIONS.get_or_init(|| {
        let status = PpmStatus::load(None).or_else(|e| {
            debug!("Cannot update the status of Posit Package Manager: {}", e);
            PpmStatus::load_cached()
        });
        match status {
            Ok(status) => merge_bioc_versions(&HC_BIOC_VERSIONS, &status.bioc_versions),
            Err(e) => {
                debug!("Using the built-in Bioconductor versions: {}", e);
                HC_BIOC_VERSIONS.clone()
            }
        }
    })
}

/// Add the releases in `ppm` to `known`, oldest first. The release dates in
/// `known` are kept.
///
/// Posit Package Manager does not have the release dates, but it freezes the
/// CRAN snapshot of a Bioconductor release when the next one comes out. So
/// the release date is the `cran_snapshot` of the previous release. If that
/// is not a date (i.e. `latest`), then the release is still in development.
fn merge_bioc_versions(
    known: &[BiocVersionMapping],
    ppm: &[PpmBiocVersion],
) -> Vec<BiocVersionMapping> {
    let mut ppm: Vec<&PpmBiocVersion> = ppm
        .iter()
        .filter(|v| version_key(&v.bioc_version).is_some() && version_key(&v.r_version).is_some())
        .collect();
    ppm.sort_by_key(|v| version_key(&v.bioc_version));

    let mut merged = known.to_vec();
    for (i, v) in ppm.iter().enumerate() {
        let release_date = i
            .checked_sub(1)
            .map(|prev| ppm[prev].cran_snapshot.clone())
            .filter(|d| d.parse::<jiff::civil::Date>().is_ok());
        match merged.iter_mut().find(|m| m.bioc_version == v.bioc_version) {
            Some(m) => m.release_date = m.release_date.take().or(release_date),
            None => merged.push(BiocVersionMapping {
                r_version: v.r_version.clone(),
                bioc_version: v.bioc_version.clone(),
                release_date,
            }),
        }
    }
    merged.sort_by_key(|m| version_key(&m.bioc_version));
    merged
}

/// A `major.minor` version as numbers, to compare them.
fn version_key(version: &str) -> Option<(u32, u32)> {
    let (major, minor) = version.split_once('.')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// `major.minor` of an R version, also of an installed R name like
/// `4.5-arm64`.
fn r_minor(rver: &str) -> Option<String> {
    lazy_static::lazy_static! {
        static ref MINOR: regex::Regex = regex::Regex::new(r"^(\d+)\.(\d+)").unwrap();
    }
    let caps = MINOR.captures(rver)?;
    Some(format!("{}.{}", &caps[1], &caps[2]))
}

fn today() -> String {
    jiff::Zoned::now().date().to_string()
}

/// The repository names given on the command line, as given, without
/// duplicates. They are matched case insensitively, the way `--with-repos`
/// matches them.
fn repo_names_arg(args: &ArgMatches) -> Vec<String> {
    let mut names: Vec<String> = vec![];
    for name in args.get_many::<String>("name").into_iter().flatten() {
        let name = name.trim().to_string();
        if !name.is_empty() && !names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
            names.push(name);
        }
    }
    names
}

/// The R installations a command applies to: `--all-versions`, the
/// `--r-version` options, or the default installation.
fn target_versions(args: &ArgMatches) -> Result<Vec<String>, Box<dyn Error>> {
    if args.get_flag("all-versions") {
        return sc_get_list();
    }
    match args.get_many::<String>("r-version") {
        Some(vers) => {
            let mut result: Vec<String> = vec![];
            for ver in vers {
                let ver = check_installed(ver)?;
                if !result.contains(&ver) {
                    result.push(ver);
                }
            }
            Ok(result)
        }
        None => Ok(vec![sc_get_default_or_fail()?]),
    }
}

/// Ask for administrator rights if the R installations `vers` have files
/// that [`repos_setup`] needs to update, but the current user cannot write.
/// This is typical for admin mode installations on Linux and Windows. On
/// macOS admin users can usually update them without `sudo`.
///
/// In user mode rig never asks for administrator rights, so it fails
/// instead, and lists the files the user needs to fix.
fn escalate_if_needed(vers: &[String], task: &str) -> Result<(), Box<dyn Error>> {
    let unwritable = setup::repos_setup_unwritable(vers)?;
    if unwritable.is_empty() {
        return Ok(());
    }
    for path in unwritable.iter() {
        debug!("Cannot write {}", path.display());
    }
    if crate::utils::get_mode()? == crate::utils::Mode::User {
        let paths: Vec<String> = unwritable
            .iter()
            .map(|p| format!("  {}", p.display()))
            .collect();
        bail!(
            "Cannot finish {}, rig cannot write these files or directories:\n{}\n\
             rig does not use sudo in user mode, fix their permissions and try again.",
            task,
            paths.join("\n")
        );
    }
    escalate(task)?;
    Ok(())
}

fn sc_repos_setup(
    args: &ArgMatches,
    _libargs: &ArgMatches,
    _mainargs: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    let vers: Vec<String> = if args.contains_id("r-version") {
        vec![args.get_one::<String>("r-version").unwrap().to_string()]
    } else {
        sc_get_list()?
    };

    let setup = interpret_repos_args(args, false);
    escalate_if_needed(&vers, "setting up package repositories")?;
    repos_setup(Some(vers), setup)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bioc_version_is_the_newest_release_of_the_r_minor() {
        assert_eq!(
            bioc_version_for_r_minor("4.5.1", "2026-01-01").as_deref(),
            Some("3.22")
        );
        assert_eq!(
            bioc_version_for_r_minor("4.4", "2026-01-01").as_deref(),
            Some("3.20")
        );
    }

    #[test]
    fn unreleased_bioc_versions_are_skipped() {
        // 3.24 maps to R 4.6 too, but it was released on 2026-11-25.
        assert_eq!(
            bioc_version_for_r_minor("4.6.0", "2026-11-24").as_deref(),
            Some("3.23")
        );
        assert_eq!(
            bioc_version_for_r_minor("4.6.0", "2026-11-25").as_deref(),
            Some("3.24")
        );
    }

    #[test]
    fn the_date_chooses_between_releases_of_the_same_r_minor() {
        assert_eq!(
            bioc_version_for_r_minor("4.5.0", "2025-06-01").as_deref(),
            Some("3.21")
        );
        assert_eq!(
            bioc_version_for_r_minor("4.5.0", "2025-10-30").as_deref(),
            Some("3.22")
        );
    }

    #[test]
    fn the_date_never_moves_to_another_r_minor() {
        // Before 3.17 was released, but 3.17 is still the oldest for R 4.3.
        assert_eq!(
            bioc_version_for_r_minor("4.3.2", "2020-01-01").as_deref(),
            Some("3.17")
        );
    }

    #[test]
    fn installed_r_names_map_to_their_minor_version() {
        assert_eq!(
            bioc_version_for_r_minor("4.5-arm64", "2026-01-01").as_deref(),
            Some("3.22")
        );
    }

    #[test]
    fn unknown_r_versions_have_no_bioc_version() {
        assert_eq!(
            pick_bioc_version(&HC_BIOC_VERSIONS, "4.9", "2026-01-01"),
            None
        );
        assert_eq!(bioc_version_for_r_minor("devel", "2026-01-01"), None);
    }

    fn known(bioc: &str, r: &str, date: Option<&str>) -> BiocVersionMapping {
        BiocVersionMapping {
            bioc_version: bioc.to_string(),
            r_version: r.to_string(),
            release_date: date.map(|d| d.to_string()),
        }
    }

    fn ppm(bioc: &str, r: &str, snapshot: &str) -> PpmBiocVersion {
        PpmBiocVersion {
            bioc_version: bioc.to_string(),
            r_version: r.to_string(),
            cran_snapshot: snapshot.to_string(),
        }
    }

    #[test]
    fn ppm_adds_new_releases() {
        let table = [
            known("3.22", "4.5", Some("2025-10-30")),
            known("3.23", "4.6", Some("2026-04-29")),
            known("3.24", "4.6", None),
        ];
        // Newest first, like in the status document.
        let status = [
            ppm("3.25", "4.7", "latest"),
            ppm("3.24", "4.6", "latest"),
            ppm("3.23", "4.6", "2026-11-26"),
            ppm("3.22", "4.5", "2026-04-30"),
        ];
        let merged = merge_bioc_versions(&table, &status);
        let got: Vec<(&str, Option<&str>)> = merged
            .iter()
            .map(|m| (m.bioc_version.as_str(), m.release_date.as_deref()))
            .collect();
        assert_eq!(
            got,
            vec![
                ("3.22", Some("2025-10-30")),
                // The known date wins over the one from PPM.
                ("3.23", Some("2026-04-29")),
                ("3.24", Some("2026-11-26")),
                ("3.25", None),
            ]
        );
        let pick = |minor, date| pick_bioc_version(&merged, minor, date);
        assert_eq!(pick("4.6", "2026-11-25").as_deref(), Some("3.23"));
        assert_eq!(pick("4.6", "2027-01-02").as_deref(), Some("3.24"));
        // R-devel uses the development version.
        assert_eq!(pick("4.7", "2027-01-02").as_deref(), Some("3.25"));
    }

    #[test]
    fn ppm_versions_in_development_are_not_released() {
        let table = [known("3.23", "4.6", Some("2026-04-29"))];
        let status = [ppm("3.24", "4.6", "latest"), ppm("3.23", "4.6", "latest")];
        let merged = merge_bioc_versions(&table, &status);
        assert_eq!(
            pick_bioc_version(&merged, "4.6", "2026-12-01").as_deref(),
            Some("3.23")
        );
    }

    #[test]
    fn bad_ppm_versions_are_ignored() {
        let table = [known("3.23", "4.6", Some("2026-04-29"))];
        let status = [ppm("", "4.7", "latest"), ppm("3.24", "", "latest")];
        assert_eq!(merge_bioc_versions(&table, &status).len(), 1);
    }

    #[test]
    fn ppm_is_only_needed_for_incomplete_r_versions() {
        let table = [
            known("3.20", "4.4", Some("2024-10-30")),
            known("3.21", "4.5", Some("2025-04-16")),
            known("3.22", "4.5", Some("2025-10-30")),
            known("3.23", "4.6", Some("2026-04-29")),
            known("3.24", "4.6", None),
        ];
        assert!(bioc_mapping_is_complete(&table, "4.4"));
        assert!(bioc_mapping_is_complete(&table, "4.5"));
        assert!(!bioc_mapping_is_complete(&table, "4.6"));
        assert!(!bioc_mapping_is_complete(&table, "4.7"));
        assert!(!bioc_mapping_is_complete(&table, "4.10"));
    }

    #[test]
    fn a_pinned_version_wins() {
        if env::var("R_BIOC_VERSION").is_ok() {
            return;
        }
        assert_eq!(
            bioc_version_for("4.6.0", Some("3.23"), None).as_deref(),
            Some("3.23")
        );
    }
}
