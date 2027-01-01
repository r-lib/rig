use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::ArgMatches;
use log::debug;
use pubgrub::resolve;
use rayon::prelude::*;
use simple_error::SimpleError;
use tabular::*;

use crate::args::rig_app;
use crate::built::{r_platform, BuiltCache};
use crate::cache::get_cache_dir;
use crate::common::{
    find_installed, get_arch, get_default_r_version, get_platform, get_r_version_data_version,
    sc_get_list_details,
};
use crate::dcf::*;
use crate::download::download_multiple_first_available_with_progress;
use crate::escalate::is_elevated_now;
use crate::exclude_newer::{exclude_newer_arg, ExcludeNewerSpec};
use crate::install::{
    install_packages, parse_linkingto, PackageInfo, REMOTE_GIT_FIELDS, REMOTE_HASH_FIELD,
    REMOTE_LINKINGTO_FIELD, REMOTE_SHA_FIELD, REMOTE_SUBDIR_FIELD, REMOTE_TYPE_FIELD,
};
use crate::library::get_library_path;
use crate::output::{Context, ExitStatusError, ReportedError, OUTPUT};
use crate::pkg::default_r_feeds;
use crate::pkg::deps::{
    dep_count, print_deps_json, print_deps_recursive, print_header, type_list, walk_deps,
};
use crate::pkg::install::{plan_installs, print_plan};
use crate::pkg::list::{read_installed, InstalledPackage};
use crate::pkg::remove::remove_package;
use crate::pkg::tree::proj_tree;
use crate::pkgsource::lock::LockSource;
use crate::platform::{
    detect_platform, normalize_arch, normalize_platform, parse_platform_string, platform_string,
};
use crate::proj_repos::ProjRepos;
use crate::repos::binaries::loader::{
    BinaryTarget, ChainedBinaryLoader, CranlikeBinaryLoader, P3mBinaryLoader, PpmGitBinaryLoader,
};
use crate::repos::binaries::offline::OfflineBinaryLoader;
use crate::repos::binaries::{PpmStatus, MANYLINUX};
use crate::repos::cranlike_metadata::{ensure_repos_fresh, minor_r_version, open_metadata_db};
use crate::repos::feed::{
    BiocSetting, CranlikeProtocol, CranlikeRepo, PkgRepo, RepoFilter, RepoId,
};
use crate::repos::interpret_repos_args::{interpret_pkg_repos_args, PkgReposArgs};
use crate::repos::r_universe::{lookup_remotes, url_sha256, RemoteRequest};
use crate::repos::*;
use crate::resolve::resolve_versions;
use crate::rproj::{
    format_constraints, parse_add_spec, prefer_binary_lookback, Author, Build, DepTable,
    LockDirectDependency, Repository, Rproj, RprojLock, RprojLockOptions, RprojLockPackage,
    RprojLockTarget, RprojLockTool, DESCRIPTION_RIG_NOTE_FIELD, RPROJ_LOCK_VERSION,
    RPROJ_MANIFEST_FILE,
};
use crate::rvenv::{
    ensure_rvenv_files, existing_targets, find_project_root, find_workspace_root,
    link_library_compat_symlink, missing_shim_files, project_library, project_library_in_tree,
    project_shim_library, read_rvenv_cfg, rvenv_files_missing, rvenv_init, rvenv_sync,
    rvenv_sync_needed, workspace_members, write_sync_stamp, RvenvCfg, RPROJ_LOCK_FILE,
    RVENV_CFG_FILE, RVENV_DIR, RVENV_SHIM_DIR,
};
use crate::rversion::OsVersion;
use crate::scan_deps::{
    check_manifest, scan_project, summarize, CheckReport, DepType, ScanConfig, ScanResult,
    ScannedPackage,
};
use crate::script_meta::{script_lock_env, script_lock_path};
use crate::solver::*;
use crate::textfmt::{dcf_field_to_text, reflow};
use crate::utils::{create_parent_dir_if_needed, get_mode, write_atomically, Mode};
use toml_edit::DocumentMut;

#[cfg(target_os = "macos")]
use crate::macos::{get_r_binary, sc_add};

#[cfg(target_os = "windows")]
use crate::windows::{get_r_binary, sc_add};

#[cfg(target_os = "linux")]
use crate::linux::{get_r_binary, sc_add};

pub const BASE_PKGS: &[&str] = &[
    "base",
    "compiler",
    "datasets",
    "graphics",
    "grDevices",
    "grid",
    "methods",
    "parallel",
    "splines",
    "stats",
    "stats4",
    "tcltk",
    "tools",
    "utils",
];

pub fn sc_proj(args: &ArgMatches, mainargs: &ArgMatches) -> Result<(), Box<dyn Error>> {
    match args.subcommand() {
        Some(("init", s)) => sc_proj_init(s, args, mainargs),
        Some(("import", s)) => sc_proj_import(s, args, mainargs),
        Some(("export", s)) => sc_proj_export(s, args, mainargs),
        Some(("add", s)) => sc_proj_add(s, args, mainargs),
        Some(("remove", s)) => sc_proj_remove(s, args, mainargs),
        Some(("deps", s)) => sc_proj_deps(s, args, mainargs),
        Some(("scan", s)) => sc_proj_scan(s, args, mainargs),
        Some(("tree", s)) => sc_proj_tree(s, args, mainargs),
        Some(("lock", s)) => sc_proj_lock(s, args, mainargs),
        Some(("sync", s)) => sc_proj_sync(s, args, mainargs),
        Some(("status", s)) => sc_proj_status(s, args, mainargs),
        Some(("renv", s)) => crate::renv::sc_renv(s, mainargs),
        Some(("connect", s)) => crate::connect::sc_connect(s, mainargs),
        _ => Ok(()), // unreachable
    }
}

/// Create a new project in the current directory: the `rproj.toml` manifest
/// plus the tracked part of the `.rvenv` layout (see `src/rvenv.rs`).
fn sc_proj_init(
    args: &ArgMatches,
    _projargs: &ArgMatches,
    _mainargs: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    if let Some(script) = args.get_one::<String>("script") {
        return crate::script_meta::sc_proj_init_script(Path::new(script), args);
    }
    let root = std::env::current_dir()?;
    let force = args.get_flag("force");

    // Check every file we are about to write before writing any of them, so
    // that a conflict does not leave a half-created project behind, and so
    // that the error can name all of them at once.
    if !force {
        check_project_conflicts(&root)?;
    }

    // The R version the manifest's R requirement is derived from. It does not
    // have to be installed, nothing we write here refers to an R installation.
    let rver = resolve_project_r_version(args)?;

    // Project name defaults to the current directory's name.
    let name = root
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| "myproject".to_string());

    let mut manifest = Rproj::minimal_for_r(&name, &rver)?;
    if let Some(n) = args.get_one::<usize>("prefer-binary") {
        manifest.set_prefer_binary(*n);
    }

    // Scan before writing anything, so that an invalid --scan-exclude
    // pattern does not leave a half-created project behind.
    let scan_messages = if args.get_flag("scan") {
        let exclude: Vec<String> = args
            .get_many::<String>("scan-exclude")
            .unwrap_or_default()
            .cloned()
            .collect();
        if !exclude.is_empty() {
            set_scan_exclude(&mut manifest, &exclude);
        }
        let config = ScanConfig::from_manifest(&manifest)?;
        let result = scan_project(&root, &config.scan_options(Some(&manifest)))?;
        report_scan_problems(&result);
        let pkgs = summarize(&result.hits);
        let report = check_manifest(&pkgs, &manifest);
        Some(apply_scan_report(&mut manifest, None, &report, false)?)
    } else {
        None
    };

    let manifest_path = root.join(RPROJ_MANIFEST_FILE);
    fs::write(&manifest_path, manifest.to_toml()?)?;

    let mut created = vec![manifest_path];
    created.extend(rvenv_init(&root)?);

    for path in &created {
        let name = path.strip_prefix(&root).unwrap_or(path).to_string_lossy();
        OUTPUT.success(&format!("Created {}", name));
    }
    match scan_messages {
        Some(messages) => {
            if messages.is_empty() {
                OUTPUT.info("The scan found no packages to add.");
            }
            for msg in messages.iter() {
                OUTPUT.success(msg);
            }
            OUTPUT.info(&format!(
                "Project set up for R {}. Next: check the dependencies in {}, \
                 then run `rig proj lock` and `rig proj sync`.",
                rver, RPROJ_MANIFEST_FILE
            ));
        }
        None => {
            OUTPUT.info(&format!(
                "Project set up for R {}. Next: add dependencies to {}, \
                 then run `rig proj lock` and `rig proj sync`.",
                rver, RPROJ_MANIFEST_FILE
            ));
            if has_r_files(&root) {
                OUTPUT.info(
                    "Found R files. Run `rig proj scan --fix` to add the packages \
                     they use to the dependencies.",
                );
            }
        }
    }

    Ok(())
}

/// Whether `root` or its `R` subdirectory has R code, for the hint of
/// `rig proj init` without `--scan`.
fn has_r_files(root: &Path) -> bool {
    [root.to_path_buf(), root.join("R")].iter().any(|dir| {
        fs::read_dir(dir)
            .map(|entries| {
                entries.flatten().any(|e| {
                    let name = e.file_name().to_string_lossy().to_lowercase();
                    name.ends_with(".r") || name.ends_with(".rmd") || name.ends_with(".qmd")
                })
            })
            .unwrap_or(false)
    })
}

/// Set `exclude` in the `[tool.rig.scan]` table of a manifest.
fn set_scan_exclude(manifest: &mut Rproj, exclude: &[String]) {
    let rig = manifest.tool.entry("rig".to_string()).or_default();
    let scan = rig
        .entry("scan".to_string())
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    if let Some(table) = scan.as_table_mut() {
        table.insert(
            "exclude".to_string(),
            toml::Value::Array(
                exclude
                    .iter()
                    .map(|e| toml::Value::String(e.clone()))
                    .collect(),
            ),
        );
    }
}

/// Fail if any of the project files we are about to write is already there,
/// naming all of them at once, so that a conflict does not leave a
/// half-created project behind.
pub fn check_project_conflicts(root: &Path) -> Result<(), Box<dyn Error>> {
    let existing = existing_targets(root)?;
    if existing.is_empty() {
        return Ok(());
    }
    let names: Vec<String> = existing
        .iter()
        .map(|p| {
            p.strip_prefix(root)
                .unwrap_or(p)
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let msg = format!(
        "{} already exist{}, use --force to overwrite",
        names.join(", "),
        if names.len() == 1 { "s" } else { "" }
    );
    bail!("{}", msg);
}

/// Write the tracked part of the `.rvenv` layout for a freshly written
/// manifest, and report every file the project now has.
pub fn init_rvenv_for_manifest(
    args: &ArgMatches,
    root: &Path,
    manifest_path: &Path,
) -> Result<(), Box<dyn Error>> {
    let rver = resolve_project_r_version(args)?;
    init_rvenv_files(root, manifest_path)?;
    OUTPUT.info(&format!(
        "Project set up for R {}. Next: run `rig proj lock` and `rig proj sync`.",
        rver
    ));
    Ok(())
}

/// Write the tracked part of the `.rvenv` layout for a freshly written
/// manifest, and report every file the project now has, see
/// [`init_rvenv_for_manifest`].
pub fn init_rvenv_files(root: &Path, manifest_path: &Path) -> Result<(), Box<dyn Error>> {
    let mut created = vec![manifest_path.to_path_buf()];
    created.extend(rvenv_init(root)?);
    for path in &created {
        let name = path.strip_prefix(root).unwrap_or(path).to_string_lossy();
        OUTPUT.success(&format!("Created {}", name));
    }
    Ok(())
}

/// The R version a new project is set up for: an explicit `--r-version`, else
/// the default R version, else the current R release.
///
/// Deliberately *not* the R version the project itself declares a minimum of:
/// what the project is set up for should be the R it will be locked and synced
/// against, see [`proj_lock_r_version`]. Nothing in the committed `.rvenv`
/// layout is tied to an R version.
pub(crate) fn resolve_project_r_version(args: &ArgMatches) -> Result<String, Box<dyn Error>> {
    if let Some(rv) = args.get_one::<String>("r-version") {
        return Ok(rv.to_string());
    }
    if let Some(rv) = get_default_r_version()? {
        return Ok(rv);
    }
    // No R installed (or no default set), so fall back to the current
    // release, which needs the network.
    match resolve_release_r_version(args) {
        Some(rv) => {
            OUTPUT.info(&format!(
                "No default R version, using the current release (R {}).",
                rv
            ));
            Ok(rv)
        }
        None => {
            let msg = "Cannot determine R version. Install R with `rig add`, \
                       or set the version with --r-version.";
            bail!("{}", msg)
        }
    }
}

/// Current release version or None on error.
fn resolve_release_r_version(args: &ArgMatches) -> Option<String> {
    let platform = match get_platform(args) {
        Ok(p) => p,
        Err(err) => {
            OUTPUT.warn(&format!(
                "Cannot detect platform to resolve R release: {}",
                err
            ));
            return None;
        }
    };
    let arch = get_arch(&platform, args);
    match resolve_versions(vec!["release".to_string()], &platform, &arch) {
        Ok(vers) => vers.first().and_then(|v| v.version.clone()),
        Err(err) => {
            OUTPUT.warn(&format!("Cannot resolve the current R release: {}", err));
            None
        }
    }
}

/// DESCRIPTION fields that already have a structured home in the manifest
/// (project metadata, `Maintainer` superseded by `Authors@R`, and each
/// dependency type field), so `rig proj import` does not also copy them into
/// the `[description]` escape hatch. `Config/*` fields are excluded
/// separately, since they always go to `[config.*]` / dependency groups
/// instead.
const KNOWN_DESCRIPTION_FIELDS: [&str; 16] = [
    "Package",
    "Version",
    "Type",
    "Title",
    "Description",
    "License",
    "Authors@R",
    "Maintainer",
    "URL",
    "BugReports",
    "Depends",
    "Imports",
    "LinkingTo",
    "Suggests",
    "Enhances",
    "Remotes",
];

/// Import a `DESCRIPTION` file into `rproj.toml`.
///
/// By default this is a full import: name, version, title, description,
/// license, authors and urls, plus dependencies, into a *new* `rproj.toml`
/// (it refuses to run if one already exists, since populating the full
/// `[project]` metadata block is not a well-defined merge onto an existing,
/// possibly hand-edited, manifest). `--dependencies` keeps the old
/// behavior: only merge dependencies, creating a minimal manifest if
/// missing or merging into an existing one.
fn sc_proj_import(
    args: &ArgMatches,
    _projargs: &ArgMatches,
    _mainargs: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    let default_input = "DESCRIPTION".to_string();
    let input: &String = args.get_one::<String>("input").unwrap_or(&default_input);
    let dependencies_only = args.get_flag("dependencies");
    let root = std::env::current_dir()?;
    let path = root.join(RPROJ_MANIFEST_FILE);
    let path = path.as_path();

    if !dependencies_only && !args.get_flag("force") && path.exists() {
        let msg = format!(
            "{} already exists; import would only overwrite dependencies, not \
             merge full metadata. Use --dependencies to merge into it, or \
             remove it first.",
            RPROJ_MANIFEST_FILE
        );
        bail!("{}", msg);
    }

    // A full import also creates the `.rvenv` layout, so check for conflicts
    // before writing anything. `--dependencies` only touches the manifest.
    if !dependencies_only && !args.get_flag("force") {
        check_project_conflicts(&root)?;
    }

    let paragraph = read_description_paragraph(input, false)?;
    let pkg = Package::from_dcf_paragraph(&paragraph)?;
    let dep_count = pkg.dependencies.dependencies.len();

    let existing_text = if dependencies_only && path.exists() {
        Some(fs::read_to_string(path)?)
    } else {
        None
    };

    let mut manifest = match &existing_text {
        Some(text) => toml::from_str::<Rproj>(text)?,
        None if dependencies_only => {
            OUTPUT.status(&format!(
                "{} does not exist, creating a new one",
                RPROJ_MANIFEST_FILE
            ));
            Rproj::minimal(&pkg.name)
        }
        None => Rproj::minimal(&pkg.name),
    };

    // `--dependencies` merges into an EXISTING manifest, so every
    // dependency/config edit below is also mirrored onto the ORIGINAL
    // document (parsed from `existing_text`, not regenerated from
    // `manifest`), so that comments, blank-line grouping, and unmodeled
    // tables/keys survive the merge. A full import has no prior file to
    // preserve. The "before" snapshots let the diff after merging apply only
    // what actually changed, without having to intercept every individual
    // `merge_description`/`merge_config_needs`/`merge_config`/`Remotes` call.
    let mut original_doc: Option<toml_edit::DocumentMut> = None;
    let mut before_dependencies = BTreeMap::new();
    let mut before_linking = BTreeMap::new();
    let mut before_groups = BTreeMap::new();
    let mut before_optional = BTreeMap::new();
    let mut before_config = BTreeMap::new();
    if let Some(text) = existing_text.as_deref() {
        original_doc = Some(text.parse()?);
        before_dependencies = manifest.dependencies.clone();
        before_linking = manifest.linking_dependencies.clone();
        before_groups = manifest.dependency_groups.clone();
        before_optional = manifest.optional_dependencies.clone();
        before_config = manifest.config.clone();
    }

    if !dependencies_only {
        manifest.project.version = pkg.version.to_string();
        manifest.project.type_ = Some(
            paragraph
                .get("Type")
                .map(|t| t.to_lowercase())
                .unwrap_or_else(|| "package".to_string()),
        );
        manifest.project.title = paragraph.get("Title").map(reflow);
        manifest.project.description = paragraph.get("Description").map(dcf_field_to_text);
        manifest.project.license = paragraph.get("License").map(reflow);
        manifest.project.authors = match paragraph.get("Authors@R") {
            Some(raw) => Author::from_authors_r(raw),
            None => paragraph
                .get("Maintainer")
                .and_then(Author::from_maintainer)
                .into_iter()
                .collect(),
        };
        if let Some(url) = paragraph.get("URL") {
            let reflowed = reflow(url);
            let mut urls = reflowed
                .split([',', ' '])
                .map(str::trim)
                .filter(|u| !u.is_empty());
            if let Some(homepage) = urls.next() {
                manifest
                    .project
                    .urls
                    .insert("homepage".to_string(), homepage.to_string());
            }
            if let Some(source) = urls.next() {
                manifest
                    .project
                    .urls
                    .insert("source".to_string(), source.to_string());
            }
            // `[project.urls]` has no standard label for the rest, so they
            // are numbered from 3, in order, and `rig proj export` writes
            // them back after the first two.
            for (i, url) in urls.enumerate() {
                manifest
                    .project
                    .urls
                    .insert(format!("url-{}", i + 3), url.to_string());
            }
        }
        if let Some(bugreports) = paragraph.get("BugReports") {
            manifest
                .project
                .urls
                .insert("bugreports".to_string(), reflow(bugreports));
        }
        // Any other field, e.g. `Encoding`, has no structured home in the
        // manifest, so it round-trips verbatim through the `[description]`
        // escape hatch: `Encoding: UTF-8` becomes `Encoding = "UTF-8"`.
        // Build flags, e.g. `LazyData: true`, go to `[build]`. A value that
        // is not a logical is kept verbatim in `[description]` instead.
        let mut build = Build::default();
        for (key, value) in paragraph.iter() {
            if KNOWN_DESCRIPTION_FIELDS.contains(&key) || key.starts_with("Config/") {
                continue;
            }
            if build.set_description_field(key, value) {
                continue;
            }
            manifest
                .description
                .insert(key.to_string(), toml::Value::String(reflow(value)));
        }
        if build != Build::default() {
            manifest.build = Some(build);
        }
        // Record the field order, so `rig proj export` can write the fields
        // in the same order. rig's own note field is always written first.
        let order: Vec<String> = paragraph
            .iter()
            .map(|(key, _)| key.to_string())
            .filter(|key| key != DESCRIPTION_RIG_NOTE_FIELD)
            .collect();
        manifest.set_description_field_order(&order);
    }

    manifest.merge_description(&pkg);
    // `Remotes:` names the git/GitHub/GitLab/url source for packages that are
    // also listed in `Depends`/`Imports`/`Suggests` above; only `git`/
    // `github`/`gitlab`/`url` remotes are understood, other remote types
    // (`bitbucket::`, `local::`, `svn::`, ...) are warned about and skipped
    // rather than failing the whole import. A `bioc::<package>` remote is the
    // same as `<package>`, which is a dependency already, so it is ignored.
    if let Some(remotes) = paragraph.get("Remotes") {
        for entry in reflow(remotes).split(',') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            if entry.starts_with("bioc::") {
                debug!("Ignoring Remotes entry `{}`", entry);
                continue;
            }
            match crate::pkgsource::parse_pkg_source(entry) {
                Ok(crate::pkgsource::PkgSource::Remote(r)) => {
                    match crate::rproj::pak_ref_name(entry) {
                        Some(name) => {
                            let dev = manifest
                                .dependency_groups
                                .get("dev")
                                .is_some_and(|g| g.dependencies.contains_key(&name))
                                && !manifest.dependencies.contains_key(&name);
                            let table = dep_table_from_remote(&r, entry);
                            manifest.add_remote_dependency(&name, table, dev);
                        }
                        None => {
                            let msg = format!(
                                "Cannot determine the package name for Remotes entry \
                                 `{}`, skipping it",
                                entry
                            );
                            OUTPUT.warn(&msg);
                        }
                    }
                }
                // A `url::` reference's own `pak_ref_name` heuristic misreads
                // a versioned archive file name, so unlike a git reference,
                // only an explicit `<name>=` override is usable here.
                Ok(crate::pkgsource::PkgSource::Url(u)) => match &u.name_override {
                    Some(name) => {
                        let dev = manifest
                            .dependency_groups
                            .get("dev")
                            .is_some_and(|g| g.dependencies.contains_key(name))
                            && !manifest.dependencies.contains_key(name);
                        let table = dep_table_from_url(&u);
                        manifest.add_remote_dependency(name, table, dev);
                    }
                    None => {
                        let msg = format!(
                            "Remotes entry `{}` has no `<name>=` override, cannot tell \
                             which package it names, skipping it",
                            entry
                        );
                        OUTPUT.warn(&msg);
                    }
                },
                Ok(crate::pkgsource::PkgSource::Cran)
                | Ok(crate::pkgsource::PkgSource::Local(_))
                | Err(_) => {
                    let msg = format!(
                        "Remotes entry `{}` is not a supported git/GitHub/url reference, \
                         skipping it",
                        entry
                    );
                    OUTPUT.warn(&msg);
                }
            }
        }
    }
    // `Config/Needs/*` fields are dependencies as well, so they are imported
    // in `--dependencies` mode, too. `Config/Needs/Optional/<name>` is its own
    // sub-namespace -- it maps to `[optional-dependencies.<name>]`, not
    // `[dependency-groups.<name>]` -- so it's excluded here and collected
    // separately below.
    let needs: Vec<(String, String)> = paragraph
        .iter()
        .filter_map(|(key, value)| {
            let group = key.strip_prefix("Config/Needs/")?;
            if group.starts_with("Optional/") {
                return None;
            }
            Some((group.to_string(), reflow(value)))
        })
        .collect();
    manifest.merge_config_needs(&needs);
    let optional_needs: Vec<(String, String)> = paragraph
        .iter()
        .filter_map(|(key, value)| {
            key.strip_prefix("Config/Needs/Optional/")
                .map(|group| (group.to_string(), reflow(value)))
        })
        .collect();
    manifest.merge_optional_dependencies(&optional_needs);
    // `Config/<group>/<key>` fields, other than `Config/Needs/*` above, become
    // `[config.<group>]` entries, e.g. `Config/testthat/edition: 3` becomes
    // `edition = 3` under `[config.testthat]`.
    let config: Vec<(String, String, String)> = paragraph
        .iter()
        .filter_map(|(key, value)| {
            let rest = key.strip_prefix("Config/")?;
            if rest.starts_with("Needs/") {
                return None;
            }
            let (group, field) = rest.split_once('/')?;
            Some((group.to_string(), field.to_string(), reflow(value)))
        })
        .collect();
    manifest.merge_config(&config);
    let prefer_binary = args.get_one::<usize>("prefer-binary").copied();
    if let Some(n) = prefer_binary {
        manifest.set_prefer_binary(n);
    }

    if let Some(doc) = original_doc.as_mut() {
        if let Some(n) = prefer_binary {
            Rproj::doc_set_prefer_binary(doc, n);
        }
        for (name, dep) in manifest.dependencies.iter() {
            if before_dependencies.get(name) != Some(dep) {
                Rproj::doc_set_dependency(doc, &["dependencies"], name, dep)?;
            }
        }
        for (name, dep) in manifest.linking_dependencies.iter() {
            if before_linking.get(name) != Some(dep) {
                Rproj::doc_set_dependency(doc, &["linking-dependencies"], name, dep)?;
            }
        }
        for (group_name, group) in manifest.dependency_groups.iter() {
            let before_group = before_groups.get(group_name);
            for (name, dep) in group.dependencies.iter() {
                if before_group.and_then(|g| g.dependencies.get(name)) != Some(dep) {
                    Rproj::doc_set_dependency(doc, &["dependency-groups", group_name], name, dep)?;
                }
            }
        }
        for (group_name, extra) in manifest.optional_dependencies.iter() {
            let before_extra = before_optional.get(group_name);
            for (name, dep) in extra.iter() {
                if before_extra.and_then(|g| g.get(name)) != Some(dep) {
                    Rproj::doc_set_dependency(
                        doc,
                        &["optional-dependencies", group_name],
                        name,
                        dep,
                    )?;
                }
            }
        }
        for (group_name, table) in manifest.config.iter() {
            let before_table = before_config.get(group_name);
            for (key, value) in table.iter() {
                if before_table.and_then(|t| t.get(key)) != Some(value) {
                    Rproj::doc_set_config(doc, group_name, key, value);
                }
            }
        }
    }

    match original_doc {
        Some(doc) => fs::write(path, doc.to_string())?,
        None => fs::write(path, manifest.to_toml()?)?,
    }

    let groups_count = needs.len() + optional_needs.len();
    let groups = match groups_count {
        0 => "".to_string(),
        1 => " and 1 dependency group".to_string(),
        n => format!(" and {} dependency groups", n),
    };
    let msg = if dependencies_only {
        format!(
            "Imported {} dependencies{} from {} into {}",
            dep_count, groups, input, RPROJ_MANIFEST_FILE
        )
    } else {
        format!(
            "Imported {} {}, {} dependencies{} from {} into {}",
            pkg.name, pkg.version, dep_count, groups, input, RPROJ_MANIFEST_FILE
        )
    };
    OUTPUT.success(&msg);

    // A full import also rewrites the project's `DESCRIPTION` from the new
    // manifest, like `rig proj export --force`, so that the two files start
    // out in sync, and later exports produce no unexpected changes.
    // `--dependencies` merges into a manifest that was not created from this
    // `DESCRIPTION`, so it never rewrites it.
    if !dependencies_only && !args.get_flag("keep-description") {
        let description = root.join("DESCRIPTION");
        let manifest = proj_read_manifest(&root)?;
        write_description_to(&description, &manifest)?;
        let msg = format!("Rewrote DESCRIPTION from {}", RPROJ_MANIFEST_FILE);
        OUTPUT.success(&msg);
    }

    // A full import sets up a whole project, not just its manifest, so it
    // creates the same `.rvenv` layout as `rig proj init`.
    // An imported project is an R package, so rig's own files must not end
    // up in its tarball, and its lock file is not committed either.
    if !dependencies_only {
        init_rvenv_for_manifest(args, &root, path)?;
        if crate::rvenv::update_rbuildignore(&root)? {
            let msg = format!("Updated {}", crate::rvenv::RBUILDIGNORE_FILE);
            OUTPUT.success(&msg);
        }
        // R packages should not commit `rproj.lock`, see
        // `root_gitignore_block()`.
        if crate::rvenv::set_package_gitignore(&root)? {
            let msg = format!("Updated {}", crate::rvenv::RVENV_GITIGNORE_FILE);
            OUTPUT.success(&msg);
        }
    }

    Ok(())
}

/// Create a `DESCRIPTION` file from `rproj.toml`: `rig proj export`.
fn sc_proj_export(
    args: &ArgMatches,
    _projargs: &ArgMatches,
    _mainargs: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    let default_output = "DESCRIPTION".to_string();
    let output: &String = args.get_one::<String>("output").unwrap_or(&default_output);
    let force = args.get_flag("force");
    let path = Path::new(output);

    if path.exists() && !force && !description_is_rig_generated(path) {
        let msg = format!("{} already exists, use --force to overwrite", output);
        bail!("{}", msg);
    }

    let cwd = std::env::current_dir()?;
    let root = find_project_root(&cwd).unwrap_or(cwd);
    let manifest = proj_read_manifest(&root)?;

    write_description_to(path, &manifest)?;

    let msg = format!("Exported {} to {}", RPROJ_MANIFEST_FILE, output);
    OUTPUT.success(&msg);
    Ok(())
}

/// Whether `path` looks like a `DESCRIPTION` rig itself generated, i.e. it
/// carries the [`DESCRIPTION_RIG_NOTE_FIELD`] rig writes in
/// [`Rproj::to_description`]. `rig proj export` uses this to overwrite such
/// a file without requiring `--force`. Any read/parse failure is treated as
/// "not rig-generated" rather than an error, since the caller falls back to
/// the normal existing-file check.
fn description_is_rig_generated(path: &Path) -> bool {
    let Ok(file) = File::open(path) else {
        return false;
    };
    let Ok(paragraph) = parse_description_paragraph(file) else {
        return false;
    };
    paragraph.get(DESCRIPTION_RIG_NOTE_FIELD).is_some()
}

/// Render `manifest.to_description()` and write it to `path`, warning about
/// any dropped upper version bound the same way either caller needs it: the
/// explicit `rig proj export`, and `rig proj sync`'s automatic (re)write of
/// the project's own `DESCRIPTION` before installing it, see
/// [`ProjSyncOptions::install_project`].
fn write_description_to(path: &Path, manifest: &Rproj) -> Result<(), Box<dyn Error>> {
    let (description, dropped) = manifest.to_description()?;
    fs::write(path, description)?;

    if !dropped.is_empty() {
        OUTPUT.warn(&format!(
            "Dropped the upper version bound for {}, DESCRIPTION only supports \
             a single version comparison per dependency",
            dropped.join(", ")
        ));
    }
    Ok(())
}

/// One parsed `rig proj add` argument: an ordinary CRAN-style `<package>`/
/// `<package>@<version>`, or a git/GitHub reference, already fetched to learn
/// its real package name (from `DESCRIPTION`'s `Package:` field, which may
/// differ from the repository name) and pinned commit.
pub(crate) enum AddSpec {
    Cran(String, String),
    Remote(String, Box<DepTable>),
}

impl AddSpec {
    pub(crate) fn name(&self) -> &str {
        match self {
            AddSpec::Cran(name, _) => name,
            AddSpec::Remote(name, _) => name,
        }
    }
}

/// Parse one `rig proj add` argument. A git/GitHub reference is fetched here,
/// so that its real package name and pinned commit are known before anything
/// is written to `rproj.toml` -- see [`fetch_and_read_git_package`]. `root`
/// is the project's own directory, against which a local path is made
/// relative -- see [`relativize_to_root`].
pub(crate) fn parse_add_arg(spec: &str, root: &Path) -> Result<AddSpec, Box<dyn Error>> {
    match crate::pkgsource::parse_pkg_source(spec)? {
        crate::pkgsource::PkgSource::Cran => {
            let (name, version) = parse_add_spec(spec)?;
            Ok(AddSpec::Cran(name, version))
        }
        crate::pkgsource::PkgSource::Remote(r) => {
            let table = dep_table_from_remote(&r, spec);
            let git_url = table.git.clone().unwrap_or_default();
            OUTPUT.status(&format!("Fetching {}", git_url));
            let (pkg, _source, _remotes) =
                fetch_and_read_git_package(&git_url, &table, &HashMap::new(), &HashMap::new())?;
            let name = r.name_override.unwrap_or(pkg.name);
            Ok(AddSpec::Remote(name, Box::new(table)))
        }
        crate::pkgsource::PkgSource::Url(u) => {
            let table = dep_table_from_url(&u);
            OUTPUT.status(&format!("Fetching {}", u.url));
            // The table written to `rproj.toml` keeps `subdir` as the user
            // wrote it (usually unset) -- an archive's auto-detected
            // top-level wrapper directory is resolved provenance, not
            // manifest input, so it only ever goes into the lockfile's
            // `RemoteSubdir`, via `GitSourceInfo` (see
            // `fetch_and_read_url_package`).
            let (pkg, _url_source, _remotes) = fetch_and_read_url_package(&u.url, &table)?;
            let name = u.name_override.unwrap_or(pkg.name);
            Ok(AddSpec::Remote(name, Box::new(table)))
        }
        // A local path is resolved against `root` and stored relative to it
        // (see `relativize_to_root`), so the dependency still means the same
        // thing after the project is moved or checked out elsewhere, as long
        // as the local package stays at the same relative location.
        crate::pkgsource::PkgSource::Local(l) => {
            let resolved = crate::pkgsource::local::resolve_local_path(&l.path)?;
            let (pkg, _source, _remotes) = read_local_package(&resolved)?;
            let name = l.name_override.unwrap_or(pkg.name);
            let relative = relativize_to_root(root, &resolved)?;
            let table = DepTable {
                path: Some(relative),
                ..Default::default()
            };
            Ok(AddSpec::Remote(name, Box::new(table)))
        }
    }
}

/// The repositories of `rig proj add --with-repos`: the ones to add to the
/// manifest, and the name of the one to pin the added packages to, the
/// first one given.
pub(crate) struct AddRepos {
    pub new: Vec<Repository>,
    pub pin: String,
}

/// Interpret `rig proj add --with-repos`, against the repositories the
/// manifest already has, `existing`. An item is the name of one of these, or
/// of a built-in repository, `cran` or `bioc`, or a URL or `name=URL`, a
/// new repository, unless the manifest already has it at the same URL.
/// `None` without `--with-repos`.
pub(crate) fn parse_add_repos(
    args: &ArgMatches,
    existing: &[Repository],
) -> Result<Option<AddRepos>, Box<dyn Error>> {
    use crate::repos::interpret_repos_args::{parse_repo_url, split_repos_list};
    let items: Vec<String> = args
        .try_get_many::<String>("with-repos")
        .ok()
        .flatten()
        .map(|vs| vs.flat_map(|v| split_repos_list(v)).collect())
        .unwrap_or_default();
    let mut new: Vec<Repository> = vec![];
    let mut pin: Option<String> = None;
    for item in items {
        if crate::auth::url_has_password(item.split_once('=').map_or(item.as_str(), |x| x.1)) {
            bail!(
                "The repository URL must not include a password, it would be saved in {}. \
                 See `rig auth --help` for other ways to give one.",
                RPROJ_MANIFEST_FILE
            );
        }
        let name = match parse_repo_url(&item)? {
            Some((name, url)) => {
                let known = existing
                    .iter()
                    .chain(new.iter())
                    .find(|r| r.name.eq_ignore_ascii_case(&name));
                match known {
                    Some(repo) if repo.is_builtin() => bail!(
                        "Repository `{}` is a built-in repository, it cannot have a URL",
                        name
                    ),
                    Some(repo) => {
                        let same = repo
                            .url
                            .as_deref()
                            .is_some_and(|u| u.trim_end_matches('/') == url);
                        if !same {
                            bail!(
                                "Repository `{}` is already in {}, with another URL",
                                name,
                                RPROJ_MANIFEST_FILE
                            );
                        }
                        repo.name.clone()
                    }
                    None if Repository::builtin(&name).is_builtin() => bail!(
                        "Repository `{}` is a built-in repository, it cannot have a URL",
                        name
                    ),
                    None => {
                        new.push(Repository::at_url(&name, &url));
                        name
                    }
                }
            }
            None => match existing.iter().find(|r| r.name.eq_ignore_ascii_case(&item)) {
                Some(repo) if !repo.is_enabled() => bail!(
                    "Repository `{}` is turned off in {}",
                    repo.name,
                    RPROJ_MANIFEST_FILE
                ),
                Some(repo) => repo.name.clone(),
                None if Repository::builtin(&item).is_builtin() => item.to_lowercase(),
                None => bail!(
                    "Unknown repository `{}`, give its URL, as `{}=<url>`",
                    item,
                    item
                ),
            },
        };
        pin.get_or_insert(name);
    }
    Ok(pin.map(|pin| AddRepos { new, pin }))
}

/// Add the repositories of `add` to `manifest`, and to its on-disk
/// document `doc`, if any, and return the messages about them. `target` is
/// the file that lists the repositories. A package added from a repository
/// has to come from a repository: a git, URL or local reference in `specs`
/// is an error.
pub(crate) fn add_repos_to_manifest(
    manifest: &mut Rproj,
    doc: Option<&mut DocumentMut>,
    add: &AddRepos,
    specs: &[AddSpec],
    target: &str,
) -> Result<Vec<String>, Box<dyn Error>> {
    if let Some(spec) = specs.iter().find(|s| matches!(s, AddSpec::Remote(..))) {
        bail!(
            "{} is not a package of a repository, it cannot be added with --with-repos",
            spec.name()
        );
    }
    let mut messages = vec![];
    if let Some(doc) = doc {
        for repo in &add.new {
            Rproj::doc_add_repository(doc, repo)?;
        }
    }
    for repo in &add.new {
        manifest.repository.push(repo.clone());
        messages.push(format!(
            "Added repository {} ({}) to {}",
            repo.name,
            repo.url.as_deref().unwrap_or_default(),
            target
        ));
    }
    Ok(messages)
}

/// Add the package of `spec` to `manifest`, see [`Rproj::add_dependency`]
/// and [`Rproj::add_remote_dependency`], and return the message that tells
/// the user what happened to `target`, the file that lists the dependencies.
pub(crate) fn add_spec_to_manifest(
    manifest: &mut Rproj,
    spec: &AddSpec,
    dev: bool,
    target: &str,
) -> String {
    match spec {
        AddSpec::Cran(name, version) => match manifest.add_dependency(name, version, dev) {
            Some(previous) if previous == *version => {
                format!("Kept {} ({}) in {}", name, version, target)
            }
            Some(previous) => format!(
                "Updated {} in {}, {} -> {}",
                name, target, previous, version
            ),
            None => format!("Added {} ({}) to {}", name, version, target),
        },
        AddSpec::Remote(name, table) => {
            manifest.add_remote_dependency(name, (**table).clone(), dev);
            let source = table
                .git
                .as_deref()
                .or(table.url.as_deref())
                .or(table.path.as_deref())
                .unwrap_or_default();
            format!("Added {} ({}) to {}", name, source, target)
        }
    }
}

/// Add dependencies to `rproj.toml`, then update the lockfile and install
/// them: `rig proj add`.
fn sc_proj_add(
    args: &ArgMatches,
    _projargs: &ArgMatches,
    _mainargs: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    if let Some(script) = args.get_one::<String>("script") {
        return crate::script_meta::sc_proj_add_script(Path::new(script), args);
    }
    // The project is the nearest one at or above the current directory, like
    // `rig proj sync`, so that `rig proj add` works from a subdirectory.
    let cwd = std::env::current_dir()?;
    let root = find_project_root(&cwd).unwrap_or(cwd);
    let path = root.join(RPROJ_MANIFEST_FILE);
    let dev = args.get_flag("dev");

    // The manifest is restored from this if the added packages turn out not to
    // be installable, so that a failed `rig proj add` leaves no trace.
    let original = fs::read_to_string(&path).ok();
    let mut manifest = proj_read_manifest(&root)?;

    // Every edit below is also mirrored onto the ORIGINAL document (parsed
    // from `original`, not regenerated from `manifest`), so that a write
    // through this path preserves comments, blank-line grouping, and any
    // table/key the `Rproj` schema doesn't model. There is no original text
    // to preserve when the manifest file doesn't exist yet, but
    // `proj_read_manifest` above already requires it to, so this is
    // defensive, not expected to be `None` in practice.
    let mut original_doc: Option<DocumentMut> = original.as_deref().map(str::parse).transpose()?;

    // Parse (and, for a git/GitHub reference, fetch) every specification
    // before changing anything, so that a typo -- or an unreachable repo --
    // in the last one does not leave the earlier ones added.
    let mut specs: Vec<AddSpec> = Vec::new();
    for spec in args.get_many::<String>("package").unwrap_or_default() {
        specs.push(parse_add_arg(spec, &root)?);
    }

    let mut messages: Vec<String> = Vec::new();
    let add_repos = parse_add_repos(args, &manifest.repository)?;
    if let Some(add) = &add_repos {
        messages.extend(add_repos_to_manifest(
            &mut manifest,
            original_doc.as_mut(),
            add,
            &specs,
            RPROJ_MANIFEST_FILE,
        )?);
    }
    for spec in specs.iter() {
        // A dev dependency of a package the project already depends on
        // directly is installed either way, so `--dev` does not do what it
        // looks like it does there.
        let name = spec.name();
        if dev && manifest.dependencies.contains_key(name) {
            OUTPUT.warn(&format!(
                "{} is already a dependency in [dependencies], \
                 it stays a hard dependency",
                name
            ));
        }

        messages.push(add_spec_to_manifest(
            &mut manifest,
            spec,
            dev,
            RPROJ_MANIFEST_FILE,
        ));
        if let Some(add) = &add_repos {
            manifest.pin_dependency(name, dev, &add.pin);
        }

        if let Some(doc) = original_doc.as_mut() {
            let path: &[&str] = if dev {
                &["dependency-groups", "dev"]
            } else {
                &["dependencies"]
            };
            let value = if dev {
                manifest
                    .dependency_groups
                    .get("dev")
                    .and_then(|group| group.dependencies.get(name))
            } else {
                manifest.dependencies.get(name)
            }
            .expect("just inserted by add_dependency/add_remote_dependency above");
            Rproj::doc_set_dependency(doc, path, name, value)?;
        }
    }

    match original_doc {
        Some(doc) => fs::write(&path, doc.to_string())?,
        None => fs::write(&path, manifest.to_toml()?)?,
    }
    for msg in messages.iter() {
        OUTPUT.success(msg);
    }

    if args.get_flag("no-lock") {
        OUTPUT.info(&format!(
            "Next: run `rig proj lock` to update {}.",
            RPROJ_LOCK_FILE
        ));
        return Ok(());
    }

    // A package no repository has cannot be locked, and a manifest that
    // cannot be locked is of no use to anyone, so undo the edit.
    if let Err(err) = proj_lock(&root, &ProjLockOptions::default(), args) {
        if let Some(original) = original {
            fs::write(&path, original)?;
            let msg = format!(
                "Could not resolve the dependencies, {} unchanged",
                RPROJ_MANIFEST_FILE
            );
            return Err(err).context(msg);
        }
        return Err(err);
    }

    if args.get_flag("no-sync") {
        return Ok(());
    }

    proj_sync(&root, &ProjSyncOptions::default(), args)
}

/// Remove dependencies from `rproj.toml`, then update the lockfile and the
/// project library: `rig proj remove`.
fn sc_proj_remove(
    args: &ArgMatches,
    _projargs: &ArgMatches,
    _mainargs: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    if let Some(script) = args.get_one::<String>("script") {
        return crate::script_meta::sc_proj_remove_script(Path::new(script), args);
    }
    let cwd = std::env::current_dir()?;
    let root = find_project_root(&cwd).unwrap_or(cwd);
    let path = root.join(RPROJ_MANIFEST_FILE);

    // The manifest is restored from this if re-locking after the removal
    // fails, so that a failed `rig proj remove` leaves no trace.
    let original = fs::read_to_string(&path).ok();
    let mut manifest = proj_read_manifest(&root)?;

    // Mirrored onto the ORIGINAL document below, same reasoning as
    // `sc_proj_add`.
    let mut original_doc: Option<DocumentMut> = original.as_deref().map(str::parse).transpose()?;

    // A name named more than once is removed once; a name that is not a
    // dependency anywhere stops the whole command before anything is
    // removed, the same all-or-none behavior as `rig pkg remove`.
    let mut names: Vec<String> = Vec::new();
    for name in args.get_many::<String>("package").unwrap_or_default() {
        if !names.contains(name) {
            names.push(name.clone());
        }
    }

    let missing: Vec<&String> = names
        .iter()
        .filter(|name| !manifest.has_dependency(name))
        .collect();
    if !missing.is_empty() {
        let word = if missing.len() == 1 {
            "dependency"
        } else {
            "dependencies"
        };
        let msg = format!(
            "Not a {} in {}: {}",
            word,
            RPROJ_MANIFEST_FILE,
            missing
                .iter()
                .map(|s| s.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        );
        bail!("{}", msg);
    }

    let mut messages: Vec<String> = Vec::new();
    for name in names.iter() {
        manifest.remove_dependency(name);
        if let Some(doc) = original_doc.as_mut() {
            Rproj::doc_remove_dependency(doc, name);
        }
        messages.push(format!("Removed {} from {}", name, RPROJ_MANIFEST_FILE));
    }

    match original_doc {
        Some(doc) => fs::write(&path, doc.to_string())?,
        None => fs::write(&path, manifest.to_toml()?)?,
    }
    for msg in messages.iter() {
        OUTPUT.success(msg);
    }

    if args.get_flag("no-lock") {
        OUTPUT.info(&format!(
            "Next: run `rig proj lock` to update {}.",
            RPROJ_LOCK_FILE
        ));
        return Ok(());
    }

    if let Err(err) = proj_lock(&root, &ProjLockOptions::default(), args) {
        if let Some(original) = original {
            fs::write(&path, original)?;
            let msg = format!(
                "Could not resolve the dependencies, {} unchanged",
                RPROJ_MANIFEST_FILE
            );
            return Err(err).context(msg);
        }
        return Err(err);
    }

    if args.get_flag("no-sync") {
        return Ok(());
    }

    proj_sync(&root, &ProjSyncOptions::default(), args)
}

/// Show where a package is used: the first file, and how many more.
fn scan_files_label(pkg: &ScannedPackage) -> String {
    match pkg.files.len() {
        0 => String::new(),
        1 => pkg.files[0].clone(),
        n => format!("{} (+{} more)", pkg.files[0], n - 1),
    }
}

/// Warn about the files and calls the scan could not handle.
fn report_scan_problems(result: &ScanResult) {
    for problem in result.problems.iter() {
        let location = match problem.line {
            Some(line) => format!("{}:{}: ", problem.path, line),
            None if problem.path.is_empty() => String::new(),
            None => format!("{}: ", problem.path),
        };
        let msg = format!("{}{}", location, problem.message);
        OUTPUT.warn(&msg);
    }
}

/// Add the missing and misplaced packages of a scan to the manifest, and,
/// if `prune`, remove the unused ones. Each edit is mirrored onto `doc`,
/// the original document of the manifest, if there is one, see
/// `sc_proj_add`. Returns the messages for the user.
fn apply_scan_report(
    manifest: &mut Rproj,
    mut doc: Option<&mut DocumentMut>,
    report: &CheckReport,
    prune: bool,
) -> Result<Vec<String>, Box<dyn Error>> {
    let mut messages = Vec::new();
    let additions = report
        .missing
        .iter()
        .map(|p| (p, p.dep_type == DepType::Dev))
        .chain(report.misplaced.iter().map(|p| (p, false)));
    for (pkg, dev) in additions {
        let name = pkg.package.as_str();
        manifest.add_dependency(name, "*", dev);
        let (path, value): (&[&str], _) = if dev {
            (
                &["dependency-groups", "dev"],
                manifest
                    .dependency_groups
                    .get("dev")
                    .and_then(|g| g.dependencies.get(name)),
            )
        } else {
            (&["dependencies"], manifest.dependencies.get(name))
        };
        let value = value.expect("just inserted by add_dependency above");
        if let Some(doc) = doc.as_deref_mut() {
            Rproj::doc_set_dependency(doc, path, name, value)?;
        }
        let table = if dev {
            "[dependency-groups.dev]"
        } else {
            "[dependencies]"
        };
        messages.push(format!(
            "Added {} to {} (used in {})",
            name,
            table,
            scan_files_label(pkg)
        ));
    }
    if prune {
        for name in report.unused.iter() {
            manifest.dependencies.remove(name);
            if let Some(doc) = doc.as_deref_mut() {
                Rproj::doc_remove_dependency(doc, name);
            }
            messages.push(format!("Removed {} from [dependencies] (not used)", name));
        }
    }
    Ok(messages)
}

/// Find the packages that the project's code uses: `rig proj scan`.
fn sc_proj_scan(
    args: &ArgMatches,
    projargs: &ArgMatches,
    mainargs: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    let json = args.get_flag("json") || projargs.get_flag("json") || mainargs.get_flag("json");
    let check = args.get_flag("check");
    let fix = args.get_flag("fix");

    let root = match args.get_one::<String>("path") {
        Some(path) => {
            let path = PathBuf::from(path);
            if !path.is_dir() {
                bail!("Not a directory: {}", path.display());
            }
            path
        }
        None => {
            let cwd = std::env::current_dir()?;
            find_project_root(&cwd).unwrap_or(cwd)
        }
    };

    let manifest = if root.join(RPROJ_MANIFEST_FILE).exists() {
        Some(proj_read_manifest(&root)?)
    } else {
        None
    };
    if (check || fix) && manifest.is_none() {
        let msg = format!(
            "No {} in {}, create a project from the files with `rig proj init --scan`",
            RPROJ_MANIFEST_FILE,
            root.display()
        );
        let error: Box<dyn Error> = msg.into();
        return if check {
            Err(Box::new(ExitStatusError { status: 2, error }))
        } else {
            Err(error)
        };
    }

    let result = (|| -> Result<_, Box<dyn Error>> {
        let config = match &manifest {
            Some(m) => ScanConfig::from_manifest(m)?,
            None => ScanConfig::default(),
        };
        scan_project(&root, &config.scan_options(manifest.as_ref()))
    })();
    let result = match result {
        Ok(r) => r,
        Err(error) if check => return check_exit_status(Err(error)),
        Err(error) => return Err(error),
    };
    let pkgs = summarize(&result.hits);

    if !check && !fix {
        if json {
            let out = serde_json::json!({
                "packages": pkgs,
                "hits": result.hits,
                "problems": result.problems,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
            return Ok(());
        }
        report_scan_problems(&result);
        print_scan(&pkgs, &result, args.get_flag("files"));
        return Ok(());
    }

    let mut manifest = manifest.expect("checked above");
    let report = check_manifest(&pkgs, &manifest);

    if check {
        let strict = args.get_flag("strict");
        if json {
            let out = serde_json::json!({
                "missing": report.missing,
                "misplaced": report.misplaced,
                "unused": report.unused,
                "problems": result.problems,
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            report_scan_problems(&result);
            print_scan_check(&report);
        }
        if report.is_clean(strict) {
            return Ok(());
        }
        let msg = format!(
            "The dependencies in {} do not match the scan",
            RPROJ_MANIFEST_FILE
        );
        return Err(check_failed(msg));
    }

    // --fix
    report_scan_problems(&result);
    let prune = args.get_flag("prune");
    let path = root.join(RPROJ_MANIFEST_FILE);
    let original = fs::read_to_string(&path)?;
    let mut doc: DocumentMut = original.parse()?;
    let messages = apply_scan_report(&mut manifest, Some(&mut doc), &report, prune)?;

    if !prune && !report.unused.is_empty() {
        OUTPUT.info(&format!(
            "Not used, but kept in [dependencies]: {}. Use --prune to remove them.",
            report.unused.join(", ")
        ));
    }
    if messages.is_empty() {
        OUTPUT.info(&format!(
            "{} is up to date with the scan",
            RPROJ_MANIFEST_FILE
        ));
        return Ok(());
    }

    if args.get_flag("dry-run") {
        for msg in messages.iter() {
            OUTPUT.println(&format!("Would do: {}", msg));
        }
        return Ok(());
    }

    fs::write(&path, doc.to_string())?;
    for msg in messages.iter() {
        OUTPUT.success(msg);
    }

    if args.get_flag("no-lock") {
        OUTPUT.info(&format!(
            "Next: run `rig proj lock` to update {}.",
            RPROJ_LOCK_FILE
        ));
        return Ok(());
    }

    if let Err(err) = proj_lock(&root, &ProjLockOptions::default(), args) {
        fs::write(&path, original)?;
        let msg = format!(
            "Could not resolve the dependencies, {} unchanged",
            RPROJ_MANIFEST_FILE
        );
        return Err(err).context(msg);
    }

    if args.get_flag("no-sync") {
        return Ok(());
    }

    proj_sync(&root, &ProjSyncOptions::default(), args)
}

/// The table of `rig proj scan`, and with `--files`, every use.
fn print_scan(pkgs: &[ScannedPackage], result: &ScanResult, files: bool) {
    if pkgs.is_empty() {
        OUTPUT.info("The scan found no packages.");
        return;
    }
    let mut tab: Table = Table::new("{:<}   {:<}   {:<}");
    tab.add_row(row!("Package", "Type", "Used in"));
    tab.add_heading("-------------------------------------------------------");
    for pkg in pkgs {
        tab.add_row(row!(
            &pkg.package,
            pkg.dep_type.to_string(),
            scan_files_label(pkg)
        ));
    }
    print!("{}", tab);

    if files {
        for pkg in pkgs {
            println!();
            println!("{}", OUTPUT.heading(&pkg.package));
            for hit in result.hits.iter().filter(|h| h.package == pkg.package) {
                let code = if hit.code.is_empty() {
                    "(implied by the file)"
                } else {
                    hit.code.as_str()
                };
                println!("  {}:{}:{}  {}", hit.path, hit.line, hit.column, code);
            }
        }
    }
}

/// The report of `rig proj scan --check`.
fn print_scan_check(report: &CheckReport) {
    if report.missing.is_empty() && report.misplaced.is_empty() && report.unused.is_empty() {
        OUTPUT.success(&format!(
            "The dependencies in {} match the scan",
            RPROJ_MANIFEST_FILE
        ));
        return;
    }
    // One message per kind of problem, with the packages in it, so that
    // e.g. a GitHub Actions annotation lists them as well.
    if !report.missing.is_empty() {
        let mut msg = format!("Used, but not in {}:", RPROJ_MANIFEST_FILE);
        for pkg in report.missing.iter() {
            msg.push_str(&format!(
                "\n  {} ({}, used in {})",
                pkg.package,
                pkg.dep_type,
                scan_files_label(pkg)
            ));
        }
        OUTPUT.error(&msg);
    }
    if !report.misplaced.is_empty() {
        let mut msg = "Used outside of dev code, but only a dev dependency:".to_string();
        for pkg in report.misplaced.iter() {
            msg.push_str(&format!(
                "\n  {} (used in {})",
                pkg.package,
                scan_files_label(pkg)
            ));
        }
        OUTPUT.error(&msg);
    }
    if !report.unused.is_empty() {
        let mut msg = "In [dependencies], but not used:".to_string();
        for name in report.unused.iter() {
            msg.push_str(&format!("\n  {}", name));
        }
        OUTPUT.warn(&msg);
    }
    if !report.missing.is_empty() || !report.misplaced.is_empty() {
        OUTPUT.info("Run `rig proj scan --fix` to add the missing dependencies.");
    }
}

/// Read a `DESCRIPTION` file (or any single-paragraph DCF file) and return
/// its one paragraph.
fn read_description_paragraph(
    input: &str,
    quiet: bool,
) -> Result<deb822_fast::Paragraph, Box<dyn Error>> {
    if !quiet {
        OUTPUT.status(&format!("Reading dependencies from {}", input));
    }
    debug!("Reading dependencies from {}", input);
    let df: File = File::open(input).map_err(|e| format!("Cannot read {}: {}", input, e))?;
    parse_description_paragraph(df)
}

/// Parse a single-paragraph DCF document (e.g. a `DESCRIPTION` file's
/// content) from any [`std::io::Read`], the shared body behind
/// [`read_description_paragraph`] (path-based) and a git/GitHub dependency's
/// fetched content (in-memory, via [`fetch_and_read_git_package`]).
pub(crate) fn parse_description_paragraph<R: std::io::Read>(
    reader: R,
) -> Result<deb822_fast::Paragraph, Box<dyn Error>> {
    let desc = parse_dcf_reader(reader)?;

    if desc.is_empty() {
        bail!("Empty DESCRIPTION file");
    }

    if desc.len() > 1 {
        bail!("Invalid DESCRIPTION file, empty lines are not allowed");
    }

    let paragraph = desc.iter().next().unwrap().clone();
    Ok(paragraph)
}

/// Read the project's `rproj.toml` manifest from `root`, the project
/// directory.
pub(crate) fn proj_read_manifest(root: &Path) -> Result<Rproj, Box<dyn Error>> {
    let path = root.join(RPROJ_MANIFEST_FILE);
    if !path.exists() {
        bail!(
            "{} not found, run `rig proj init` first",
            RPROJ_MANIFEST_FILE
        );
    }

    let manifest: Rproj = toml::from_str(&fs::read_to_string(path)?)
        .map_err(|e| format!("Cannot parse {}: {}", RPROJ_MANIFEST_FILE, e))?;
    if let Err(e) = manifest.check_repositories() {
        bail!("Invalid {}: {}", RPROJ_MANIFEST_FILE, e);
    }
    Ok(manifest)
}

/// Read the project's `rproj.toml` manifest from `root`, or return `None` if
/// there is no manifest. A project can be detected from an `rproj.lock` or an
/// `.rvenv` directory alone, so a missing manifest is not always an error, and
/// this is the variant for the callers that can do without one. A manifest that
/// exists but does not parse still fails.
pub(crate) fn proj_read_manifest_opt(root: &Path) -> Result<Option<Rproj>, Box<dyn Error>> {
    if !root.join(RPROJ_MANIFEST_FILE).exists() {
        return Ok(None);
    }
    Ok(Some(proj_read_manifest(root)?))
}

/// Read the project's `rproj.toml` manifest and return its name, version and
/// dependencies, with the soft dependencies dropped unless `dev`. The manifest
/// is read from `root`, the project directory.
pub(crate) fn proj_read_manifest_deps(
    root: &Path,
    dev: bool,
) -> Result<(String, RPackageVersion, PackageDependencies), Box<dyn Error>> {
    OUTPUT.status(&format!(
        "Reading dependencies from {}",
        RPROJ_MANIFEST_FILE
    ));
    let manifest = proj_read_manifest(root)?;

    let deps = manifest.to_dep_version_specs(dev)?;
    let version = RPackageVersion::from_str(&manifest.project.version)?;
    Ok((manifest.project.name, version, deps))
}

/// [`proj_read_manifest_deps`], plus the manifest's git/GitHub/GitLab-sourced
/// dependencies (see [`crate::rproj::Rproj::git_dependencies`]), for
/// `rig proj tree`, which needs them to resolve a remote package met while
/// walking the tree the same way [`register_git_sources`] does for a solve.
#[allow(clippy::type_complexity)]
fn proj_read_manifest_deps_with_remotes(
    root: &Path,
    dev: bool,
) -> Result<
    (
        String,
        RPackageVersion,
        PackageDependencies,
        Vec<(String, DepTable)>,
    ),
    Box<dyn Error>,
> {
    OUTPUT.status(&format!(
        "Reading dependencies from {}",
        RPROJ_MANIFEST_FILE
    ));
    let manifest = proj_read_manifest(root)?;

    let deps = manifest.to_dep_version_specs(dev)?;
    let version = RPackageVersion::from_str(&manifest.project.version)?;
    let git_deps = manifest.git_dependencies(root);
    Ok((manifest.project.name, version, deps, git_deps))
}

/// What one solve is rooted at: a plain project, or every member of a
/// workspace.
#[derive(Debug)]
pub(crate) struct ProjectSolve {
    /// The member directories, the workspace root first. A plain project has
    /// exactly one entry, its own directory.
    pub members: Vec<PathBuf>,
    /// The solver roots, in the same order as `members`.
    pub roots: Vec<SolveRoot>,
    /// For a plain (non-workspace) project whose own type is "package": a
    /// root, under the project's own real name and version, so a dependency
    /// on that name resolves to the project itself instead of CRAN/PPM. See
    /// [`register_roots`]. Workspace members already get this via `roots`,
    /// under their own real names, so this is always `None` for a workspace.
    pub self_alias: Option<SolveRoot>,
    /// Every root's dependencies in one set, for the decisions taken once for
    /// the whole solve: which R version to solve for, and which packages the
    /// non-dev subset of the lockfile needs.
    pub merged: PackageDependencies,
    /// Every member's dependency groups, merged by name: `"main"` for the
    /// hard dependencies, plus every `[dependency-groups.*]` name
    /// (`include-groups` resolved), each mapped to its effective dependency
    /// names. Used after the solve to tag each locked package with the
    /// group(s) that need it. Kept separate from [`Self::extra_roots`] so
    /// `rig proj sync`'s `--group`/`--all-groups` and `--extra`/`--all-extras`
    /// mean different things.
    pub group_roots: HashMap<String, Vec<String>>,
    /// Every member's `[optional-dependencies.*]` extras, merged by name,
    /// each mapped to its direct dependency names. See [`Self::group_roots`].
    pub extra_roots: HashMap<String, Vec<String>>,
    /// Every member's git/GitHub-sourced dependencies, merged, see
    /// [`Rproj::git_dependencies`]. Fetched and registered with the solver by
    /// [`register_git_sources`] before it runs.
    pub git_deps: Vec<(String, crate::rproj::DepTable)>,
    /// The names of the `path` dependencies that every member's manifest
    /// gives as a relative path, see [`relative_local_paths`].
    pub relative_paths: HashSet<String>,
    /// The root manifest's `exclude-newer` setting, see
    /// [`Rproj::exclude_newer`], or if it has none, the user setting, see
    /// [`Rproj::exclude_newer_or_config`]. A workspace takes it from its root
    /// only.
    pub exclude_newer: Option<ExcludeNewerSpec>,
    /// Whether `exclude_newer` comes from the manifest, not from the user
    /// setting. [`lock_fits_manifest`] only checks the lock against it then.
    pub exclude_newer_in_manifest: bool,
    /// The root manifest's repositories, see [`ProjRepos`], with the
    /// dependency pins of every member. A workspace takes the repositories
    /// from its root only.
    pub repos: ProjRepos,
    /// The root manifest's `prefer-binary` setting, see
    /// [`Rproj::prefer_binary`], or if it has none, the user setting, see
    /// [`Rproj::prefer_binary_or_config`]. A workspace takes it from its root
    /// only.
    pub prefer_binary: Option<usize>,
    /// Whether `prefer_binary` comes from the manifest, see
    /// [`Self::exclude_newer_in_manifest`].
    pub prefer_binary_in_manifest: bool,
    /// The root manifest's `platforms` setting, see [`Rproj::platforms`]. A
    /// workspace takes it from its root only.
    pub platforms: Option<Vec<String>>,
    /// The root manifest's `r-versions` setting, see [`Rproj::r_versions`].
    /// A workspace takes it from its root only.
    pub r_versions: Option<Vec<String>>,
}

impl ProjectSolve {
    /// The names of the packages the project itself provides: the project's
    /// own package, or every workspace member. A `Remotes:` entry naming one
    /// of these is not fetched, see [`resolve_git_sources`].
    pub(crate) fn own_packages(&self) -> HashSet<String> {
        self.roots
            .iter()
            .chain(self.self_alias.as_ref())
            .map(|r| r.name.clone())
            .filter(|name| name != PROJECT_ROOT_PKG)
            .collect()
    }
}

/// Read the project or workspace rooted at `root` and turn it into the roots
/// of one solve.
///
/// `root` is a workspace root if its manifest has a `[workspace]` with
/// members, in which case every member is read, its `{ workspace = true }`
/// dependencies are resolved against the root's `[workspace.dependencies]`
/// (see [`Rproj::inherit_workspace_deps`]), and each becomes a root of the
/// solve under its own name and version. Otherwise this is one plain project,
/// and the single root is the synthetic one the solver has always used.
pub(crate) fn proj_read_solve_roots(root: &Path) -> Result<ProjectSolve, Box<dyn Error>> {
    let manifest = proj_read_manifest(root)?;
    let ws = match &manifest.workspace {
        Some(ws) if !ws.members.is_empty() => ws,
        _ => {
            OUTPUT.status(&format!(
                "Reading dependencies from {}",
                RPROJ_MANIFEST_FILE
            ));
            let deps = manifest.to_dep_version_specs(true)?;
            let group_roots = manifest.main_and_group_roots()?;
            let extra_roots = manifest.optional_dependency_roots();
            let git_deps = manifest.git_dependencies(root);
            let relative_paths = manifest.relative_path_dependencies().into_iter().collect();
            // Same name/base-package restriction as a workspace member (see
            // below): it would be nonsense for the project's own name to
            // shadow R or a base package in the registry.
            let name = &manifest.project.name;
            let self_alias = if manifest.project.is_package()
                && name != "R"
                && !BASE_PKGS.contains(&name.as_str())
            {
                Some(SolveRoot {
                    name: name.clone(),
                    version: RPackageVersion::from_str(&manifest.project.version)?,
                    deps: deps.clone(),
                })
            } else {
                None
            };
            return Ok(ProjectSolve {
                members: vec![root.to_path_buf()],
                roots: vec![SolveRoot::project(deps.clone())?],
                self_alias,
                merged: deps,
                group_roots,
                extra_roots,
                git_deps,
                relative_paths,
                exclude_newer: manifest.exclude_newer_or_config()?,
                exclude_newer_in_manifest: manifest.exclude_newer()?.is_some(),
                repos: ProjRepos::from_manifest(&manifest)?,
                prefer_binary: manifest.prefer_binary_or_config()?,
                prefer_binary_in_manifest: manifest.sets_prefer_binary(),
                platforms: manifest.platforms()?,
                r_versions: manifest.r_versions()?,
            });
        }
    };

    let dirs = workspace_members(root, ws)?;
    OUTPUT.status(&format!(
        "Reading dependencies from {} workspace {}",
        dirs.len(),
        if dirs.len() == 1 { "member" } else { "members" }
    ));

    let mut roots: Vec<SolveRoot> = vec![];
    let mut merged = PackageDependencies {
        dependencies: vec![],
    };
    let mut group_roots: HashMap<String, Vec<String>> = HashMap::new();
    let mut extra_roots: HashMap<String, Vec<String>> = HashMap::new();
    let mut seen: HashMap<String, PathBuf> = HashMap::new();
    let mut git_deps: Vec<(String, crate::rproj::DepTable)> = vec![];
    let mut relative_paths: HashSet<String> = HashSet::new();
    let mut pins: BTreeMap<String, String> = BTreeMap::new();

    for dir in &dirs {
        let mut member = proj_read_manifest(dir)?;
        member.inherit_workspace_deps(ws, &dir.join(RPROJ_MANIFEST_FILE))?;
        // One library, one set of repositories to fill it from, so the
        // workspace root's `[[repository]]` is the workspace's. A member that
        // declares its own -- `rig proj import` writes them from a
        // DESCRIPTION -- is warned about rather than rejected, so that
        // importing a package into a workspace still works.
        if dir != root && !member.repository.is_empty() {
            let msg = format!(
                "Ignoring the repositories of workspace member {}, a \
                 workspace uses the ones in its root {}",
                dir.display(),
                RPROJ_MANIFEST_FILE
            );
            OUTPUT.warn(&msg);
        }
        let name = member.project.name.clone();
        git_deps.extend(member.git_dependencies(dir));
        relative_paths.extend(member.relative_path_dependencies());
        for (pkg, repo) in member.repository_pins()? {
            match pins.get(&pkg) {
                Some(other) if !other.eq_ignore_ascii_case(&repo) => bail!(
                    "Dependency `{}` is pinned to two repositories in the workspace, \
                     `{}` and `{}`",
                    pkg,
                    other,
                    repo
                ),
                _ => {
                    pins.insert(pkg, repo);
                }
            }
        }

        // The solver equates R and the base packages with the R version
        // itself, so a member of one of those names would be resolved against
        // R's version rather than its own.
        if name == "R" || BASE_PKGS.contains(&name.as_str()) {
            bail!(
                "Workspace member {} is called `{}`, which is R itself or one \
                 of the packages that come with it",
                dir.display(),
                name
            );
        }
        if let Some(previous) = seen.insert(name.clone(), dir.to_path_buf()) {
            bail!(
                "Two workspace members are called `{}`: {} and {}",
                name,
                previous.display(),
                dir.display()
            );
        }

        let deps = member.to_dep_version_specs(true)?;
        merged.append(&mut deps.clone());
        for (group_name, names) in member.main_and_group_roots()? {
            group_roots.entry(group_name).or_default().extend(names);
        }
        for (extra_name, names) in member.optional_dependency_roots() {
            extra_roots.entry(extra_name).or_default().extend(names);
        }
        roots.push(SolveRoot {
            name,
            version: RPackageVersion::from_str(&member.project.version)?,
            deps,
        });
    }

    // Every member's requirement on the same package, in one entry: this is
    // what makes the merged `R` requirement the intersection of the members'.
    merged.simplify();

    let mut repos = ProjRepos::from_manifest(&manifest)?;
    repos.set_pins(pins);

    Ok(ProjectSolve {
        members: dirs,
        roots,
        self_alias: None,
        merged,
        group_roots,
        extra_roots,
        git_deps,
        relative_paths,
        exclude_newer: manifest.exclude_newer_or_config()?,
        exclude_newer_in_manifest: manifest.exclude_newer()?.is_some(),
        repos,
        prefer_binary: manifest.prefer_binary_or_config()?,
        prefer_binary_in_manifest: manifest.sets_prefer_binary(),
        platforms: manifest.platforms()?,
        r_versions: manifest.r_versions()?,
    })
}

/// Parse dependencies from the project manifest and print them out
fn sc_proj_deps(
    args: &ArgMatches,
    projargs: &ArgMatches,
    mainargs: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    let dev = args.get_flag("dev");
    let json = args.get_flag("json") || projargs.get_flag("json") || mainargs.get_flag("json");
    let (name, version, pkg_deps) = proj_read_manifest_deps(Path::new("."), dev)?;

    if args.get_flag("recursive") {
        let manifest = proj_read_manifest(Path::new("."))?;
        let (repos, filter) = default_r_proj_repos(&ProjRepos::for_args(&manifest, args)?);
        return proj_deps_recursive(&name, &version, &pkg_deps, &repos, filter, json);
    }

    let mut deps = pkg_deps.dependencies.clone();

    // Sort by dependency type first, then by package name
    deps.sort_by(|a, b| {
        // Put "R" first, always
        if a.name == "R" && b.name != "R" {
            return std::cmp::Ordering::Less;
        }
        if a.name != "R" && b.name == "R" {
            return std::cmp::Ordering::Greater;
        }
        // Original sort: by type first, then by package name
        let a_types = a
            .types
            .iter()
            .map(|t| t.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let b_types = b
            .types
            .iter()
            .map(|t| t.to_string())
            .collect::<Vec<_>>()
            .join(", ");
        a_types.cmp(&b_types).then_with(|| a.name.cmp(&b.name))
    });

    if json {
        println!("[");
        let num = deps.len();
        for (i, pkg) in deps.iter().enumerate() {
            let mut cst: String = "".to_string();
            for (i, cs) in pkg.constraints.iter().enumerate() {
                if i > 0 {
                    cst += ", ";
                }
                cst += &format!("{} {}", cs.constraint_type, cs.version);
            }
            println!(" {{");
            let comma = if cst.is_empty() { "" } else { ", " };
            // TODO: should this be an array? Probably
            let types_str = pkg
                .types
                .iter()
                .map(|t| t.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            println!("     \"types\": \"{}\",", types_str);
            println!("     \"package\": \"{}\"{}", pkg.name, comma);
            if !cst.is_empty() {
                println!("     \"version\": \"{}\"", cst)
            }
            println!("  }}{}", if i == num - 1 { "" } else { "," });
        }
        println!("]");
    } else {
        print_header(&name, &version, &dep_count(deps.len()), false);
        if deps.is_empty() {
            return Ok(());
        }
        println!();

        let mut tab: Table = Table::new("{:<}   {:<}   {:<}");
        tab.add_row(row!("Package", "Type", "Requires"));
        tab.add_heading("-------------------------------------------------------");
        for dep in deps {
            let mut cst: String = "".to_string();
            for (i, cs) in dep.constraints.iter().enumerate() {
                if i > 0 {
                    cst += ", ";
                }
                cst += &format!("{} {}", cs.constraint_type, cs.version);
            }
            tab.add_row(row!(dep.name, type_list(&dep.types), cst));
        }

        print!("{}", tab);
    }

    Ok(())
}

/// The transitive dependency closure of a project, in the same table
/// `rig pkg deps --recursive` prints.
///
/// The soft dependencies were already dropped by [`proj_read_manifest_deps`]
/// unless `--dev` was given, so the walk takes the manifest's dependencies as
/// they are; below the project itself it only ever follows hard dependencies.
fn proj_deps_recursive(
    name: &str,
    version: &RPackageVersion,
    deps: &PackageDependencies,
    repos: &[PkgRepo],
    filter: RepoFilter,
    json: bool,
) -> Result<(), Box<dyn Error>> {
    let loader = DbSourcePackageLoader::new_for_repos(repos)?.with_repo_filter(filter);
    let (rows, num_direct) = walk_deps(&loader, name, &deps.dependencies, true);

    if json {
        print_deps_json(&rows, true)?;
    } else {
        print_deps_recursive(name, version, num_direct, &rows);
    }

    Ok(())
}

/// The transitive dependency closure of a project, as the tree
/// `rig pkg tree` prints for a package.
///
/// The same closure [`proj_deps_recursive`] lists in a flat table, so the two
/// read the manifest the same way and follow the same edges; only the layout
/// differs.
///
/// `--why` prints that closure inverted, rooted at the named package, so it
/// covers the same edges the other way around.
fn sc_proj_tree(
    args: &ArgMatches,
    projargs: &ArgMatches,
    mainargs: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    let dev = args.get_flag("dev");
    let no_base = args.get_flag("no-base");
    let why = args.get_one::<String>("why").map(|s| s.as_str());
    let json = args.get_flag("json") || projargs.get_flag("json") || mainargs.get_flag("json");
    let (name, version, pkg_deps, git_deps) =
        proj_read_manifest_deps_with_remotes(Path::new("."), dev)?;

    let manifest = proj_read_manifest(Path::new("."))?;
    let (repos, filter) = default_r_proj_repos(&ProjRepos::for_args(&manifest, args)?);
    proj_tree(
        &name,
        &version,
        &pkg_deps.dependencies,
        git_deps.into_iter().collect(),
        &repos,
        filter,
        dev,
        no_base,
        why,
        json,
    )
}

/// The repositories of a project for the commands that do not solve for a
/// particular R version, `rig proj deps --recursive` and `rig proj tree`:
/// with the Bioconductor release of the default R version, see
/// [`default_r_feeds`].
fn default_r_proj_repos(repos: &ProjRepos) -> (Vec<PkgRepo>, RepoFilter) {
    let bioc_version = default_r_feeds(&repos.bioc_setting())
        .into_iter()
        .find_map(|f| match f.repo {
            RepoId::Bioc(v) => Some(v),
            _ => None,
        });
    (
        repos.pkg_repos(bioc_version.as_deref()),
        repos.repo_filter(bioc_version.as_deref()),
    )
}

/// Whether `r_version` is a plain numeric version, e.g. `4.5` or `4.5.1`, as
/// opposed to the name of an installed R, e.g. `devel` or `4.0.5-x86_64`.
fn is_numeric_r_version(r_version: &str) -> bool {
    !r_version.is_empty()
        && r_version
            .split('.')
            .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
}

/// Turns a symbolic, installed R name (e.g. `"devel"`, `"next"`,
/// `"4.0.5-x86_64"`) into the numeric R version P3M's binary repo paths need.
/// Plain numeric versions are passed through unchanged.
fn resolve_binary_target_r_version(r_version: &str) -> Result<String, Box<dyn Error>> {
    if is_numeric_r_version(r_version) {
        return Ok(r_version.to_string());
    }
    match find_installed(r_version)? {
        Some(name) => get_r_version_data_version(&name),
        None => Ok(r_version.to_string()),
    }
}

/// The arch of the installed R `r_version` names, from its `R_PLATFORM`, or
/// `None` for an R that is not installed. An x86_64 R on an arm64 machine
/// needs x86_64 binaries, not the host's, and an aarch64 R needs aarch64
/// binaries even from an x86_64 build of rig. A plain numeric version can
/// name an installed R too: that is how Windows names them, e.g. `4.6.1`.
fn installed_r_arch(r_version: &str) -> Option<&'static str> {
    let name = find_installed(r_version).ok()??;
    let binary = sc_get_list_details()
        .ok()?
        .into_iter()
        .find(|v| v.name == name)?
        .binary?;
    let platform = r_platform(&binary)?;
    normalize_arch(platform.split('-').next()?)
}

/// The Bioconductor release a solve for `r_version` uses with `bioc`, see
/// [`BiocSetting::bioc_version`]. `r_version` may be a symbolic, installed R
/// name, like for [`sc_proj_solve_deps`].
fn solve_bioc_version(bioc: &BiocSetting, r_version: &str, cutoff: Option<&str>) -> Option<String> {
    let r_version = resolve_binary_target_r_version(r_version).ok()?;
    bioc.bioc_version(&r_version, cutoff)
}

/// The P3M build target to resolve binary packages for.
///
/// `--platform source` means "source only", and so does a platform P3M has no
/// binaries for. Not being able to look up P3M's targets at all is an error:
/// falling back to source packages silently would produce a lockfile that does
/// not say what the caller asked for. Use `--platform source` to ask for that.
pub(crate) fn proj_binary_target(
    platform: Option<&String>,
    r_version: &str,
) -> Result<Option<BinaryTarget>, Box<dyn Error>> {
    let (target, note) = proj_binary_target_quiet(platform, r_version)?;
    if let Some(note) = note {
        note.report();
    }
    Ok(target)
}

/// [`proj_binary_target`] without the "no binary packages" warning and the
/// "generic Linux binaries" message.
///
/// Instead of printing them, it returns them, for callers that resolve
/// several targets at once ([`proj_lock`]): every R version they resolve the
/// platform for would repeat the same message, so they collect them and
/// print each one once.
pub(crate) fn proj_binary_target_quiet(
    platform: Option<&String>,
    r_version: &str,
) -> Result<(Option<BinaryTarget>, Option<TargetNote>), Box<dyn Error>> {
    // As the user spelled it, for messages.
    let spec = platform;
    let platform = match platform {
        Some(p) if p == "source" => {
            debug!("Solving for source packages only");
            return Ok((None, None));
        }
        Some(p) => parse_platform_string(p)?,
        None => {
            let mut platform = detect_platform()?;
            if let Some(arch) = installed_r_arch(r_version) {
                platform.arch = arch.to_string();
            }
            platform
        }
    };

    let r_version = &resolve_binary_target_r_version(r_version)?;

    let target = match BinaryTarget::detect(&platform, r_version) {
        Ok(target) => target,
        Err(err) => {
            debug!("Cannot look up binary package targets: {}", err);
            return Err(err).context(
                "Cannot look up binary package targets. \
                Use --platform source to solve for source packages only.",
            );
        }
    };

    let requested = || spec.cloned().unwrap_or_else(|| platform_string(&platform));
    let note = match &target {
        Some(target) => {
            debug!("Solving for binary target {}", target.name());
            // A specific distro P3M has no build for (or not for this arch)
            // gets the generic glibc build, see `PpmStatus::ppm_platform`. A
            // plain glibc Linux platform asks for exactly that.
            let specific = platform.distro.as_deref().is_some_and(|d| d != MANYLINUX);
            (specific && target.platform == MANYLINUX).then(|| TargetNote::Generic {
                requested: requested(),
                target: target.name(),
            })
        }
        None => Some(TargetNote::NoBinaries(requested())),
    };
    Ok((target, note))
}

/// Something worth telling the user about how a platform resolved to a
/// binary target, see [`proj_binary_target_quiet`].
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TargetNote {
    /// No binaries at all for this platform, source packages only.
    NoBinaries(String),
    /// No specific binaries for this platform, P3M's generic glibc build.
    Generic { requested: String, target: String },
}

impl TargetNote {
    pub(crate) fn report(&self) {
        match self {
            TargetNote::NoBinaries(name) => {
                let msg = format!("No binary packages for {}, using source packages", name);
                OUTPUT.warn(&msg);
            }
            TargetNote::Generic { requested, target } => {
                let msg = format!(
                    "No specific binary packages for {}, using generic Linux binaries ({})",
                    requested, target
                );
                OUTPUT.info(&msg);
            }
        }
    }
}

/// Solve the dependencies of one project for one R version and one binary
/// target, i.e. [`sc_proj_solve_deps`] for the callers that have a single
/// manifest and no workspace.
pub(crate) fn sc_proj_solve_project_deps(
    r_version: &str,
    deps: &PackageDependencies,
    target: Option<BinaryTarget>,
    prefer_binary: Option<usize>,
    report_status: bool,
    repos: &ProjRepos,
) -> Result<(RPackageRegistry, RegistrySolution), Box<dyn Error>> {
    let roots = [SolveRoot::project(deps.clone())?];
    let bioc_version = solve_bioc_version(&repos.bioc_setting(), r_version, None);
    let os_type = target.as_ref().map(BinaryTarget::os_type);
    sc_proj_solve_deps(
        r_version,
        &roots,
        None,
        &[],
        target,
        os_type,
        prefer_binary,
        None,
        &repos.pkg_repos(bioc_version.as_deref()),
        &repos.repo_filter(bioc_version.as_deref()),
        &SolvePins::default(),
        report_status,
    )
}

/// How the message about a package that is not available names the
/// repositories of a solve: `None` if they are CRAN, and maybe a
/// Bioconductor release, the solver's default message covers those. Also
/// the repository of every pinned package.
fn describe_solve_repos(
    repos: &[PkgRepo],
    filter: &RepoFilter,
) -> (Option<String>, HashMap<String, String>) {
    let name = |id: &RepoId| match id {
        RepoId::Cran => "CRAN".to_string(),
        RepoId::Bioc(v) => format!("Bioconductor {}", v),
        RepoId::Cranlike { name, .. } => name.clone(),
    };
    // An explicit repository only serves the packages pinned to it, so it
    // does not count for the others.
    let ids: Vec<RepoId> = repos
        .iter()
        .map(|r| r.repo_id())
        .filter(|id| !filter.explicit.contains(id))
        .collect();
    let default = ids.contains(&RepoId::Cran) && ids.iter().all(|id| !id.is_cranlike());
    let description = if default {
        None
    } else {
        // Several repositories may have the same name, e.g. P3M, which has
        // CRAN's extended metadata, and a plain CRAN entry. Name each once.
        let mut names: Vec<String> = vec![];
        for n in ids.iter().map(name) {
            if !names.iter().any(|m| m.eq_ignore_ascii_case(&n)) {
                names.push(n);
            }
        }
        Some(match names.split_last() {
            None => "any repository".to_string(),
            Some((last, [])) => last.clone(),
            Some((last, rest)) => format!("{} or {}", rest.join(", "), last),
        })
    };
    let pinned = filter
        .pins
        .iter()
        .map(|(pkg, ids)| {
            let repo = ids
                .first()
                .map(name)
                .unwrap_or_else(|| "Bioconductor".to_string());
            (pkg.clone(), repo)
        })
        .collect();
    (description, pinned)
}

/// What a solve keeps from an existing lock file, and the extra constraints
/// `--upgrade-package <pkg>@<version>` adds, see
/// [`RPackageRegistry::with_preferences`] and
/// [`RPackageRegistry::with_overrides`]. Empty for a fresh solve.
#[derive(Default)]
pub(crate) struct SolvePins {
    /// The version to pick for a package, if it is still allowed.
    pub preferred: HashMap<String, RPackageVersion>,
    /// Extra version constraints, for this solve only.
    pub overrides: PackageDependencies,
}

/// Solve the dependencies of every root in `roots` for one R version and one
/// binary target, in one solve, so that all of them end up satisfied by one
/// version of each package. A plain project has a single root; a workspace has
/// one per member (see [`register_roots`]).
///
/// `report_status` is for callers that solve several targets in parallel
/// ([`proj_lock`]): they print the status lines once for the whole batch, so
/// the per-solve lines here would only be N interleaved, unlabelled copies of
/// them. Single-target callers pass `true` and get the progress reported as
/// each phase starts. The log file gets the messages either way.
///
/// A private Package Manager instance may block package versions that its
/// metadata still lists. So after a solve rig asks the instance about the
/// picked packages, and solves again if one of the picked versions is
/// blocked, see [`crate::repos::blocks`].
#[allow(clippy::too_many_arguments)]
pub(crate) fn sc_proj_solve_deps(
    r_version: &str,
    roots: &[SolveRoot],
    self_alias: Option<&SolveRoot>,
    git_sources: &[ResolvedGitSource],
    target: Option<BinaryTarget>,
    os_type: Option<OsType>,
    prefer_binary: Option<usize>,
    exclude_newer: Option<&str>,
    repos: &[PkgRepo],
    filter: &RepoFilter,
    pins: &SolvePins,
    report_status: bool,
) -> Result<(RPackageRegistry, RegistrySolution), Box<dyn Error>> {
    let check_blocks =
        crate::repos::blocks::enabled()? && repos.iter().any(|r| r.blocks().is_some());
    if check_blocks {
        // The direct dependencies are picked for sure, so ask about them
        // before the first solve.
        let git_names: HashSet<&str> = git_sources.iter().map(|s| s.name.as_str()).collect();
        let mut direct: Vec<String> = roots
            .iter()
            .flat_map(|root| root.deps.dependencies.iter().map(|d| d.name.clone()))
            .filter(|n| {
                n != "R" && !BASE_PKGS.contains(&n.as_str()) && !git_names.contains(n.as_str())
            })
            .collect();
        direct.sort();
        direct.dedup();
        crate::repos::blocks::prefetch(repos, &direct);
    }
    let mut round = 1;
    loop {
        let (reg, sol) = solve_deps_once(
            r_version,
            roots,
            self_alias,
            git_sources,
            target.clone(),
            os_type,
            prefer_binary,
            exclude_newer,
            repos,
            filter,
            pins,
            report_status,
        )?;
        let blocked = if check_blocks {
            newly_blocked(&reg, &sol, repos)?
        } else {
            vec![]
        };
        if blocked.is_empty() {
            record_r_universe_remotes(&reg, &sol);
            return Ok((reg, sol));
        }
        if round >= MAX_BLOCK_ROUNDS {
            bail!(
                "Cannot resolve dependencies for R {}: the repository blocks {}, \
                 and rig gave up after {} attempts",
                r_version,
                blocked.join(", "),
                round
            );
        }
        debug!(
            "Solving again, the repository blocks {}",
            blocked.join(", ")
        );
        round += 1;
    }
}

/// How many times [`sc_proj_solve_deps`] solves, at most, to avoid the
/// versions that the repositories block.
const MAX_BLOCK_ROUNDS: usize = 5;

/// Ask the private Package Manager repositories of the packages picked in
/// `solution` about their blocked versions, and return the picked versions
/// that are blocked, as `<package> <version>`, see
/// [`crate::repos::blocks`]. Empty if rig knew about all of them already:
/// then the solver did not pick a blocked version.
fn newly_blocked(
    reg: &RPackageRegistry,
    solution: &RegistrySolution,
    repos: &[PkgRepo],
) -> Result<Vec<String>, Box<dyn Error>> {
    use crate::repos::blocks::{cached_blocks, ensure_blocks_fresh, BlockSource};
    let mut picked: Vec<(BlockSource, String, RPackageVersion)> = vec![];
    for (pkg, ver) in solution.iter() {
        let Some(repo_id) = reg.artifact_repository(pkg, ver) else {
            continue;
        };
        for src in repos
            .iter()
            .filter(|r| r.repo_id() == repo_id)
            .filter_map(|r| r.blocks())
        {
            picked.push((src, pkg.clone(), ver.version.clone()));
        }
    }
    if picked.is_empty() {
        return Ok(vec![]);
    }
    let wanted: Vec<(BlockSource, String)> = picked
        .iter()
        .map(|(src, pkg, _)| (src.clone(), pkg.clone()))
        .collect();
    let mut conn = open_metadata_db()?;
    if ensure_blocks_fresh(&mut conn, &wanted) == 0 {
        return Ok(vec![]);
    }
    let mut blocked: Vec<String> = vec![];
    for (src, pkg, ver) in &picked {
        let is_blocked = cached_blocks(&conn, &src.key(), pkg)?
            .iter()
            .any(|(v, _)| RPackageVersion::from_str(v).is_ok_and(|v| &v == ver));
        let name = format!("{} {}", pkg, ver);
        if is_blocked && !blocked.contains(&name) {
            blocked.push(name);
        }
    }
    Ok(blocked)
}

/// One solve of [`sc_proj_solve_deps`].
#[allow(clippy::too_many_arguments)]
fn solve_deps_once(
    r_version: &str,
    roots: &[SolveRoot],
    self_alias: Option<&SolveRoot>,
    git_sources: &[ResolvedGitSource],
    target: Option<BinaryTarget>,
    os_type: Option<OsType>,
    prefer_binary: Option<usize>,
    exclude_newer: Option<&str>,
    repos: &[PkgRepo],
    filter: &RepoFilter,
    pins: &SolvePins,
    report_status: bool,
) -> Result<(RPackageRegistry, RegistrySolution), Box<dyn Error>> {
    debug!("Solving dependencies");

    // `r_version` may be a symbolic, installed R name (e.g. "devel", "next")
    // rather than a numeric version: resolve it before it reaches package
    // version comparisons, which expect numbers.
    let r_version = &resolve_binary_target_r_version(r_version)?;

    // The registry lazily loads each package's versions from the local database
    // (the full ALLPACKAGES histories of CRAN and the R version's
    // Bioconductor release) as the solver visits them, instead of preloading
    // the entire version history.
    // `rig pkg` passes the repositories of the R installation, `rig proj`
    // the project's, see `ProjRepos`. `filter` limits the repositories of
    // the packages pinned to one, and of the explicit repositories.
    // `os_type` hides the packages that do not work on the OS of the solve,
    // see the `OS_type` field. A source-only lock may be installed on any OS,
    // so it keeps them, and `rig proj sync` skips them instead.
    let loader = DbSourcePackageLoader::new_for_repos(repos)?
        .with_exclude_newer(exclude_newer.map(|c| c.to_string()))
        .with_repo_filter(filter.clone())
        .with_os_type(os_type);
    // A repository that failed to load is not searched.
    let repositories = loader.repositories();
    let repos: Vec<PkgRepo> = repos
        .iter()
        .filter(|r| repositories.contains(&r.repo_id()))
        .cloned()
        .collect();
    let (repos_description, pinned) = describe_solve_repos(&repos, filter);
    let feeds = PkgRepo::feeds(&repos);
    let cranlike = PkgRepo::cranlike(&repos);
    let mirrors: HashMap<RepoId, String> = feeds
        .iter()
        .filter_map(|f| f.mirror.clone().map(|m| (f.repo.clone(), m)))
        .collect();
    let feed_names: HashMap<RepoId, String> = feeds
        .iter()
        .filter_map(|f| f.name.clone().map(|n| (f.repo.clone(), n)))
        .collect();
    let r_universes: HashSet<RepoId> = cranlike
        .iter()
        .filter(|r| r.protocol == CranlikeProtocol::RUniverse)
        .map(|r| r.repo_id())
        .collect();
    let bioc_version = feeds.iter().find_map(|f| match &f.repo {
        RepoId::Bioc(v) => Some(v.clone()),
        _ => None,
    });
    // Binary builds are candidates alongside the source tarball, so that the
    // `LinkingTo` versions a build was compiled against become constraints the
    // solver can backtrack over. Their P3M indices are fetched lazily too, one
    // request per package the solve visits. CRAN-like repositories have one
    // binary index each.
    // A `ppm-cran-extended-offline` feed has no binary index; its binaries
    // come from asking PPM about each build, see `OfflineBinaryLoader`.
    // A Package Manager Git or local repository has its own loader, for the binaries
    // in the snapshots of its versions, instead of the `latest` ones.
    let (ppm_git, plain): (Vec<CranlikeRepo>, Vec<CranlikeRepo>) = cranlike
        .iter()
        .cloned()
        .partition(|r| r.protocol == CranlikeProtocol::PpmApi && r.ppm.is_some());
    let binaries: Option<Box<dyn BinaryIndexLoader>> = target.map(|t| {
        let mut loaders: Vec<Box<dyn BinaryIndexLoader>> =
            vec![Box::new(P3mBinaryLoader::new_for(t.clone(), &feeds))];
        if feeds.iter().any(|f| f.offline.is_some()) {
            let offline = OfflineBinaryLoader::new_for(t.clone(), &feeds);
            if !offline.is_empty() {
                loaders.push(Box::new(offline));
            }
        }
        if !ppm_git.is_empty() {
            loaders.push(Box::new(PpmGitBinaryLoader::new_for(t.clone(), &ppm_git)));
        }
        if !plain.is_empty() {
            loaders.push(Box::new(CranlikeBinaryLoader::new_for(t, &plain)));
        }
        if loaders.len() == 1 {
            loaders.pop().unwrap()
        } else {
            Box::new(ChainedBinaryLoader::new(loaders))
        }
    });
    let reg: RPackageRegistry = RPackageRegistry::with_loaders(Box::new(loader), binaries)
        .with_bioc_version(bioc_version)
        .with_repo_description(repos_description, pinned)
        .with_mirrors(mirrors)
        .with_feed_names(feed_names)
        .with_r_universes(r_universes)
        .prefer_binary(prefer_binary)
        .with_preferences(pins.preferred.clone())
        .with_overrides(&pins.overrides);

    let (root_pkg, root_version) = register_roots(&reg, roots, self_alias)?;

    if !git_sources.is_empty() {
        if report_status {
            OUTPUT.status("Registering git/GitHub/URL package sources");
        }
        debug!("Registering git/GitHub/URL package sources");
        register_git_sources(&reg, git_sources);
    }

    // add R itself, for now a hardcoded version
    reg.add_package_version(
        "R".to_string(),
        RegistryPackageVersion::new("R", r_version)?,
        HashMap::with_hasher(rustc_hash::FxBuildHasher),
    );

    // add base packages, these are always available
    for bp in BASE_PKGS.iter() {
        reg.add_package_version(
            bp.to_string(),
            RegistryPackageVersion::new(bp, r_version)?,
            HashMap::with_hasher(rustc_hash::FxBuildHasher),
        );
    }

    // The binary indices are one HTTP request per package, and the solver would
    // otherwise make them one at a time, as it discovers each package. Fetch
    // them for the whole dependency closure up front instead, in parallel.
    if report_status {
        OUTPUT.status("Downloading binary package metadata");
    }
    debug!("Downloading binary package metadata");
    // A root is a local directory, or synthetic, so there is no binary index
    // to fetch for it, however many members depend on it. Same for a
    // git/URL/path-sourced package (`git_sources`, despite the name, covers
    // all three -- see `resolve_git_sources`): its version is already
    // resolved, so there is no repo binary index to fetch.
    let git_names: HashSet<&str> = git_sources.iter().map(|s| s.name.as_str()).collect();
    let mut direct: Vec<String> = roots
        .iter()
        .flat_map(|root| root.deps.dependencies.iter().map(|d| d.name.clone()))
        .filter(|name| !reg.is_local(name) && !git_names.contains(name.as_str()))
        .collect();
    direct.sort();
    direct.dedup();
    reg.prefetch_binaries(&direct);

    if report_status {
        OUTPUT.status("Solving dependencies");
    }
    let solution = resolve(&reg, root_pkg, root_version);

    match solution {
        Ok(sol) => Ok((reg, sol)),
        Err(e) => {
            // The target goes into the message here, where the platform is
            // known, so that a batch of parallel solves can report the failure
            // that aborts the command without having to append the target to
            // the end of a multi-line report.
            let msg = format!(
                "Cannot resolve dependencies for R {} / {}:\n{}",
                r_version,
                solve_platform_key(reg.binary_target()),
                format_solver_error(e, &reg)
            );
            // Parallel callers print the one failure that aborts the command
            // themselves; N copies of the same report would say less, not more.
            debug!("{}", msg);
            if report_status {
                report_solve_failure(&msg);
                bail!(ReportedError(msg))
            }
            bail!("{}", msg)
        }
    }
}

/// Look up where every package of the solution that comes from an
/// r-universe repository was built from, for the lock file, see
/// [`crate::repos::r_universe`]. A package that cannot be looked up is
/// locked without it, with a warning: it cannot be built from git if
/// r-universe replaces its file later.
fn record_r_universe_remotes(reg: &RPackageRegistry, solution: &RegistrySolution) {
    let mut found: Vec<(&String, &RegistryPackageVersion)> = vec![];
    let mut requests: Vec<RemoteRequest> = vec![];
    for (pkg, ver) in solution.iter() {
        let Some(RepoId::Cranlike { url, .. }) = reg
            .artifact_repository(pkg, ver)
            .filter(|r| reg.is_r_universe(r))
        else {
            continue;
        };
        // The sha256 of the file itself, which is not `RemoteHash` for a
        // binary package.
        let Some(sha256) = reg
            .artifact_url(pkg, ver)
            .and_then(|u| url_sha256(&u))
            .or_else(|| reg.artifact_sha256(pkg, ver))
        else {
            continue;
        };
        found.push((pkg, ver));
        requests.push(RemoteRequest {
            repo_url: url,
            package: pkg.clone(),
            version: ver.version.to_string(),
            sha256,
        });
    }
    if requests.is_empty() {
        return;
    }
    let remotes = lookup_remotes(&requests);
    for ((pkg, ver), (req, remote)) in found.into_iter().zip(requests.iter().zip(remotes)) {
        match remote {
            Some(remote) => reg.set_r_universe_remote(pkg, ver, remote),
            None => {
                let msg = format!(
                    "Cannot find the git commit of {} {} at {}, it cannot be installed \
                     once r-universe replaces this build",
                    req.package, req.version, req.repo_url
                );
                OUTPUT.warn(&msg);
            }
        }
    }
}

/// The identity of a git/GitHub dependency's *request* -- its URL, resolved
/// refspec (`None` meaning "just take the default branch tip"), and
/// subdirectory -- but not the commit it resolves to. Two `rig proj lock`
/// runs producing the same key for the same dependency are asking git the
/// same question, so [`existing_git_shas`] lets the second one skip asking
/// again. Deliberately excludes a `release = true` dependency, whose
/// `refspec` (the release tag) is only known after asking GitHub which
/// release is latest -- exactly the remote round trip being skipped, so it
/// can't be part of the key up front. [`existing_release_refs`] gives that
/// case its own sticky mechanism, keyed on URL and subdirectory alone.
pub(crate) type GitSourceKey = (String, Option<String>, Option<String>);

/// Read and parse the `rproj.lock` at `root`, if there is one and it's the
/// current lock format -- `None` for a first `rig proj lock`, or one
/// recovering from a corrupt or outdated lockfile, in which case every
/// target always resolves fresh, same as before any sticky-lock behavior
/// existed. Shared by [`existing_git_shas`] and [`existing_lock_satisfies`]
/// so a `proj_lock` run parses the file once instead of twice.
pub(crate) fn read_existing_lock(root: &Path) -> Option<RprojLock> {
    let text = fs::read_to_string(root.join(RPROJ_LOCK_FILE)).ok()?;
    let mut lock = RprojLock::parse(&text).ok()?;
    absolute_local_paths(&mut lock, root);
    Some(lock)
}

/// The `[tool.rig]` options a `rig proj lock` run solves with, given the effective
/// `exclude-newer` and `prefer-binary` settings and the options of the
/// existing lock, if any.
///
/// A relative span, e.g. `7 days`, keeps the cutoff day the existing lock
/// resolved it to, as long as the span itself is unchanged. Otherwise the
/// cutoff would move every day and the lock would never be reused. `--upgrade`
/// ignores the existing lock, so it resolves the span afresh.
pub(crate) fn resolve_lock_options(
    exclude_newer: Option<&ExcludeNewerSpec>,
    prefer_binary: Option<usize>,
    repos: &ProjRepos,
    existing: Option<&RprojLockOptions>,
) -> Result<RprojLockOptions, Box<dyn Error>> {
    let mut options = RprojLockOptions {
        prefer_binary,
        repositories: repos.lock_repositories(),
        ..Default::default()
    };
    let Some(spec) = exclude_newer else {
        return Ok(options);
    };
    match (spec.span(), existing) {
        (Some(span), Some(existing))
            if existing.exclude_newer_span.as_deref() == Some(span)
                && existing.exclude_newer.is_some() =>
        {
            options.exclude_newer = existing.exclude_newer.clone();
            options.exclude_newer_span = existing.exclude_newer_span.clone();
        }
        _ => {
            options.exclude_newer = Some(spec.cutoff()?);
            options.exclude_newer_span = spec.span().map(|s| s.to_string());
        }
    }
    Ok(options)
}

/// Every git/GitHub dependency's previously resolved commit, read from an
/// already-parsed `rproj.lock`, keyed by [`GitSourceKey`].
///
/// This is what lets an ordinary `rig proj lock` run reuse a pinned commit
/// without contacting the dependency's remote at all when its request is
/// unchanged, instead of re-fetching a possibly-moved branch/tag/PR every
/// time -- the same "a lockfile is sticky until you ask to upgrade" behavior
/// `Cargo.lock`/`uv.lock` have (see the `--upgrade` flag, which skips calling
/// this instead, forcing every git dependency to resolve fresh). The packages
/// in `skip`, the ones `--upgrade-package` names, are left out, so they
/// resolve fresh, too.
fn existing_git_shas(lock: &RprojLock, skip: &HashSet<String>) -> HashMap<GitSourceKey, String> {
    let mut map = HashMap::new();
    for target in &lock.targets {
        for pkg in &target.packages {
            if !pkg.metadata.contains_key(REMOTE_TYPE_FIELD) || skip.contains(&pkg.package) {
                continue;
            }
            let url = pkg.metadata.get(crate::install::REMOTE_URL_FIELD);
            let sha = pkg.metadata.get(crate::install::REMOTE_SHA_FIELD);
            let (Some(url), Some(sha)) = (url, sha) else {
                continue;
            };
            let refspec = pkg.metadata.get(crate::install::REMOTE_REF_FIELD).cloned();
            let subdir = pkg.metadata.get(REMOTE_SUBDIR_FIELD).cloned();
            map.insert((url.clone(), refspec, subdir), sha.clone());
        }
    }
    map
}

/// Every `release = true` dependency's previously resolved tag and commit,
/// read from an already-parsed `rproj.lock`, keyed by (URL, subdirectory) --
/// unlike [`existing_git_shas`]'s [`GitSourceKey`], not by refspec, since a
/// release dependency's refspec (the release tag) is only known after
/// resolving "whatever is latest" against the remote, which is exactly what
/// this lets an ordinary `rig proj lock` run skip: reuse the previously
/// resolved tag as-is instead of asking GitHub which release is latest every
/// time. `--upgrade` skips calling this, same as [`existing_git_shas`], so a
/// release dependency always re-resolves to whatever is actually latest.
/// `skip` is the same as for [`existing_git_shas`].
fn existing_release_refs(
    lock: &RprojLock,
    skip: &HashSet<String>,
) -> HashMap<(String, Option<String>), (String, String)> {
    let mut map = HashMap::new();
    for target in &lock.targets {
        for pkg in &target.packages {
            if !pkg.metadata.contains_key(REMOTE_TYPE_FIELD) || skip.contains(&pkg.package) {
                continue;
            }
            let url = pkg.metadata.get(crate::install::REMOTE_URL_FIELD);
            let sha = pkg.metadata.get(crate::install::REMOTE_SHA_FIELD);
            let refspec = pkg.metadata.get(crate::install::REMOTE_REF_FIELD);
            let (Some(url), Some(sha), Some(refspec)) = (url, sha, refspec) else {
                continue;
            };
            let subdir = pkg.metadata.get(REMOTE_SUBDIR_FIELD).cloned();
            map.insert((url.clone(), subdir), (refspec.clone(), sha.clone()));
        }
    }
    map
}

/// Whether an existing lock `target` still satisfies the manifest's current
/// direct dependencies, without solving anything: every name in
/// `direct_deps` must be pinned in `target`, at a version satisfying its
/// requirement (skipped for a git/GitHub-sourced entry -- those aren't
/// versioned by the manifest, just named), and `target.direct_dependencies`
/// -- the fingerprint recorded the last time this target was actually
/// solved -- must name exactly the same set of packages, so an added or
/// removed manifest dependency always forces a real solve.
fn lock_target_satisfies(target: &RprojLockTarget, direct_deps: &[DepVersionSpec]) -> bool {
    let fingerprint: HashSet<&str> = target
        .direct_dependencies
        .iter()
        .map(|d| d.name.as_str())
        .collect();
    let wanted: HashSet<&str> = direct_deps.iter().map(|d| d.name.as_str()).collect();
    if fingerprint != wanted {
        return false;
    }

    let packages: HashMap<&str, &RprojLockPackage> = target
        .packages
        .iter()
        .map(|p| (p.package.as_str(), p))
        .collect();

    for dep in direct_deps {
        let Some(pkg) = packages.get(dep.name.as_str()) else {
            return false;
        };
        if pkg.metadata.contains_key(REMOTE_TYPE_FIELD) {
            continue;
        }
        match dep.satisfies(&pkg.version) {
            Ok(true) => {}
            _ => return false,
        }
    }
    true
}

/// Whether every git/GitHub-sourced dependency `resolve_git_sources` just
/// resolved for this target matches what the candidate lock `target` already
/// has pinned -- same URL, ref and commit. A mismatch (a moved branch/PR, a
/// changed `git =`/`ref =`/subdir, or a brand-new git dependency) means the
/// target's git portion is stale and it needs a real solve, even if
/// [`lock_target_satisfies`] passed for its CRAN/PPM dependencies.
fn lock_target_git_sources_fresh(
    target: &RprojLockTarget,
    git_sources: &[ResolvedGitSource],
) -> bool {
    let packages: HashMap<&str, &RprojLockPackage> = target
        .packages
        .iter()
        .map(|p| (p.package.as_str(), p))
        .collect();

    for source in git_sources {
        let Some(pkg) = packages.get(source.name.as_str()) else {
            // Not every resolved git source is necessarily a direct
            // dependency of this project (a `Remotes:` dependency reached
            // transitively might not have made it into a given target at
            // all), so a resolved source absent from this target's packages
            // isn't by itself a mismatch.
            continue;
        };
        let url = pkg.metadata.get(crate::install::REMOTE_URL_FIELD);
        let sha = pkg.metadata.get(crate::install::REMOTE_SHA_FIELD);
        let refspec = pkg.metadata.get(crate::install::REMOTE_REF_FIELD);
        let subdir = pkg.metadata.get(REMOTE_SUBDIR_FIELD);
        if url != Some(&source.git_source.url)
            || sha != Some(&source.git_source.sha)
            || refspec != source.git_source.ref_.as_ref()
            || subdir != source.git_source.subdir.as_ref()
        {
            return false;
        }
    }
    true
}

/// Whether `target`'s own recorded project-package entry (if any) still
/// matches the project's current name, version and content digest -- the
/// project-specific half of "is this lock target still fresh", alongside
/// [`lock_target_satisfies`]/[`lock_target_git_sources_fresh`]'s CRAN/git
/// checks. `self_alias: None` (not a package project, or a workspace, see
/// `ProjectSolve::self_alias`) trivially always passes: there is no project
/// entry to go stale. `self_sha` is the project's current content digest
/// (`compute_dir_stat_digest`), recomputed once per `rig proj lock` run the
/// same way `git_sources` resolves a real `path` dependency's digest fresh
/// every time. The entry's `sources` must also be the `file://` URL of
/// `root_abs`, see [`project_source_url`], so a lock written before it was
/// recorded is updated.
fn project_entry_fresh(
    target: &RprojLockTarget,
    self_alias: Option<&SolveRoot>,
    root_abs: &Path,
    self_sha: Option<&String>,
) -> bool {
    let Some(alias) = self_alias else {
        return true;
    };
    let Some(pkg) = target.packages.iter().find(|p| p.is_project) else {
        return false;
    };
    pkg.package == alias.name
        && pkg.version == alias.version.to_string()
        && pkg.metadata.get(REMOTE_SHA_FIELD) == self_sha
        && pkg.sources == project_sources(root_abs)
}

/// The `file://` URL of the project root `root_abs`, e.g.
/// `file:///home/user/mypkg/`. `None` if `root_abs` is not absolute.
fn project_source_url(root_abs: &Path) -> Option<String> {
    reqwest::Url::from_directory_path(root_abs)
        .ok()
        .map(|url| url.to_string())
}

/// The `sources` of the project's own lock entry: its `file://` URL, see
/// [`project_source_url`].
fn project_sources(root_abs: &Path) -> Vec<String> {
    project_source_url(root_abs).into_iter().collect()
}

/// Record the local packages of `lock` the way `rproj.lock` keeps them: the
/// project's own package as `.`, and every `path` dependency in `relative`,
/// the ones the manifest gives as a relative path, relative to `root`, the
/// directory of `rproj.lock`, see [`LockSource::Local`]. A `path` the
/// manifest gives as absolute stays absolute. `uv.lock` does the same. So the
/// lock file does not change when the project is moved, or checked out
/// elsewhere with its local packages in the same place relative to it.
///
/// In memory every local path is absolute, so the rest of rig never has to
/// know where the lock file is: this runs right before `rig proj lock` writes
/// the lock, and [`absolute_local_paths`] right after reading it.
fn relative_local_paths(lock: &mut RprojLock, root: &Path, relative: &HashSet<String>) {
    for pkg in lock
        .targets
        .iter_mut()
        .flat_map(|t| t.packages.iter_mut())
        .filter(|p| p.is_project || relative.contains(&p.package))
    {
        let Some(LockSource::Local { path }) = lock_package_source(pkg) else {
            continue;
        };
        // E.g. on another drive on Windows, there is no relative path.
        let Ok(rel) = relativize_to_root(root, Path::new(&path)) else {
            continue;
        };
        let rel = rel.replace('\\', "/");
        let rel = if rel == "." || rel.starts_with("../") {
            rel
        } else {
            format!("./{}", rel)
        };
        pkg.sources = vec![rel.clone()];
        pkg.metadata
            .insert(crate::install::REMOTE_URL_FIELD.to_string(), rel);
    }
}

/// Turn the relative local paths of a `lock` read from `root`, see
/// [`relative_local_paths`], into absolute paths.
fn absolute_local_paths(lock: &mut RprojLock, root: &Path) {
    let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    for pkg in lock.targets.iter_mut().flat_map(|t| t.packages.iter_mut()) {
        let Some(LockSource::Local { path }) = lock_package_source(pkg) else {
            continue;
        };
        if Path::new(&path).is_absolute() {
            continue;
        }
        let joined = root.join(&path);
        let abs = joined.canonicalize().unwrap_or(joined);
        // The same as `rig proj lock` writes it, see `project_lock_package`.
        pkg.sources = if pkg.is_project {
            project_sources(&abs)
        } else {
            vec![LockSource::Local {
                path: abs.display().to_string(),
            }
            .to_string()]
        };
        pkg.metadata.insert(
            crate::install::REMOTE_URL_FIELD.to_string(),
            abs.display().to_string(),
        );
    }
}

/// The [`RprojLockPackage`] entry for the project's own package -- `alias` is
/// `solve.self_alias`, `root_abs` the project's canonicalized root, `self_sha`
/// its content digest (`compute_dir_stat_digest`, empty/`None` if it could not
/// be computed). Mirrors the "local" `RemoteType` case
/// [`RprojLockTarget::from_solution`] already writes for a real `path`
/// dependency, so [`lockfile_package_path`]/[`fetch_git_lockfile_packages`]
/// handle it with no changes: `target` is empty, since the installer reads
/// `RemoteUrl` directly instead of downloading or caching anything.
/// `sources` holds the project's `file://` URL, see [`project_source_url`],
/// but nothing downloads from it.
fn project_lock_package(
    alias: &SolveRoot,
    root_abs: &Path,
    self_sha: Option<&str>,
) -> RprojLockPackage {
    let mut metadata: HashMap<String, String> = HashMap::new();
    metadata.insert(REMOTE_TYPE_FIELD.to_string(), "local".to_string());
    metadata.insert(
        crate::install::REMOTE_URL_FIELD.to_string(),
        root_abs.display().to_string(),
    );
    if let Some(sha) = self_sha.filter(|s| !s.is_empty()) {
        metadata.insert(REMOTE_SHA_FIELD.to_string(), sha.to_string());
    }
    let dependencies: Vec<String> = alias
        .deps
        .dependencies
        .iter()
        // Only a hard dependency (`Depends`/`Imports`/`LinkingTo`) gates
        // install order; a dev-group/`Suggests`-only entry (e.g. testthat,
        // rmarkdown) is installed too, but never has to come before the
        // project's own package, and some of them (e.g. pillar, tibble)
        // depend on the project itself, which would deadlock as a circular
        // dependency if it were treated as a hard dependency here.
        .filter(|d| !d.types.iter().all(|t| DEP_TYPES_SOFT.contains(t)))
        .map(|d| d.name.clone())
        .filter(|n| n != "R" && !BASE_PKGS.contains(&n.as_str()))
        .collect();
    RprojLockPackage {
        package: alias.name.clone(),
        version: alias.version.to_string(),
        binary: false,
        platform: "source".to_string(),
        dependencies,
        metadata,
        sources: project_sources(root_abs),
        target: String::new(),
        groups: vec!["main".to_string()],
        extra_groups: vec![],
        is_project: true,
        repository: None,
        // `rproj.toml` has no `SystemRequirements` of its own yet.
        system_requirements: None,
        os_type: None,
    }
}

/// Whether an already-parsed existing `lock` has a target for `(rver,
/// platform_key)` that still satisfies the manifest's current direct
/// dependencies (`direct_deps`) and git sources (`git_sources`), without
/// solving anything -- see [`lock_target_satisfies`] and
/// [`lock_target_git_sources_fresh`]. Returns a clone of that target, ready
/// to reuse as-is, or `None` if there's no matching target or it no longer
/// satisfies the manifest, in which case the target needs a real solve.
fn existing_lock_satisfies(
    lock: &RprojLock,
    rver: &str,
    platform_key: &str,
    direct_deps: &[DepVersionSpec],
    git_sources: &[ResolvedGitSource],
) -> Option<RprojLockTarget> {
    let target = lock
        .targets
        .iter()
        .find(|t| t.r_version == rver && t.platform == platform_key)?;
    if !lock_target_satisfies(target, direct_deps) {
        return None;
    }
    if !lock_target_git_sources_fresh(target, git_sources) {
        return None;
    }
    Some(target.clone())
}

/// The extra version constraints of `--upgrade-package <pkg>@<requirement>`,
/// for [`RPackageRegistry::with_overrides`]. A plain `<pkg>` adds none.
fn upgrade_overrides(
    upgrade_packages: &[(String, String)],
) -> Result<PackageDependencies, Box<dyn Error>> {
    let mut overrides = PackageDependencies::new();
    for (name, req) in upgrade_packages {
        let constraints = crate::rproj::parse_constraints(req)?;
        if constraints.is_empty() {
            continue;
        }
        overrides.dependencies.push(DepVersionSpec {
            name: name.clone(),
            types: vec![RDepType::Imports],
            constraints,
        });
    }
    Ok(overrides)
}

/// Warn about the `--upgrade-package` packages that are neither dependencies
/// of the project nor in its lock file: they have no effect.
fn warn_unknown_upgrade_packages(
    upgrade_packages: &[(String, String)],
    deps: &PackageDependencies,
    lock: Option<&RprojLock>,
) {
    for (name, _) in upgrade_packages {
        let in_deps = deps.dependencies.iter().any(|d| &d.name == name);
        let in_lock = lock.is_some_and(|l| {
            l.targets
                .iter()
                .any(|t| t.packages.iter().any(|p| &p.package == name))
        });
        if !in_deps && !in_lock {
            let msg = format!(
                "`{}` is not a dependency of the project, ignoring it in --upgrade-package",
                name
            );
            OUTPUT.warn(&msg);
        }
    }
}

/// The versions the existing lock target for `rver` / `platform_key` pins, for
/// the solver to keep where they still fit, see
/// [`RPackageRegistry::with_preferences`]. Leaves out R and the base packages,
/// git/GitHub/URL/local packages, which have their own sticky logic, and the
/// packages in `skip`, the ones `--upgrade-package` names.
///
/// A target the lock does not have yet, e.g. a new platform or a new R
/// version, uses the most similar target of the lock instead, see
/// [`similar_lock_target`], so that it gets versions close to the ones
/// already locked. Empty only if the lock has no targets at all.
fn lock_target_preferences(
    lock: &RprojLock,
    rver: &str,
    platform_key: &str,
    skip: &HashSet<String>,
) -> HashMap<String, RPackageVersion> {
    let Some(target) = similar_lock_target(lock, rver, platform_key) else {
        return HashMap::new();
    };
    if target.r_version != rver || target.platform != platform_key {
        debug!(
            "Preferring the versions of R {} / {} for R {} / {}",
            target.r_version, target.platform, rver, platform_key
        );
    }
    target
        .packages
        .iter()
        .filter(|p| !is_base_package(&p.package) && !skip.contains(&p.package))
        .filter(|p| !p.metadata.contains_key(REMOTE_TYPE_FIELD))
        .filter_map(|p| {
            RPackageVersion::from_str(&p.version)
                .ok()
                .map(|v| (p.package.clone(), v))
        })
        .collect()
}

/// The target of `lock` most similar to `rver` / `platform_key`, to take the
/// preferred package versions of a new target from. The same target, if the
/// lock has it. Otherwise the one with the smallest [`target_distance`], the
/// first one in the lock on a tie.
fn similar_lock_target<'a>(
    lock: &'a RprojLock,
    rver: &str,
    platform_key: &str,
) -> Option<&'a RprojLockTarget> {
    let new = TargetTraits::new(rver, platform_key);
    lock.targets
        .iter()
        .min_by_key(|t| target_distance(&new, &TargetTraits::new(&t.r_version, &t.platform)))
}

/// What [`target_distance`] compares about a lock target.
struct TargetTraits {
    /// `darwin`, `mingw32`, `linux`, or `None` for `source` and platforms
    /// that do not parse.
    family: Option<String>,
    /// The full OS, e.g. `linux-gnu` vs `linux-musl`.
    os: Option<String>,
    distro: Option<String>,
    distro_version: Option<Vec<u64>>,
    arch: Option<String>,
    r_version: Option<Vec<u64>>,
}

impl TargetTraits {
    fn new(rver: &str, platform_key: &str) -> Self {
        let parsed = match platform_key {
            "source" => None,
            key => parse_platform_string(key).ok(),
        };
        let family = parsed.as_ref().map(|p| {
            if p.os.starts_with("linux") {
                "linux".to_string()
            } else {
                p.os.clone()
            }
        });
        TargetTraits {
            family,
            os: parsed.as_ref().map(|p| p.os.clone()),
            distro: parsed.as_ref().and_then(|p| p.distro.clone()),
            distro_version: parsed
                .as_ref()
                .and_then(|p| p.version.as_deref())
                .and_then(numeric_version),
            arch: parsed.as_ref().map(|p| p.arch.clone()),
            r_version: numeric_version(rver),
        }
    }
}

/// The numeric components of a version like `4.5.1` or `24.04`, `None` if it
/// is not all numbers.
fn numeric_version(v: &str) -> Option<Vec<u64>> {
    v.split(['.', '-']).map(|c| c.parse::<u64>().ok()).collect()
}

/// How far version `old` is from `new`: the first component that differs and
/// the size of the difference, so `4.4` is closer to `4.5` than `3.6` is.
/// Ties go to the older version, since moving to a newer distro or R release
/// is the common case. `(0, 0, false)` if they are equal, the largest
/// distance if either one is unknown.
fn version_distance(new: Option<&[u64]>, old: Option<&[u64]>) -> (usize, u64, bool) {
    let (Some(new), Some(old)) = (new, old) else {
        return (0, u64::MAX, true);
    };
    let len = new.len().max(old.len());
    for i in 0..len {
        let n = new.get(i).copied().unwrap_or(0);
        let o = old.get(i).copied().unwrap_or(0);
        if n != o {
            // The earlier the components differ, the farther apart they are.
            return (len - i, n.abs_diff(o), o > n);
        }
    }
    (0, 0, false)
}

/// A sort key for how different a lock target (`old`) is from a new target
/// (`new`), smaller is more similar. The platform counts first: the OS, and
/// whether `old` has binaries at all, then, within the same OS, the libc and
/// the Linux distribution, the distribution's release and the arch. The R
/// version only comes after these, e.g. a new Ubuntu release takes its
/// versions from an older Ubuntu release for the same R version, and a new
/// R version from the same platform with the closest R version.
#[allow(clippy::type_complexity)]
fn target_distance(
    new: &TargetTraits,
    old: &TargetTraits,
) -> (
    bool,
    bool,
    (bool, bool, (usize, u64, bool), bool),
    (usize, u64, bool),
) {
    // The details of another OS do not make it any closer.
    let same_os = if new.family != old.family {
        (true, true, (usize::MAX, u64::MAX, true), true)
    } else {
        let distro_distance = if new.distro_version.is_none() && old.distro_version.is_none() {
            (0, 0, false)
        } else {
            version_distance(new.distro_version.as_deref(), old.distro_version.as_deref())
        };
        (
            new.os != old.os,
            new.distro != old.distro,
            distro_distance,
            new.arch != old.arch,
        )
    };
    (
        new.family != old.family,
        old.family.is_none() && new.family.is_some(),
        same_os,
        version_distance(new.r_version.as_deref(), old.r_version.as_deref()),
    )
}

/// One git/GitHub-sourced dependency, already fetched and turned into
/// everything [`register_git_sources`] needs to hand it to a solver's
/// registry: no I/O left to do, just three lookups/inserts.
pub(crate) struct ResolvedGitSource {
    name: String,
    version: RegistryPackageVersion,
    ranges: HashMap<String, RPackageVersionRanges, rustc_hash::FxBuildHasher>,
    git_source: GitSourceInfo,
    /// The `SystemRequirements` of the fetched `DESCRIPTION`.
    system_requirements: Option<String>,
    os_type: Option<String>,
}

/// Fetch every git/GitHub-sourced dependency in `git_deps`, and every
/// dependency reachable from their `Remotes:` fields, exactly once -- not
/// once per solve target. `sc_proj_solve_deps` used to call
/// `fetch_and_read_git_package` itself, so a lockfile solved for several
/// R versions/platforms (`proj_lock`'s `solve_targets.par_iter()`) fetched
/// the same git ref once per target; callers now resolve everything up
/// front with this function and pass the result to every target's
/// [`register_git_sources`] instead.
///
/// A fetched package's own `Remotes:` field, if it has one, is resolved the
/// same way, recursively -- this is the only way a git/GitHub source can
/// appear below the project's own direct dependencies: an ordinary CRAN/PPM
/// package's index metadata has no `Remotes:` field to check. Since a
/// package's `Remotes:` is only known once it's fetched, this walks the
/// dependency graph breadth-first, one `git fetch` round trip per level, but
/// fetches every dependency *within* a level in parallel: the common case
/// (no `Remotes:` at all) is one round trip fetching every `git_deps` entry
/// at once.
///
/// Packages named in `own` are provided by the project itself, see
/// [`ProjectSolve::own_packages`], and are never fetched, e.g. otelsdk has
/// `Remotes: r-lib/otel`, but in the otel project otel comes from the
/// project directory, not from GitHub.
pub(crate) fn resolve_git_sources(
    git_deps: &[(String, DepTable)],
    own: &HashSet<String>,
    known_shas: &HashMap<GitSourceKey, String>,
    known_releases: &HashMap<(String, Option<String>), (String, String)>,
) -> Result<Vec<ResolvedGitSource>, Box<dyn Error>> {
    // A git/GitHub/URL-sourced package's own soft dependencies (`Suggests:`,
    // `Enhances:`) are dropped here, the same as a CRAN/PPM package's --
    // see the `dev = false` call in `ensure_loaded`. This applies whether the
    // package is named directly in `rproj.toml` or reached transitively
    // through another package's `Remotes:`.
    let mut seen: HashSet<String> = own.clone();
    let mut resolved: Vec<ResolvedGitSource> = vec![];
    let mut frontier: Vec<(String, DepTable)> = git_deps.to_vec();

    while !frontier.is_empty() {
        let batch: Vec<(String, DepTable)> = frontier
            .into_iter()
            .filter(|(name, _)| seen.insert(name.clone()))
            .collect();

        let fetched: Vec<Result<(String, Package, GitSourceInfo, String), String>> = batch
            .par_iter()
            .map(|(name, table)| {
                let (pkg, git_source, remotes, source_desc) = if let Some(git_url) = &table.git {
                    let (pkg, git_source, remotes) =
                        fetch_and_read_git_package(git_url, table, known_shas, known_releases)
                            .map_err(|err| err.to_string())?;
                    (pkg, git_source, remotes, git_url.clone())
                } else if let Some(url) = &table.url {
                    let (pkg, url_source, remotes) =
                        fetch_and_read_url_package(url, table).map_err(|err| err.to_string())?;
                    (pkg, url_source, remotes, url.clone())
                } else if let Some(path) = &table.path {
                    let (pkg, local_source, remotes) =
                        read_local_package(Path::new(path)).map_err(|err| err.to_string())?;
                    (pkg, local_source, remotes, path.clone())
                } else {
                    return Err(format!(
                        "{} has a dependency source with no `git`, `url` or `path`",
                        name
                    ));
                };
                if pkg.name != *name {
                    return Err(format!(
                        "`{}` in rproj.toml points at {}, but its DESCRIPTION says `Package: {}`",
                        name, source_desc, pkg.name
                    ));
                }
                Ok((name.clone(), pkg, git_source, remotes))
            })
            .collect();

        let mut next_frontier: Vec<(String, DepTable)> = vec![];
        for item in fetched {
            let (name, pkg, git_source, remotes) = item.map_err(SimpleError::new)?;

            let version = RegistryPackageVersion {
                name: name.clone(),
                version: pkg.version.clone(),
                artifact: Artifact::Source,
            };
            let ranges = rpackage_version_ranges_from_constraints(&pkg.dependencies, false);
            resolved.push(ResolvedGitSource {
                name,
                version,
                ranges,
                git_source,
                system_requirements: pkg.system_requirements.clone(),
                os_type: pkg.os_type.clone(),
            });

            for entry in remotes.split(',') {
                let entry = entry.trim();
                if entry.is_empty() {
                    continue;
                }
                let Some(dep_name) = crate::rproj::pak_ref_name(entry) else {
                    continue;
                };
                if seen.contains(&dep_name) {
                    continue;
                }
                match crate::pkgsource::parse_pkg_source(entry) {
                    Ok(crate::pkgsource::PkgSource::Remote(r)) => {
                        next_frontier.push((dep_name, dep_table_from_remote(&r, entry)));
                    }
                    Ok(crate::pkgsource::PkgSource::Url(u)) => {
                        next_frontier.push((dep_name, dep_table_from_url(&u)));
                    }
                    // A `Remotes:` entry that is a path on whoever's
                    // machine wrote it means nothing here. A `bioc::` one
                    // (an `Err` here) is the same as the plain package name.
                    Ok(crate::pkgsource::PkgSource::Cran)
                    | Ok(crate::pkgsource::PkgSource::Local(_))
                    | Err(_) => {}
                }
            }
        }
        frontier = next_frontier;
    }
    Ok(resolved)
}

/// Register every already-resolved git/GitHub-sourced dependency in
/// `git_sources` with `reg` as a pre-resolved package version, the same
/// mechanism `register_roots` uses for workspace members: the version and
/// its dependencies are already known (see [`resolve_git_sources`]), so the
/// solver never looks it up in a repository index (`RPackageRegistry::
/// add_package_version` marks it loaded). Pure in-memory bookkeeping, no I/O,
/// so it's cheap to call once per solve target.
fn register_git_sources(reg: &RPackageRegistry, git_sources: &[ResolvedGitSource]) {
    for source in git_sources {
        reg.add_package_version(
            source.name.clone(),
            source.version.clone(),
            source.ranges.clone(),
        );
        reg.set_git_source(
            source.name.clone(),
            source.version.clone(),
            source.git_source.clone(),
        );
        if let Some(os_type) = &source.os_type {
            reg.set_os_type(&source.name, &source.version.version, os_type.clone());
        }
        if let Some(sysreqs) = &source.system_requirements {
            reg.set_system_requirements(&source.name, &source.version.version, sysreqs.clone());
        }
    }
}

/// The manifest `DepTable` a parsed `git`/`github::`/`gitlab::` reference
/// implies, the same shape `rig proj add` writes -- used to feed a fetched
/// package's own `Remotes:` entries back into [`register_git_sources`]'s
/// worklist. `entry` is the original reference text (e.g. `gitlab::group/
/// project/-/pkg@main`), kept verbatim in `ref_` so `rig proj export` can
/// write it back unchanged instead of reconstructing it -- see
/// [`crate::rproj::dep_table_to_pak_ref`].
pub(crate) fn dep_table_from_remote(r: &crate::pkgsource::RemoteSource, entry: &str) -> DepTable {
    DepTable {
        git: Some(r.git.clone()),
        branch: r.branch.clone(),
        tag: r.tag.clone(),
        rev: r.rev.clone(),
        pr: r.pr,
        release: if r.release { Some(true) } else { None },
        subdir: r.subdir.clone(),
        ref_: Some(entry.trim().to_string()),
        ..Default::default()
    }
}

/// The manifest `DepTable` a parsed `url::` reference implies -- the `url`
/// counterpart of [`dep_table_from_remote`], used the same way: to feed a
/// fetched package's own `Remotes:` entries back into
/// [`register_git_sources`]'s worklist.
pub(crate) fn dep_table_from_url(u: &crate::pkgsource::UrlSource) -> DepTable {
    DepTable {
        url: Some(u.url.clone()),
        ..Default::default()
    }
}

/// The `DepTable` a local path implies: the `path` field, always absolute, so
/// that the rest of the pipeline never has to know what rig's working
/// directory was. `path` is resolved by the caller
/// ([`crate::pkgsource::local::resolve_local_path`]), which is also what
/// checks that it exists.
pub(crate) fn dep_table_from_local(path: &Path) -> DepTable {
    DepTable {
        path: Some(path.display().to_string()),
        ..Default::default()
    }
}

/// `target`, as a path relative to `root`: for `rig proj add <path>`, so the
/// `path` written to `rproj.toml` stays correct if the project is moved or
/// checked out elsewhere with the local package at the same relative
/// location -- unlike [`dep_table_from_local`]'s always-absolute path, which
/// is fine for `rig pkg install`'s one-shot, never-persisted use but wrong
/// for a manifest meant to be committed. Both `root` and `target` are
/// canonicalized first, so the result is exact regardless of `..`/`.` or
/// symlinks in either. [`crate::rproj::Rproj::git_dependencies`] is the
/// inverse: it resolves this relative path back to absolute against the
/// project root before anything reads it.
pub(crate) fn relativize_to_root(root: &Path, target: &Path) -> Result<String, Box<dyn Error>> {
    let root = root.canonicalize()?;
    let target = target.canonicalize()?;

    let root_components: Vec<_> = root.components().collect();
    let target_components: Vec<_> = target.components().collect();
    let common = root_components
        .iter()
        .zip(target_components.iter())
        .take_while(|(a, b)| a == b)
        .count();

    let mut result = PathBuf::new();
    for _ in common..root_components.len() {
        result.push("..");
    }
    for component in &target_components[common..] {
        result.push(component);
    }
    if result.as_os_str().is_empty() {
        result.push(".");
    }
    Ok(result.display().to_string())
}

/// Read a local package's `DESCRIPTION`, the local counterpart of
/// [`fetch_and_read_url_package`]: same return shape, no I/O beyond reading
/// the path (and extracting a package file to a tempdir, see
/// [`crate::pkgsource::local::read_local_package_files`]).
///
/// A local *file* (a source tarball or `.zip`, not a directory, and not one
/// already built) is pinned to its own content sha256. A local directory is
/// pinned to a stat digest instead (see [`compute_dir_stat_digest`]): hashing
/// its full content on every install scales with the package's payload size,
/// which gets expensive for a package that vendors a large or compiled tree,
/// while a digest of every file's path/size/mtime is a constant-cost stat
/// call per file. Either way `sha` lets the directory or file be cached
/// exactly like any other non-CRAN source (see `needs_install` in
/// `crate::pkg::install`), rebuilding only when that digest changes.
pub(crate) fn read_local_package(
    path: &Path,
) -> Result<(Package, GitSourceInfo, String), Box<dyn Error>> {
    let files = crate::pkgsource::local::read_local_package_files(path)?;

    let sha = if !files.binary && path.is_file() {
        crate::utils::calculate_file_hash(path).unwrap_or_else(|err| {
            debug!("Not caching {}, cannot hash it: {}", path.display(), err);
            String::new()
        })
    } else if !files.binary && path.is_dir() {
        compute_dir_stat_digest(path, false).unwrap_or_else(|err| {
            debug!("Not caching {}, cannot stat it: {}", path.display(), err);
            String::new()
        })
    } else {
        String::new()
    };

    let local_source = GitSourceInfo {
        remote_type: "local",
        url: path.display().to_string(),
        host: None,
        repo: None,
        username: None,
        subdir: None,
        ref_: None,
        sha,
        binary: files.binary,
    };

    let paragraph = parse_description_paragraph(files.description.as_bytes())?;
    let pkg = Package::from_dcf_paragraph(&paragraph)?;
    let remotes = paragraph
        .get("Remotes")
        .map(|s| s.to_string())
        .unwrap_or_default();

    Ok((pkg, local_source, remotes))
}

/// A directory's `RemoteSha`: a hash of every file's path, size, and
/// modification time (never its content), skipping `.git` directories and
/// anything `.Rbuildignore` excludes. Two calls on an unchanged directory
/// return the same digest; touching a file's mtime, or adding/removing one,
/// changes it. This mirrors `uv`'s local-path caching, which also keys on
/// file stat rather than content for a directory source, for the same
/// reason: a stat is a fixed-cost syscall per file, while hashing content
/// scales with the package's total payload size.
///
/// `skip_description` also leaves out `DESCRIPTION` at the directory's root:
/// pass `true` only when hashing a package project's own root for its
/// `is_project` lock entry (see `project_lock_package`), never for an
/// ordinary `path` dependency. There, `DESCRIPTION` is the dependency's real,
/// user-maintained metadata and has to be hashed like any other file -- an
/// added `Imports:` entry must invalidate the digest. The project's own
/// `DESCRIPTION`, in contrast, is rig's own generated mirror of `rproj.toml`
/// (see `rig proj sync`'s `write_description_to` call), rewritten on every
/// sync -- hashing it would make `rig proj lock` see a "changed" project
/// after every sync that touched nothing else, defeating the sticky-lock
/// behavior the same way a hashed `.rvenv`/`rproj.lock` would.
fn compute_dir_stat_digest(path: &Path, skip_description: bool) -> std::io::Result<String> {
    let ignore = read_rbuildignore(path);

    let mut entries = Vec::new();
    collect_dir_stats(path, path, &ignore, skip_description, &mut entries)?;
    entries.sort();

    let mut buf = String::new();
    for (rel, len, mtime) in &entries {
        buf.push_str(rel);
        buf.push('\n');
        buf.push_str(&len.to_string());
        buf.push('\n');
        buf.push_str(mtime);
        buf.push('\n');
    }
    Ok(crate::utils::calculate_hash(&buf))
}

/// `<dir>/.Rbuildignore`'s patterns, as compiled regexes, exactly as R
/// reads them: one Perl-style regex per line, blank lines skipped, each
/// tested unanchored against a file's path relative to `dir`. A missing
/// file, or a line that isn't a valid regex, is treated as no pattern.
fn read_rbuildignore(dir: &Path) -> Vec<regex::Regex> {
    let Ok(content) = fs::read_to_string(dir.join(".Rbuildignore")) else {
        return Vec::new();
    };
    content
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .filter_map(|line| regex::Regex::new(line).ok())
        .collect()
}

/// Recursively collects `(relative_path, len, mtime)` for every file under
/// `dir`, skipping `.git` directories and anything matching `ignore`.
/// `mtime` is the file's modification time as whole nanoseconds since the
/// Unix epoch, textually, so it sorts and compares like any other field
/// here without depending on a particular `SystemTime` debug format.
///
/// Also always skips `.rvenv` (rig's own machine-specific environment) and
/// `rproj.lock` at the directory's root, regardless of `.Rbuildignore`:
/// hashing either would make a `rig proj lock`/`sync` run on a package
/// project change its own digest just by having run, since both are rewritten
/// by rig itself and neither is part of the package's installable content.
/// This matters for a `path` dependency in general, but is guaranteed to bite
/// when `dir` is the project's own root, since `.rvenv`/`rproj.lock` always
/// live right there (see `ProjectSolve::self_alias`). `skip_description`
/// additionally leaves out a root-level `DESCRIPTION` -- see
/// [`compute_dir_stat_digest`].
fn collect_dir_stats(
    root: &Path,
    dir: &Path,
    ignore: &[regex::Regex],
    skip_description: bool,
    out: &mut Vec<(String, u64, String)>,
) -> std::io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;

        if file_type.is_dir() {
            if path.file_name().is_some_and(|n| n == ".git")
                || (dir == root && path.file_name().is_some_and(|n| n == RVENV_DIR))
            {
                continue;
            }
            collect_dir_stats(root, &path, ignore, skip_description, out)?;
            continue;
        }
        if !file_type.is_file() {
            continue;
        }

        if dir == root
            && ((path.file_name().is_some_and(|n| n == RPROJ_LOCK_FILE))
                || (skip_description && path.file_name().is_some_and(|n| n == "DESCRIPTION")))
        {
            continue;
        }

        let rel = path
            .strip_prefix(root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if ignore.iter().any(|re| re.is_match(&rel)) {
            continue;
        }

        let metadata = entry.metadata()?;
        let mtime = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos().to_string())
            .unwrap_or_default();
        out.push((rel, metadata.len(), mtime));
    }
    Ok(())
}

/// A github.com URL's `owner`/`repo`, if `git_url` is one.
pub(crate) fn github_owner_repo(git_url: &str) -> Option<(&str, &str)> {
    let path_part = git_url.strip_prefix("https://github.com/")?;
    let path_part = path_part.trim_end_matches(".git");
    path_part.split_once('/')
}

/// Fetch a git/GitHub dependency's `DESCRIPTION`, and return the parsed
/// package, its provenance (for the solver's git-source side table), and its
/// raw `Remotes:` field (empty if it has none).
///
/// Only `DESCRIPTION` is ever downloaded (a sparse, partial-clone fetch, see
/// [`crate::pkgsource::git::fetch_git_description`]) -- resolving a
/// dependency needs nothing else from the repository. `table`'s `pr`/
/// `release`/`rev`/`branch`/`tag` fields (in that priority order) are
/// resolved to a single refspec to fetch; `pr`/`release` only make sense for
/// a `github.com` URL (mirroring `RemoteSource`'s doc comments).
///
/// `known_shas` is [`existing_git_shas`]'s map of this dependency's
/// previously resolved commit, if any -- looked up by [`GitSourceKey`].
/// `known_releases` is [`existing_release_refs`]'s equivalent for a
/// `release = true` dependency, looked up by URL and subdirectory instead,
/// since its refspec (the release tag) isn't known ahead of resolving it.
/// Both are empty on `--upgrade`, forcing a fresh resolve either way.
pub(crate) fn fetch_and_read_git_package(
    git_url: &str,
    table: &DepTable,
    known_shas: &HashMap<GitSourceKey, String>,
    known_releases: &HashMap<(String, Option<String>), (String, String)>,
) -> Result<(Package, GitSourceInfo, String), Box<dyn Error>> {
    let owner_repo = github_owner_repo(git_url);

    if (table.pr.is_some() || table.release == Some(true)) && owner_repo.is_none() {
        bail!(
            "`{}` is not a github.com URL, `pr`/`release` are only supported for GitHub sources",
            git_url
        );
    }

    let (refspec, known_sha) = if table.release == Some(true) {
        let (owner, repo) = owner_repo.expect("checked above");
        let release_key = (git_url.to_string(), table.subdir.clone());
        match known_releases.get(&release_key) {
            Some((tag, sha)) => (Some(tag.clone()), Some(sha.clone())),
            None => (
                Some(crate::pkgsource::git::resolve_release_tag(owner, repo)?),
                None,
            ),
        }
    } else {
        let refspec = if let Some(pr) = table.pr {
            Some(format!("refs/pull/{}/head", pr))
        } else {
            table
                .rev
                .clone()
                .or_else(|| table.branch.clone())
                .or_else(|| table.tag.clone())
        };
        let key = (git_url.to_string(), refspec.clone(), table.subdir.clone());
        let known_sha = known_shas.get(&key).cloned();
        (refspec, known_sha)
    };

    let (description, sha) = crate::pkgsource::git::fetch_git_description(
        git_url,
        refspec.as_deref(),
        table.subdir.as_deref(),
        known_sha.as_deref(),
    )?;

    let git_source = match owner_repo {
        Some((owner, repo)) => GitSourceInfo {
            remote_type: "github",
            url: git_url.to_string(),
            host: Some("github.com".to_string()),
            repo: Some(format!("{}/{}", owner, repo)),
            username: Some(owner.to_string()),
            subdir: table.subdir.clone(),
            ref_: refspec.clone(),
            sha,
            binary: false,
        },
        None => GitSourceInfo {
            remote_type: "git",
            url: git_url.to_string(),
            host: None,
            repo: None,
            username: None,
            subdir: table.subdir.clone(),
            ref_: refspec.clone(),
            sha,
            binary: false,
        },
    };

    let paragraph = parse_description_paragraph(description.as_bytes())?;
    let pkg = Package::from_dcf_paragraph(&paragraph)?;
    let remotes = paragraph
        .get("Remotes")
        .map(|s| s.to_string())
        .unwrap_or_default();

    Ok((pkg, git_source, remotes))
}

/// Fetch a `url`-sourced dependency's `DESCRIPTION`, the `url` counterpart of
/// [`fetch_and_read_git_package`]. There is no cheap partial fetch for an
/// arbitrary HTTP resource, so this downloads (and caches) the whole
/// archive -- see [`crate::pkgsource::url::fetch_url_description`] -- and
/// extracts it to read `DESCRIPTION` back out. `table.hash`, if set, pins
/// the archive's expected sha256; otherwise whatever the URL currently
/// serves is trusted, and its sha256 is recorded for the lockfile.
pub(crate) fn fetch_and_read_url_package(
    url: &str,
    table: &DepTable,
) -> Result<(Package, GitSourceInfo, String), Box<dyn Error>> {
    let (description, sha256, effective_subdir) = crate::pkgsource::url::fetch_url_description(
        url,
        table.subdir.as_deref(),
        table.hash.as_deref(),
    )?;

    let url_source = GitSourceInfo {
        remote_type: "url",
        url: url.to_string(),
        host: None,
        repo: None,
        username: None,
        subdir: effective_subdir,
        ref_: None,
        sha: sha256,
        binary: false,
    };

    let paragraph = parse_description_paragraph(description.as_bytes())?;
    let pkg = Package::from_dcf_paragraph(&paragraph)?;
    let remotes = paragraph
        .get("Remotes")
        .map(|s| s.to_string())
        .unwrap_or_default();

    Ok((pkg, url_source, remotes))
}

/// Show a solve failure: the headline as an error, the pubgrub report under it.
///
/// The report body is deliberately not colored — [`OUTPUT.error`] bolds and
/// reddens everything it is given, and a dozen lines of that is harder to read,
/// not easier.
fn report_solve_failure(msg: &str) {
    match msg.split_once('\n') {
        Some((headline, report)) => {
            OUTPUT.error(headline);
            OUTPUT.println(report);
        }
        None => OUTPUT.error(msg),
    }
}

/// How a solve target's platform is named in messages and in the lock file.
///
/// Mirrors how `RprojLockTarget::from_solution` derives the target's `platform`
/// field (src/rproj.rs), so the two never disagree.
fn solve_platform_key(target_name: Option<String>) -> String {
    target_name.unwrap_or_else(|| "source".to_string())
}

fn solution_to_sorted_vec(
    registry: &RPackageRegistry,
    solution: &RegistrySolution,
) -> Vec<(String, RegistryPackageVersion)> {
    let mut vec: Vec<(String, RegistryPackageVersion)> = solution
        .iter()
        .filter(|(pkg, _ver)| !registry.is_local(pkg))
        .map(|(pkg, ver)| (pkg.clone(), ver.clone()))
        .collect();
    vec.sort_by(|a, b| {
        // Put "R" first, always
        if a.0 == "R" && b.0 != "R" {
            return std::cmp::Ordering::Less;
        }
        if a.0 != "R" && b.0 == "R" {
            return std::cmp::Ordering::Greater;
        }
        // Original sort: by package name
        a.0.cmp(&b.0)
    });
    vec
}

/// Everything `rig proj lock` takes from the command line. `rig proj sync`
/// builds the default set of these when it has to create the lockfile itself.
#[derive(Default)]
struct ProjLockOptions {
    /// R versions to solve for, from `--r-version`'s comma-separated list.
    /// Empty means "the default logic in `proj_lock_r_version` picks one".
    /// More than one solves each in turn, combined with `platforms` as a
    /// cross product.
    r_versions: Vec<String>,
    /// Platforms to solve binary packages for, from `--platform`'s
    /// comma-separated list. Empty means the default platform set (see
    /// `proj_lock`). More than one solves each in turn, combined with
    /// `r_versions` as a cross product.
    platforms: Vec<String>,
    /// Platforms to add to `platforms` (or the default set), from
    /// `--add-platform`'s comma-separated, repeatable list.
    add_platforms: Vec<String>,
    prefer_binary: Option<usize>,
    /// `--exclude-newer`: hide CRAN versions published after this date (or
    /// span). Overrides the manifest's `exclude-newer` setting.
    exclude_newer: Option<ExcludeNewerSpec>,
    /// `--upgrade`: re-resolve every dependency instead of reusing an
    /// existing `rproj.lock`: re-check every git/GitHub dependency's ref
    /// against its remote instead of reusing the commit already pinned (see
    /// [`existing_git_shas`]), and re-run the solver for CRAN/PPM
    /// dependencies instead of keeping a pin that already satisfies
    /// `rproj.toml` (see [`existing_lock_satisfies`]).
    upgrade: bool,
    /// `--upgrade-package`: re-solve every target, and let these packages
    /// move to the newest version allowed, while the rest keep the versions
    /// the existing lock pins, if they still fit. Each entry is a package
    /// name and an extra version requirement for this solve only, `"*"` if
    /// none was given, see [`parse_upgrade_packages`].
    upgrade_packages: Vec<(String, String)>,
    /// Version requirements that every target has to satisfy, in addition
    /// to the manifest's, as package name and requirement. Like
    /// `upgrade_packages`, they force a new solve, but they are not
    /// upgrades: the other packages keep their versions. `rig proj renv
    /// import` uses them to lock the versions of `renv.lock`.
    locked_versions: Vec<(String, String)>,
    /// Commits to lock git dependencies at, instead of resolving their ref
    /// against the remote. They win over the commits of the existing lock.
    locked_git_shas: HashMap<GitSourceKey, String>,
    /// Solve for this machine only, instead of the default platform set.
    /// Used for the environments of scripts with inline metadata, which only
    /// ever run where they are created.
    host_only: bool,
    /// The name of the lock file in messages, if it is not `rproj.lock`.
    /// `rig proj lock --script` locks in the script's cache environment and
    /// copies the result next to the script, as `<script>.lock`.
    lockfile_label: Option<String>,
    /// `--with-repos` and `--without-repos`: change the project's
    /// repositories for this lock, see [`ProjRepos::apply_args`].
    repos: Option<PkgReposArgs>,
}

fn sc_proj_lock(
    args: &ArgMatches,
    _libargs: &ArgMatches,
    _mainargs: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    if args.get_flag("check") {
        return check_exit_status(match args.get_one::<String>("script") {
            Some(script) => proj_lock_check_script(Path::new(script)),
            None => proj_lock_root()
                .and_then(|root| proj_lock_check(&root, RPROJ_LOCK_FILE, "rig proj lock")),
        });
    }
    let opts = ProjLockOptions {
        r_versions: args
            .get_many::<String>("r-version")
            .map(|vs| vs.cloned().collect())
            .unwrap_or_default(),
        platforms: args
            .get_many::<String>("platform")
            .map(|vs| vs.cloned().collect())
            .unwrap_or_default(),
        add_platforms: args
            .get_many::<String>("add-platform")
            .map(|vs| vs.cloned().collect())
            .unwrap_or_default(),
        prefer_binary: args.get_one::<usize>("prefer-binary").copied(),
        exclude_newer: exclude_newer_arg(args)?,
        upgrade: args.get_flag("upgrade"),
        upgrade_packages: parse_upgrade_packages(args)?,
        host_only: false,
        lockfile_label: None,
        repos: interpret_pkg_repos_args(args)?,
        ..Default::default()
    };
    if let Some(script) = args.get_one::<String>("script") {
        return proj_lock_script(Path::new(script), opts, args);
    }
    proj_lock(&proj_lock_root()?, &opts, args)
}

/// `rig proj lock --check` and `rig proj sync --locked`: fail if the project
/// in `root` has no lock file, or it does not fit the manifest any more, see
/// [`lock_fits_manifest`]. `label` names the lock file and `update` the
/// command that updates it, in the error message.
///
/// That failure has exit status 1, see [`check_exit_status`].
fn proj_lock_check(root: &Path, label: &str, update: &str) -> Result<(), Box<dyn Error>> {
    // Not a project at all, so there is nothing to be out of date.
    if !root.join(RPROJ_MANIFEST_FILE).exists() {
        bail!("No {} found in {}", RPROJ_MANIFEST_FILE, root.display());
    }
    let msg = if !root.join(RPROJ_LOCK_FILE).exists() {
        format!("No {} found, create it with `{}`", label, update)
    } else if !lock_fits_manifest(root)? {
        format!("{} is out of date, update it with `{}`", label, update)
    } else {
        OUTPUT.info(&format!("{} is up to date", label));
        return Ok(());
    };
    Err(check_failed(msg))
}

/// The error of a `--check` that found something out of date: exit status 1.
fn check_failed(msg: String) -> Box<dyn Error> {
    Box::new(ExitStatusError {
        status: 1,
        error: msg.into(),
    })
}

/// The result of `rig proj lock --check` or `rig proj sync --check`. They
/// exit with 1 if something is out of date, see [`check_failed`], and with 2
/// on any other error, like `diff` does.
fn check_exit_status(result: Result<(), Box<dyn Error>>) -> Result<(), Box<dyn Error>> {
    result.map_err(|error| {
        if error.is::<ExitStatusError>() {
            error
        } else {
            Box::new(ExitStatusError { status: 2, error })
        }
    })
}

/// `rig proj lock --check --script`: check `<script>.lock` against the
/// `# /// script` block of `script`, in the script's lock environment, like
/// [`proj_lock_script`] does, but without writing the lock file.
fn proj_lock_check_script(script: &Path) -> Result<(), Box<dyn Error>> {
    let lock_path = script_lock_path(script);
    let label = lock_file_label(&lock_path);
    let update = format!("rig proj lock --script {}", script.display());
    let envdir = script_lock_env(script)?;
    let env_lock = envdir.join(RPROJ_LOCK_FILE);
    if lock_path.exists() {
        write_atomically(&env_lock, &fs::read(&lock_path)?)?;
    } else if env_lock.exists() {
        fs::remove_file(&env_lock)?;
    }
    proj_lock_check(&envdir, &label, &update)
}

/// `rig proj lock --script`: lock the dependencies in the `# /// script`
/// block of `script` into `<script>.lock`, next to the script. The solve
/// happens in the script's cache environment, the same one `rig run` uses,
/// with an existing `<script>.lock` as the starting point, so the targets
/// that still fit are kept.
fn proj_lock_script(
    script: &Path,
    mut opts: ProjLockOptions,
    args: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    let lock_path = script_lock_path(script);
    let envdir = script_lock_env(script)?;
    let env_lock = envdir.join(RPROJ_LOCK_FILE);
    if lock_path.exists() {
        write_atomically(&env_lock, &fs::read(&lock_path)?)?;
    } else if env_lock.exists() {
        fs::remove_file(&env_lock)?;
    }
    opts.lockfile_label = Some(lock_file_label(&lock_path));
    proj_lock(&envdir, &opts, args)?;
    write_atomically(&lock_path, &fs::read(&env_lock)?)?;
    Ok(())
}

/// How a script's lock file is named in messages: its file name.
pub(crate) fn lock_file_label(lock_path: &Path) -> String {
    lock_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| lock_path.display().to_string())
}

/// Lock the project in `root` again, for the same R versions and platforms
/// its existing lock has. This is how `rig run` updates the lock file of a
/// script, when the script's `# /// script` block changed, or for
/// `--upgrade` / `--upgrade-package`. R versions the manifest's `R`
/// requirement does not allow any more are dropped. If none is left, or there
/// is no lock, the default R version and platform set are used, as for
/// `rig proj lock`. The manifest's `r-versions` and `platforms` settings win
/// over the lock's.
pub(crate) fn proj_lock_keep_targets(
    root: &Path,
    upgrade: bool,
    upgrade_packages: Vec<(String, String)>,
    lockfile_label: &str,
    args: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    let solve = proj_read_solve_roots(root)?;
    let req = solve.merged.dependencies.iter().find(|d| d.name == "R");
    let mut r_versions: Vec<String> = vec![];
    let mut platforms: Vec<String> = vec![];
    if let Some(lock) = read_existing_lock(root) {
        for target in &lock.targets {
            let allowed = req.is_none_or(|r| r.satisfies(&target.r_version).unwrap_or(false));
            if allowed && !r_versions.contains(&target.r_version) {
                r_versions.push(target.r_version.clone());
            }
            if !platforms.contains(&target.platform) {
                platforms.push(target.platform.clone());
            }
        }
    }
    // The manifest's own `platforms` and `r-versions` win over the lock's,
    // `proj_lock` uses them when none are given.
    if r_versions.is_empty() || solve.platforms.is_some() {
        platforms.clear();
    }
    if solve.r_versions.is_some() {
        r_versions.clear();
    }
    let opts = ProjLockOptions {
        r_versions,
        platforms,
        upgrade,
        upgrade_packages,
        lockfile_label: Some(lockfile_label.to_string()),
        ..Default::default()
    };
    proj_lock(root, &opts, args)
}

/// Lock the project in `root` for R `r_version` (or the R `rig proj lock`
/// picks, if `None`) and the default platform set, at exactly the package versions of `locked_versions` (package name
/// and requirement) and the git commits of `locked_git_shas`. This is how
/// `rig proj renv import` writes `rproj.lock` with the versions of
/// `renv.lock`. Fails if they do not resolve.
///
/// An import has no `--platform` or `--arch` of the machine, so there is
/// nothing from the command line to take into account.
pub(crate) fn proj_lock_locked_versions(
    root: &Path,
    r_version: Option<&str>,
    locked_versions: Vec<(String, String)>,
    locked_git_shas: HashMap<GitSourceKey, String>,
) -> Result<(), Box<dyn Error>> {
    let opts = ProjLockOptions {
        r_versions: r_version.map(str::to_string).into_iter().collect(),
        locked_versions,
        locked_git_shas,
        ..Default::default()
    };
    proj_lock(root, &opts, &ArgMatches::default())
}

/// Whether the existing lock of the project in `root` still fits its
/// manifest, without solving anything: the lock was solved with the same
/// options, and every target pins every direct dependency at an allowed
/// version, for an allowed R version. `false` if there is no usable lock.
///
/// This is the check `rig proj lock` makes to reuse a target, for every
/// target of the lock. `rig run` uses it to decide whether a script's lock
/// file needs updating.
pub(crate) fn lock_fits_manifest(root: &Path) -> Result<bool, Box<dyn Error>> {
    let Some(lock) = read_existing_lock(root) else {
        return Ok(false);
    };
    let mut solve = proj_read_solve_roots(root)?;
    solve.repos.resolve_types(&lock.tool.rig.repositories);
    let mut lock_options = resolve_lock_options(
        solve.exclude_newer.as_ref(),
        solve.prefer_binary,
        &solve.repos,
        Some(&lock.tool.rig),
    )?;
    // A setting the manifest does not have may come from the user's own
    // config, or the command line, of whoever made the lock. It changes how
    // the lock was made, not what it has to satisfy, so any value fits.
    if !solve.exclude_newer_in_manifest {
        lock_options.exclude_newer = lock.tool.rig.exclude_newer.clone();
        lock_options.exclude_newer_span = lock.tool.rig.exclude_newer_span.clone();
    }
    if !solve.prefer_binary_in_manifest {
        lock_options.prefer_binary = lock.tool.rig.prefer_binary;
    }
    if lock.tool.rig != lock_options {
        return Ok(false);
    }
    if let Some(platforms) = &solve.platforms {
        if !lock_has_platforms(&lock, platforms) {
            return Ok(false);
        }
    }
    if let Some(r_versions) = &solve.r_versions {
        if !lock_has_r_versions(&lock, r_versions) {
            return Ok(false);
        }
    }
    let req = solve.merged.dependencies.iter().find(|d| d.name == "R");
    let direct_deps: Vec<DepVersionSpec> = solve
        .merged
        .dependencies
        .iter()
        .filter(|d| d.name != "R" && !BASE_PKGS.contains(&d.name.as_str()))
        .cloned()
        .collect();
    let no_upgrades = HashSet::new();
    let git_sources = resolve_git_sources(
        &solve.git_deps,
        &solve.own_packages(),
        &existing_git_shas(&lock, &no_upgrades),
        &existing_release_refs(&lock, &no_upgrades),
    )?;
    Ok(!lock.targets.is_empty()
        && lock.targets.iter().all(|target| {
            req.is_none_or(|r| r.satisfies(&target.r_version).unwrap_or(false))
                && lock_target_satisfies(target, &direct_deps)
                && lock_target_git_sources_fresh(target, &git_sources)
                && lock_target_repos_fit(target, &solve.repos)
        }))
}

/// Whether `lock` has exactly the targets that the manifest's `platforms`
/// resolve to, for each R version of the lock, see [`lock_platform_specs`].
/// A platform that cannot be resolved means it does not.
fn lock_has_platforms(lock: &RprojLock, platforms: &[String]) -> bool {
    let have: HashSet<(String, String)> = lock
        .targets
        .iter()
        .map(|t| (t.r_version.clone(), t.platform.clone()))
        .collect();
    let mut want: HashSet<(String, String)> = HashSet::new();
    for (rver, _) in &have {
        for platform in platforms {
            let Ok((target, _)) = proj_binary_target_quiet(Some(platform), rver) else {
                return false;
            };
            want.insert((rver.clone(), solve_platform_key(target.map(|t| t.name()))));
        }
    }
    have == want
}

/// Whether `lock` has targets for exactly the R versions of the manifest's
/// `r-versions`: each of them is in the lock, and the lock has no other.
/// `4.5` names any `4.5.x`, see [`r_version_matches`], and `release` and
/// other names are looked up the same way as for `rig proj lock`, see
/// [`resolve_binary_target_r_version`].
fn lock_has_r_versions(lock: &RprojLock, r_versions: &[String]) -> bool {
    let have: HashSet<&str> = lock.targets.iter().map(|t| t.r_version.as_str()).collect();
    let mut want: Vec<String> = vec![];
    for version in r_versions {
        let Ok(version) = resolve_binary_target_r_version(version) else {
            return false;
        };
        want.push(version);
    }
    want.iter()
        .all(|w| have.iter().any(|h| r_version_matches(w, h)))
        && have
            .iter()
            .all(|h| want.iter().any(|w| r_version_matches(w, h)))
}

/// Whether every package of a lock target comes from the repository the
/// project's pins say, and none of the unpinned ones from an explicit
/// repository, see [`ProjRepos::locked_repository_fits`]. Packages that do
/// not come from a repository, git, URL and local ones, and the project
/// itself, always fit.
fn lock_target_repos_fit(target: &RprojLockTarget, repos: &ProjRepos) -> bool {
    target.packages.iter().all(|pkg| {
        pkg.is_project
            || pkg.metadata.contains_key(REMOTE_TYPE_FIELD)
            || repos.locked_repository_fits(&pkg.package, pkg.repository.as_deref())
    })
}

/// The `--upgrade-package` arguments, as package name and version
/// requirement pairs. They have the same `<package>@<requirement>` syntax as
/// `rig proj add`'s, see [`parse_add_spec`].
pub(crate) fn parse_upgrade_packages(
    args: &ArgMatches,
) -> Result<Vec<(String, String)>, Box<dyn Error>> {
    args.get_many::<String>("upgrade-package")
        .map(|vs| vs.map(|v| parse_add_spec(v)).collect())
        .unwrap_or_else(|| Ok(vec![]))
}

/// Lock the project in `root` for this machine only, for `r_version` if
/// given, else for the R version `proj_lock_r_version` picks. This is what
/// the environment of a script with inline metadata needs: it is created
/// and used on the same machine, so the other platforms would only make the
/// first run slower.
///
/// `arch` is the architecture of the R to lock for, if it is not the
/// machine's own, e.g. an x86_64 R on an arm64 Mac or on Windows on ARM.
///
/// `upgrade` and `upgrade_packages` are `rig run`'s `--upgrade` and
/// `--upgrade-package`, with the same meaning as for `rig proj lock`.
pub(crate) fn proj_lock_host(
    root: &Path,
    r_version: Option<String>,
    arch: Option<&str>,
    upgrade: bool,
    upgrade_packages: Vec<(String, String)>,
    args: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    let platforms: Vec<String> = arch
        .filter(|arch| is_foreign_arch(arch))
        .and_then(|arch| host_platform_for_arch(std::env::consts::OS, arch))
        .into_iter()
        .collect();
    let opts = ProjLockOptions {
        r_versions: r_version.into_iter().collect(),
        upgrade,
        upgrade_packages,
        host_only: platforms.is_empty(),
        platforms,
        ..Default::default()
    };
    proj_lock(root, &opts, args)
}

/// The directory `rig proj lock` and `rig proj sync` work on: the workspace a
/// project belongs to, else the project itself, else the current directory --
/// which is where `proj_read_solve_roots` reports the missing manifest.
///
/// A workspace has one lock file and one library, both at its root, so a
/// command run in a member directory has to act on the whole workspace.
pub(crate) fn proj_lock_root() -> Result<PathBuf, Box<dyn Error>> {
    let cwd = std::env::current_dir()?;
    if let Some(workspace) = find_workspace_root(&cwd)? {
        if workspace != cwd {
            let msg = format!("Using the workspace at {}", workspace.display());
            OUTPUT.info(&msg);
        }
        return Ok(workspace);
    }
    Ok(find_project_root(&cwd).unwrap_or(cwd))
}

/// Report what `rig proj` knows about the project at or above the current
/// directory: the manifest, the lock file, and whether the local `.rvenv`
/// environment is in sync with it. Read-only -- never solves or syncs.
fn sc_proj_status(
    args: &ArgMatches,
    projargs: &ArgMatches,
    mainargs: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    let json = args.get_flag("json") || projargs.get_flag("json") || mainargs.get_flag("json");
    let root = proj_lock_root()?;

    let mut warnings: Vec<String> = vec![];

    // Read every piece by hand rather than through the usual helpers: those
    // bail (and some log their own error) on a problem that here should only
    // drop that one section and warn, not take down the rest of the report.
    let manifest_path = root.join(RPROJ_MANIFEST_FILE);
    let manifest: Option<Rproj> = if manifest_path.exists() {
        match fs::read_to_string(&manifest_path)
            .map_err(|e| e.to_string())
            .and_then(|text| toml::from_str::<Rproj>(&text).map_err(|e| e.to_string()))
        {
            Ok(m) => Some(m),
            Err(e) => {
                warnings.push(format!("Could not read {}: {}", RPROJ_MANIFEST_FILE, e));
                None
            }
        }
    } else {
        None
    };

    let lock_path = root.join(RPROJ_LOCK_FILE);
    let lock: Option<RprojLock> = if lock_path.exists() {
        match fs::read_to_string(&lock_path)
            .map_err(|e| e.to_string())
            .and_then(|text| RprojLock::parse(&text).map_err(|e| e.to_string()))
        {
            Ok(lock) => Some(lock),
            Err(e) => {
                warnings.push(format!("Could not read {}: {}", RPROJ_LOCK_FILE, e));
                None
            }
        }
    } else {
        None
    };

    // Whether the lock file still fits the manifest, the same check as
    // `rig proj lock --check`, e.g. after a hand edit of `rproj.toml`.
    let lock_current = if manifest.is_some() && lock.is_some() {
        OUTPUT.set_quiet(true);
        let fits = lock_fits_manifest(&root);
        OUTPUT.set_quiet(false);
        match fits {
            Ok(fits) => Some(fits),
            Err(e) => {
                warnings.push(format!(
                    "Could not check whether {} is up to date: {}",
                    RPROJ_LOCK_FILE, e
                ));
                None
            }
        }
    } else {
        None
    };

    // R started directly needs the whole shim. Other `rig proj` commands
    // fill it in, but say so here, because a file that is missing from a
    // fresh clone is probably kept out of git by an ignore rule.
    if manifest.is_some() {
        let missing = missing_shim_files(&project_shim_library(&root));
        if !missing.is_empty() {
            warnings.push(format!(
                "Missing from {}: {}. Run `rig proj sync` to fill them in, and \
                 commit all of {}; check that your ignore rules (e.g. *.rds) do \
                 not exclude them",
                RVENV_SHIM_DIR,
                missing.join(", "),
                RVENV_SHIM_DIR
            ));
        }
    }

    let cfg = match read_rvenv_cfg(&root) {
        Ok(cfg) => cfg,
        Err(e) => {
            warnings.push(format!("Could not read {}: {}", RVENV_CFG_FILE, e));
            None
        }
    };
    let sync_reason = if cfg.is_some() {
        match rvenv_sync_needed(&root) {
            Ok(reason) => reason,
            Err(e) => {
                warnings.push(format!(
                    "Could not check whether the environment is in sync: {}",
                    e
                ));
                None
            }
        }
    } else {
        None
    };

    if json {
        print_proj_status_json(
            &root,
            &manifest,
            &lock,
            lock_current,
            &cfg,
            &sync_reason,
            &warnings,
        )
    } else {
        print_proj_status(
            &root,
            &manifest,
            &lock,
            lock_current,
            &cfg,
            &sync_reason,
            &warnings,
        )
    }
}

/// The plain-text report of [`sc_proj_status`].
fn print_proj_status(
    root: &Path,
    manifest: &Option<Rproj>,
    lock: &Option<RprojLock>,
    lock_current: Option<bool>,
    cfg: &Option<RvenvCfg>,
    sync_reason: &Option<String>,
    warnings: &[String],
) -> Result<(), Box<dyn Error>> {
    println!("{} {}", OUTPUT.heading("Project:"), root.display());
    println!();

    match manifest {
        Some(m) => {
            println!(
                "{} {} {}",
                OUTPUT.heading("Manifest:"),
                m.project.name,
                m.project.version
            );
            if let Some(ws) = &m.workspace {
                if !ws.members.is_empty() {
                    match workspace_members(root, ws) {
                        Ok(dirs) => {
                            println!("Workspace members ({}):", dirs.len());
                            for dir in &dirs {
                                match proj_read_manifest(dir) {
                                    Ok(member) => println!(
                                        "  {} {}",
                                        member.project.name, member.project.version
                                    ),
                                    Err(e) => {
                                        println!("  {}: could not read: {}", dir.display(), e)
                                    }
                                }
                            }
                        }
                        Err(e) => println!("Workspace members: could not list: {}", e),
                    }
                }
            }
            let groups = m.dependency_group_roots()?;
            if !groups.is_empty() {
                let mut names: Vec<&String> = groups.keys().collect();
                names.sort();
                println!("Dependencies:");
                for name in names {
                    println!("  {}: {}", name, groups[name].len());
                }
            }
        }
        None => println!(
            "{} none, run `rig proj init` first",
            OUTPUT.heading("Manifest:")
        ),
    }
    println!();

    match lock {
        Some(lock) => {
            println!(
                "{} {} (version {})",
                OUTPUT.heading("Lock file:"),
                RPROJ_LOCK_FILE,
                lock.version
            );
            match lock_current {
                Some(true) => println!(
                    "  {}up to date with {}",
                    OUTPUT.mark(true),
                    RPROJ_MANIFEST_FILE
                ),
                Some(false) => println!(
                    "  {}out of date with {}, run `rig proj lock`",
                    OUTPUT.mark(false),
                    RPROJ_MANIFEST_FILE
                ),
                None => {}
            }
            // The rule spans all three columns, plus the two 3-space gaps.
            let width = |header: &str, cell: fn(&RprojLockTarget) -> usize| {
                lock.targets
                    .iter()
                    .map(cell)
                    .chain([header.len()])
                    .max()
                    .unwrap_or(0)
            };
            let rule = width("R version", |t| t.r_version.len())
                + width("Platform", |t| t.platform.len())
                + width("Packages", |t| t.packages.len().to_string().len())
                + 6;
            let mut tab: Table = Table::new("  {:<}   {:<}   {:<}");
            tab.add_row(row!("R version", "Platform", "Packages"));
            tab.add_heading(format!("  {}", "-".repeat(rule)));
            for target in &lock.targets {
                tab.add_row(row!(
                    &target.r_version,
                    &target.platform,
                    target.packages.len().to_string()
                ));
            }
            print!("{}", tab);
        }
        None => println!(
            "{} none, run `rig proj lock` first",
            OUTPUT.heading("Lock file:")
        ),
    }
    println!();

    match cfg {
        Some(cfg) => {
            println!(
                "{} R {} ({}, {})",
                OUTPUT.heading("Environment:"),
                cfg.r_version,
                cfg.platform,
                cfg.r_arch
            );
            match sync_reason {
                None => println!("  {}up to date with {}", OUTPUT.mark(true), RPROJ_LOCK_FILE),
                Some(reason) => println!(
                    "  {}out of date: {}, run `rig proj sync`",
                    OUTPUT.mark(false),
                    reason
                ),
            }
        }
        None => println!(
            "{} none, run `rig proj sync` first",
            OUTPUT.heading("Environment:")
        ),
    }

    if !warnings.is_empty() {
        println!();
        for warning in warnings {
            OUTPUT.warn(warning);
        }
    }

    Ok(())
}

/// The `--json` report of [`sc_proj_status`].
fn print_proj_status_json(
    root: &Path,
    manifest: &Option<Rproj>,
    lock: &Option<RprojLock>,
    lock_current: Option<bool>,
    cfg: &Option<RvenvCfg>,
    sync_reason: &Option<String>,
    warnings: &[String],
) -> Result<(), Box<dyn Error>> {
    let mut warnings = warnings.to_vec();

    let manifest_json = match manifest {
        Some(m) => {
            let workspace_members_json: Vec<serde_json::Value> = match &m.workspace {
                Some(ws) if !ws.members.is_empty() => match workspace_members(root, ws) {
                    Ok(dirs) => dirs
                        .iter()
                        .filter_map(|dir| match proj_read_manifest(dir) {
                            Ok(member) => Some(serde_json::json!({
                                "name": member.project.name,
                                "version": member.project.version,
                            })),
                            Err(e) => {
                                warnings.push(format!("Could not read {}: {}", dir.display(), e));
                                None
                            }
                        })
                        .collect(),
                    Err(e) => {
                        warnings.push(format!("Could not list workspace members: {}", e));
                        vec![]
                    }
                },
                _ => vec![],
            };
            let mut groups: Vec<(String, usize)> = m
                .dependency_group_roots()?
                .into_iter()
                .map(|(name, deps)| (name, deps.len()))
                .collect();
            groups.sort();
            serde_json::json!({
                "name": m.project.name,
                "version": m.project.version,
                "workspace_members": workspace_members_json,
                "dependency_groups": groups.into_iter().collect::<BTreeMap<_, _>>(),
            })
        }
        None => serde_json::Value::Null,
    };

    let lock_json = match lock {
        Some(lock) => {
            let targets: Vec<serde_json::Value> = lock
                .targets
                .iter()
                .map(|t| {
                    serde_json::json!({
                        "r_version": t.r_version,
                        "platform": t.platform,
                        "package_count": t.packages.len(),
                    })
                })
                .collect();
            serde_json::json!({
                "version": lock.version,
                "up_to_date": lock_current,
                "targets": targets,
            })
        }
        None => serde_json::Value::Null,
    };

    let sync_json = match cfg {
        Some(cfg) => serde_json::json!({
            "r_version": cfg.r_version,
            "r_arch": cfg.r_arch,
            "platform": cfg.platform,
            "up_to_date": sync_reason.is_none(),
            "reason": sync_reason,
        }),
        None => serde_json::Value::Null,
    };

    let out = serde_json::json!({
        "root": root.display().to_string(),
        "manifest": manifest_json,
        "lock": lock_json,
        "sync": sync_json,
        "warnings": warnings,
    });
    println!("{}", serde_json::to_string_pretty(&out)?);
    Ok(())
}

/// The R version to solve the project for, when the caller did not name one:
/// the default R version if the manifest's `R` requirement allows it, else the
/// newest installed R that does, else the current R release.
///
/// The version does not have to be installed. `rig proj lock` never runs R,
/// and `rig proj sync` installs the R version the lock file names.
pub(crate) fn proj_lock_r_version(
    deps: &PackageDependencies,
    args: &ArgMatches,
) -> Result<String, Box<dyn Error>> {
    let req = deps.dependencies.iter().find(|d| d.name == "R");
    let allowed = |version: &str| match req {
        Some(req) => req.satisfies(version).unwrap_or(false),
        None => true,
    };

    if let Some(rv) = get_default_r_version()? {
        if allowed(&rv) {
            return Ok(rv);
        }
        debug!(
            "The default R ({}) does not satisfy the project's R {}",
            rv,
            r_requirement(req)
        );
    }

    // The newest installed R the manifest allows, so that a project needing
    // an R other than the default one does not have to download one.
    let mut installed: Vec<RPackageVersion> = sc_get_list_details()?
        .iter()
        .filter_map(|v| v.version.as_deref())
        .filter(|v| allowed(v))
        .filter_map(|v| RPackageVersion::from_str(v).ok())
        .collect();
    installed.sort();
    if let Some(rv) = installed.pop() {
        let msg = format!(
            "Solving for R {}, the project needs R {}.",
            rv,
            r_requirement(req)
        );
        OUTPUT.info(&msg);
        return Ok(rv.original);
    }

    // Nothing installed will do, so the project needs an R it does not have
    // yet. The current release is the only version to pick without asking,
    // and `rig proj sync` installs it.
    match resolve_release_r_version(args) {
        Some(rv) if allowed(&rv) => {
            let msg = format!(
                "Solving for the current R release ({}), the project needs R {}.",
                rv,
                r_requirement(req)
            );
            OUTPUT.info(&msg);
            Ok(rv)
        }
        _ => {
            let msg = format!(
                "No R version satisfies the project's R {}, specify one with --r-version.",
                r_requirement(req)
            );
            bail!("{}", msg)
        }
    }
}

/// A manifest's `R` requirement as it reads in `rproj.toml`, e.g. `>= 4.5`,
/// for the messages of [`proj_lock_r_version`].
fn r_requirement(req: Option<&DepVersionSpec>) -> String {
    let constraints = match req {
        Some(req) => &req.constraints,
        None => return "*".to_string(),
    };
    if constraints.is_empty() {
        return "*".to_string();
    }
    constraints
        .iter()
        .map(|c| format!("{} {}", c.constraint_type, c.version))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The platforms `proj_lock` solves for, given `--platform` and
/// `--add-platform`. With no `--platform`, solve for this machine plus the
/// three other platforms a project typically needs to run on: Windows, a
/// generic glibc Linux build (P3M's "manylinux" distro-independent build,
/// covering any glibc-based x86_64 distro P3M has no specific build for),
/// and macOS on arm64, plus a source-only target (`source`), so the lock
/// file also works on platforms with no binaries. Each platform string is
/// fully explicit
/// (arch-vendor-os), so it resolves the same regardless of which OS `rig
/// proj lock` itself runs on; only "this machine" (`None`) depends on the
/// host. `--add-platform` extends that set (or an explicit `--platform`
/// list) instead of replacing it. Duplicates (e.g. "this machine" already
/// being macOS arm64, or a redundant `--add-platform`) are dropped before
/// solving, by the resolved-target dedup in `proj_lock`, so a redundant
/// solve is never dispatched in the first place.
///
/// The manifest's `platforms` setting in `[tool.rig]` (`manifest`, see
/// [`Rproj::platforms`]) replaces the default set, and `--platform` replaces
/// both. The manifest's list is taken as is, this machine is not added to it.
fn lock_platform_specs(opts: &ProjLockOptions, manifest: Option<&[String]>) -> Vec<Option<String>> {
    if opts.host_only {
        return vec![None];
    }
    let mut specs: Vec<Option<String>> = if !opts.platforms.is_empty() {
        opts.platforms.iter().cloned().map(Some).collect()
    } else if let Some(platforms) = manifest {
        platforms.iter().cloned().map(Some).collect()
    } else {
        vec![
            None,
            Some("x86_64-w64-mingw32".to_string()),
            Some("x86_64-unknown-linux-gnu-manylinux_2_28".to_string()),
            Some("aarch64-apple-darwin".to_string()),
            Some("source".to_string()),
        ]
    };
    specs.extend(opts.add_platforms.iter().cloned().map(Some));
    specs
}

/// The R versions `proj_lock` solves for: `--r-version`, or else the
/// manifest's `r-versions` setting in `[tool.rig]` (`manifest`, see
/// [`Rproj::r_versions`]). `None` if neither is given, then
/// `proj_lock_r_version` picks one.
fn lock_r_versions(opts: &ProjLockOptions, manifest: Option<&[String]>) -> Option<Vec<String>> {
    if !opts.r_versions.is_empty() {
        Some(opts.r_versions.clone())
    } else {
        manifest.map(|versions| versions.to_vec())
    }
}

/// Solve the dependencies of the project in `root` for every `(R version,
/// platform)` combination `opts` asks for (a cross product of
/// `opts.r_versions` and the platforms from [`lock_platform_specs`]), and
/// write them all into `rproj.lock`. An empty `opts.r_versions` picks one R
/// version the usual way (`proj_lock_r_version`).
fn proj_lock(root: &Path, opts: &ProjLockOptions, args: &ArgMatches) -> Result<(), Box<dyn Error>> {
    // Do this first, to report local errors early
    let solve = proj_read_solve_roots(root)?;
    let pkg_deps = &solve.merged;
    let mut repos = solve.repos.clone();
    if let Some(over) = &opts.repos {
        repos.apply_args(over)?;
    }
    repos.check()?;

    // Lock itself never reads `.Renviron`/`.rvenvlib` -- they only matter for
    // R started directly -- but fill them in if missing, same as sync/run.
    ensure_rvenv_files(root)?;

    if solve.members.len() > 1 {
        let names = solve
            .roots
            .iter()
            .map(|r| r.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let msg = format!(
            "Locking {} workspace members together: {}",
            solve.members.len(),
            names
        );
        OUTPUT.info(&msg);
    }

    // Each R version has to satisfy the manifest's own `R` requirement,
    // otherwise the solve either fails or produces a lock file for an R the
    // project rules out. An `--r-version` (or the manifest's `r-versions`) is
    // taken as given, the solver reports the conflict if there is one. With
    // none given, the default logic in `proj_lock_r_version` picks the one
    // version to solve for.
    let rvers: Vec<String> = match lock_r_versions(opts, solve.r_versions.as_deref()) {
        Some(rvers) => rvers,
        None => vec![proj_lock_r_version(pkg_deps, args)?],
    };
    let platform_specs = lock_platform_specs(opts, solve.platforms.as_deref());

    // Resolve and dedup every `(rver, platform)` pair up front, sequentially,
    // before any solving starts. This does two things: it decides the dedup
    // winner the same way as before (first pair in CLI order wins a given
    // resolved key), and it means the parallel solve below never wastes a
    // thread solving a target that would just be thrown away afterwards
    // (which the old post-solve dedup did routinely -- e.g. "this machine"
    // resolving to the same target as one of the three fixed platforms).
    // Dedup is keyed on the resolved `(r_version, platform)` pair, not the
    // raw CLI strings: two `--platform` spellings (e.g. "macos" and a full
    // platform triple for the same machine) can resolve to the same target.
    struct SolveTarget {
        rver: String,
        target: Option<BinaryTarget>,
        platform_key: String,
        /// The Bioconductor release the target solves with, if any.
        bioc_version: Option<String>,
    }
    let mut solve_targets: Vec<SolveTarget> = vec![];
    let mut seen: HashSet<(String, String)> = HashSet::new();
    // Warned about once each below, not once per (R version, platform) pair.
    let mut target_notes: BTreeSet<TargetNote> = BTreeSet::new();

    for rver in &rvers {
        for platform in &platform_specs {
            let (target, note) = proj_binary_target_quiet(platform.as_ref(), rver)?;
            if let Some(note) = note {
                target_notes.insert(note);
            }

            // Mirrors how `RprojLockTarget::from_solution` derives the
            // target's `platform` field (src/rproj.rs): every source-only
            // solve is recorded as `source`, so they all dedup onto one
            // target, e.g. "this machine" having no binaries and the default
            // `source` platform.
            let platform_key = target
                .as_ref()
                .map(|t| t.name())
                .unwrap_or_else(|| "source".to_string());
            let key = (rver.clone(), platform_key.clone());
            if !seen.insert(key.clone()) {
                // Not worth a warning: with the default platform set, "this
                // machine" routinely resolves to the same target as one of
                // the three fixed platforms.
                debug!("Skipping duplicate target R {} / {}", key.0, key.1);
                continue;
            }

            solve_targets.push(SolveTarget {
                rver: rver.clone(),
                target,
                platform_key,
                bioc_version: None,
            });
        }
    }
    // Even if the lock turns out to be up to date: e.g. an `--add-platform`
    // falling back to the generic Linux build that is already locked.
    for note in &target_notes {
        note.report();
    }

    // The manifest's own direct dependencies, i.e. what a target's lock has
    // to still satisfy to be reused untouched -- same name/BASE_PKGS scope
    // `RprojLockTarget::from_solution` uses for `packages`, since that's the
    // universe `lock_target_satisfies` looks names up in.
    let direct_deps: Vec<DepVersionSpec> = solve
        .merged
        .dependencies
        .iter()
        .filter(|d| d.name != "R" && !BASE_PKGS.contains(&d.name.as_str()))
        .cloned()
        .collect();

    // `--upgrade` and `--no-cache` both skip reading the existing lock at
    // all, forcing every target to solve fresh -- same as a first `rig proj
    // lock`, or one recovering from a corrupt/outdated lockfile.
    let existing_lock = if opts.upgrade || crate::cache::no_cache() {
        None
    } else {
        read_existing_lock(root)
    };
    // The types of the repositories, from the existing lock if their URL has
    // not changed, detected otherwise.
    repos.resolve_types(
        existing_lock
            .as_ref()
            .map(|l| l.tool.rig.repositories.as_slice())
            .unwrap_or_default(),
    );

    warn_unknown_upgrade_packages(
        &opts.upgrade_packages,
        &solve.merged,
        existing_lock.as_ref(),
    );
    for (name, locked, latest) in repos.newer_curated_snapshots() {
        OUTPUT.info(&format!(
            "Curated repository `{}` stays at transaction {} of the lock file, \
             it has a newer one, {}. Run `rig proj lock --upgrade` to update",
            name, locked, latest
        ));
    }

    // `--exclude-newer` and `--prefer-binary` win over the manifest's
    // settings, `--prefer-binary=0` turns a manifest's `prefer-binary` off.
    // A lock solved with different options cannot be reused, see
    // `resolve_lock_options`.
    let exclude_newer = opts.exclude_newer.as_ref().or(solve.exclude_newer.as_ref());
    let prefer_binary = match opts.prefer_binary {
        Some(n) => prefer_binary_lookback(n),
        None => solve.prefer_binary,
    };
    let lock_options = resolve_lock_options(
        exclude_newer,
        prefer_binary,
        &repos,
        existing_lock.as_ref().map(|l| &l.tool.rig),
    )?;
    let options_match = existing_lock
        .as_ref()
        .is_some_and(|l| l.tool.rig == lock_options);
    if let Some(cutoff) = &lock_options.exclude_newer {
        let msg = format!("Ignoring package versions published after {}", cutoff);
        OUTPUT.info(&msg);
    }
    // The cutoff can choose between the Bioconductor releases of an R version.
    let bioc = repos.bioc_setting();
    for st in &mut solve_targets {
        st.bioc_version =
            solve_bioc_version(&bioc, &st.rver, lock_options.exclude_newer.as_deref());
    }

    // Resolve every git/GitHub dependency once, up front, instead of letting
    // each solve target fetch it on its own -- see `resolve_git_sources`.
    // `--upgrade` (folded into `existing_lock` above) skips `existing_git_shas`
    // and `existing_release_refs` (empty maps) so every git dependency
    // re-resolves against its remote instead of reusing whatever commit (or,
    // for a `release = true` dependency, whatever tag) the existing lock file
    // already pinned it to.
    // `--upgrade-package` leaves the packages it names out, so a git
    // dependency among them re-resolves, too.
    let upgrade_names: HashSet<String> = opts
        .upgrade_packages
        .iter()
        .map(|(n, _)| n.clone())
        .collect();
    let (mut known_shas, known_releases) = match &existing_lock {
        Some(lock) => (
            existing_git_shas(lock, &upgrade_names),
            existing_release_refs(lock, &upgrade_names),
        ),
        None => (HashMap::new(), HashMap::new()),
    };
    known_shas.extend(opts.locked_git_shas.clone());
    let git_sources = resolve_git_sources(
        &solve.git_deps,
        &solve.own_packages(),
        &known_shas,
        &known_releases,
    )?;

    // For a package project (see `solve.self_alias`): the project's own
    // content digest, resolved once up front the same way `git_sources` is
    // above, and reused both to decide whether an existing target's own
    // package entry is still fresh (`project_fresh` below) and to build that
    // entry when a target does need solving (further down). Recomputed on
    // every `rig proj lock`, unconditionally, the same as a real `path`
    // dependency's digest -- so editing the project's own source, or
    // renaming/re-versioning it, forces a fresh lock the same way a changed
    // dependency does.
    let root_abs = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let self_sha = solve
        .self_alias
        .as_ref()
        .map(|_| compute_dir_stat_digest(&root_abs, true).unwrap_or_default());

    let project_fresh = |target: &RprojLockTarget| {
        project_entry_fresh(
            target,
            solve.self_alias.as_ref(),
            &root_abs,
            self_sha.as_ref(),
        )
    };

    // Every target the existing lock already satisfies, reused byte-for-byte
    // instead of solved again -- the "a lockfile is sticky until you ask to
    // upgrade" behavior `Cargo.lock`/`uv.lock` have, now covering CRAN/PPM
    // dependencies too (git/GitHub already got it via `known_shas` above).
    // Only if the lock was solved with the same options, though: e.g. a new
    // `--exclude-newer` cutoff can rule out versions the lock pins.
    // `--upgrade-package` re-solves every target, with the existing lock's
    // versions as preferences, so only the named packages move.
    let mut reused: Vec<RprojLockTarget> = vec![];
    let mut to_solve: Vec<&SolveTarget> = vec![];
    for st in &solve_targets {
        let existing = existing_lock
            .as_ref()
            .filter(|_| {
                options_match
                    && opts.upgrade_packages.is_empty()
                    && opts.locked_versions.is_empty()
                    && opts.locked_git_shas.is_empty()
            })
            .and_then(|lock| {
                existing_lock_satisfies(
                    lock,
                    &st.rver,
                    &st.platform_key,
                    &direct_deps,
                    &git_sources,
                )
                .filter(project_fresh)
                // Solved with another Bioconductor release, or without one.
                .filter(|t| t.bioc_version == st.bioc_version)
                // A package from another repository than its pin says.
                .filter(|t| lock_target_repos_fit(t, &repos))
            });
        match existing {
            Some(target) => reused.push(target),
            None => to_solve.push(st),
        }
    }

    // Every requested target was already satisfied: no metadata to refresh,
    // no solving to do. Still only a no-op if the existing lock doesn't also
    // carry stray targets outside this request (e.g. a previous `--r-version
    // 4.3,4.4` narrowed to `--r-version 4.3`) -- those have to be dropped, so
    // the file gets rewritten even though nothing needed solving.
    let existing_count = existing_lock.as_ref().map_or(0, |l| l.targets.len());
    let label = opts.lockfile_label.as_deref().unwrap_or(RPROJ_LOCK_FILE);
    if to_solve.is_empty() && reused.len() == existing_count {
        OUTPUT.success(&format!("{} is already up to date", label));
        return Ok(());
    }

    if !reused.is_empty() {
        OUTPUT.info(&format!(
            "{} of {} targets already up to date",
            reused.len(),
            solve_targets.len()
        ));
    }
    if existing_count > reused.len() + to_solve.len() {
        OUTPUT.info(&format!(
            "Dropping {} target(s) no longer requested",
            existing_count - reused.len() - to_solve.len()
        ));
    }

    let multi = to_solve.len() > 1;
    if !to_solve.is_empty() {
        // Refresh the shared package metadata cache once, sequentially, before
        // fanning the solves out to threads below. Each solve's
        // `DbSourcePackageLoader::new()` would otherwise do this too, but
        // finding it already fresh, it becomes a cheap read instead of every
        // thread racing to update the same on-disk cache at once.
        let mut all_repos: Vec<PkgRepo> = vec![];
        for st in &to_solve {
            for repo in repos.pkg_repos(st.bioc_version.as_deref()) {
                if !all_repos.contains(&repo) {
                    all_repos.push(repo);
                }
            }
        }
        ensure_repos_fresh(&all_repos)?;

        let source_only = solve_targets.iter().all(|t| t.target.is_none());
        if opts.prefer_binary.is_some_and(|n| n > 0) && source_only {
            OUTPUT.warn("There are no binary packages to prefer, ignoring --prefer-binary");
        }

        // The solves below run in parallel, so each one printing its own status
        // lines would give N interleaved copies of them. Report the phases once,
        // for the whole batch, instead (`report_status: false` below).
        OUTPUT.status("Downloading binary package metadata");
        if multi {
            OUTPUT.status(&format!(
                "Solving dependencies for {} targets",
                to_solve.len()
            ));
        } else {
            OUTPUT.status("Solving dependencies");
        }
    }

    // A single solver over the full CRAN version history: it picks the
    // latest in-range version of each package first and only falls back to
    // older versions when a constraint forces it, so the common case still
    // resolves to the latest versions. With `--prefer-binary` it also falls
    // back to an older version to get a binary package instead of a source
    // one. Independent targets (different R versions and/or platforms) don't
    // share any solver state, so they solve in parallel, one thread per
    // target.
    //
    // A target that has to be solved again still keeps the versions the
    // existing lock pins for it, where they fit, so e.g. adding a dependency
    // does not upgrade everything else. Only `--upgrade` (and `--no-cache`),
    // which ignore the existing lock, solve from scratch.
    let overrides: Vec<(String, String)> = opts
        .upgrade_packages
        .iter()
        .chain(&opts.locked_versions)
        .cloned()
        .collect();
    let overrides = upgrade_overrides(&overrides)?;
    // A locked version wins over the version of the existing lock.
    let mut pref_skip = upgrade_names.clone();
    pref_skip.extend(opts.locked_versions.iter().map(|(n, _)| n.clone()));
    let pins_of = |st: &SolveTarget| SolvePins {
        preferred: existing_lock
            .as_ref()
            .map(|lock| lock_target_preferences(lock, &st.rver, &st.platform_key, &pref_skip))
            .unwrap_or_default(),
        overrides: overrides.clone(),
    };
    type SolveResult = (RPackageRegistry, RegistrySolution);
    let solved: Vec<(String, String, Result<SolveResult, String>)> = to_solve
        .par_iter()
        .map(|st| {
            let pins = pins_of(st);
            let bioc_version = st.bioc_version.as_deref();
            let result = sc_proj_solve_deps(
                &st.rver,
                &solve.roots,
                solve.self_alias.as_ref(),
                &git_sources,
                st.target.clone(),
                st.target.as_ref().map(BinaryTarget::os_type),
                lock_options.prefer_binary,
                lock_options.exclude_newer.as_deref(),
                &repos.pkg_repos(bioc_version),
                &repos.repo_filter(bioc_version),
                &pins,
                false,
            )
            .map_err(|e| e.to_string());
            (st.rver.clone(), st.platform_key.clone(), result)
        })
        .collect();

    let mut targets: Vec<RprojLockTarget> = reused;
    let mut summaries: Vec<TargetSolution> = vec![];
    let mut policy_notes = PolicyNotes::default();
    for (rver, platform_key, result) in solved {
        let (registry, solution) = match result {
            Ok(v) => v,
            // The failing solve logged itself inside `sc_proj_solve_deps` but
            // left the printing to here, so that a batch of parallel solves
            // shows one failure instead of one message per failing thread. The
            // message already names the target it belongs to. This aborts the
            // whole `proj lock` command, same as the old sequential `?` did;
            // printing it here is what makes it visible, since `error!` only
            // reaches the log file in interactive mode.
            Err(msg) => {
                report_solve_failure(&msg);
                bail!(ReportedError(msg));
            }
        };

        policy_notes.add(&registry, &solution);
        let mut target = RprojLockTarget::from_solution(&registry, &solution);
        let groups = compute_package_groups(&solve.group_roots, &target.packages);
        let extra_groups = compute_package_groups(&solve.extra_roots, &target.packages);
        for pkg in target.packages.iter_mut() {
            if let Some(names) = groups.get(&pkg.package) {
                pkg.groups = names.clone();
            }
            if let Some(names) = extra_groups.get(&pkg.package) {
                pkg.extra_groups = names.clone();
            }
        }

        // The project's own package, for a package project (`solve.self_alias`):
        // built directly rather than read off `solution`, since nothing may
        // actually depend on the project by name -- `self_alias` only makes it
        // *available* to the solver, it doesn't force it into the graph.
        if let Some(alias) = solve.self_alias.as_ref() {
            target
                .packages
                .push(project_lock_package(alias, &root_abs, self_sha.as_deref()));
        }

        target.direct_dependencies = direct_deps
            .iter()
            .map(|d| LockDirectDependency {
                name: d.name.clone(),
                constraint: format_constraints(&d.constraints),
            })
            .collect();
        debug!("Solved dependencies for R {} / {}", rver, platform_key);

        summaries.push(TargetSolution {
            r_version: rver.clone(),
            platform: platform_key.clone(),
            rows: solution_rows(&registry, &solution),
        });

        targets.push(target);
    }

    if !to_solve.is_empty() {
        if multi {
            OUTPUT.success(&format!(
                "Solved dependencies for {} targets",
                summaries.len()
            ));
        } else {
            OUTPUT.success("Solved dependencies");
        }

        // The targets mostly resolve to the same packages at the same versions, so
        // one merged table with the differences called out is both shorter and
        // easier to compare than one full table per target. The targets are the
        // cross product of the R versions and the platforms, so listing the two
        // separately says the same thing in fewer, shorter lines.
        let header = if multi {
            let rvers = dedup_in_order(to_solve.iter().map(|st| st.rver.as_str()));
            let platforms = dedup_in_order(to_solve.iter().map(|st| st.platform_key.as_str()));
            Some(format!(
                "R {}: {}\n{}: {}",
                if rvers.len() > 1 {
                    "versions"
                } else {
                    "version"
                },
                rvers.join(", "),
                if platforms.len() > 1 {
                    "Platforms"
                } else {
                    "Platform"
                },
                platforms.join(", ")
            ))
        } else {
            None
        };
        print_solution_table(&summaries, header.as_deref());
    }
    policy_notes.print();

    // Deterministic diffs: always the same order regardless of the order
    // --r-version/--platform were given in.
    targets.sort_by(|a, b| (&a.r_version, &a.platform).cmp(&(&b.r_version, &b.platform)));

    let mut rproj_lock = RprojLock {
        version: RPROJ_LOCK_VERSION,
        tool: RprojLockTool { rig: lock_options },
        targets,
    };
    relative_local_paths(&mut rproj_lock, root, &solve.relative_paths);
    // The versions of a mixed Package Manager repository are at its
    // `latest` snapshot or at a transaction, lock them at their own
    // snapshots.
    crate::repos::mixed::pin_lock(&mut rproj_lock);
    fs::write(root.join(RPROJ_LOCK_FILE), rproj_lock.to_toml()?)?;
    OUTPUT.success(&format!("Written project lockfile to {}", label));

    Ok(())
}

/// What the repositories' policies say about the packages of one or more
/// solutions: the picked versions with known vulnerabilities, and the
/// packages whose newer versions are blocked. Collected over the solves of
/// all targets, and printed once, see [`PolicyNotes::print`].
#[derive(Default)]
pub(crate) struct PolicyNotes {
    vulnerable: BTreeSet<String>,
    blocked: BTreeSet<String>,
}

impl PolicyNotes {
    pub fn add(&mut self, registry: &RPackageRegistry, solution: &RegistrySolution) {
        for (pkg, ver) in solution_to_sorted_vec(registry, solution).iter() {
            if pkg == "R" || BASE_PKGS.contains(&pkg.as_str()) || registry.is_local(pkg) {
                continue;
            }
            if let Some(vulns) = registry.vulnerabilities(pkg, &ver.version) {
                let list: Vec<String> = vulns.iter().map(|v| v.to_string()).collect();
                self.vulnerable.insert(format!(
                    "{} {} has known vulnerabilities: {}.",
                    pkg,
                    ver.version,
                    list.join(", ")
                ));
            }
            let newer: Vec<String> = registry
                .blocked_versions(pkg)
                .into_iter()
                .filter(|(v, _)| *v > ver.version)
                .map(|(v, reason)| format!("{} ({})", v, reason))
                .collect();
            if !newer.is_empty() {
                self.blocked.insert(format!(
                    "Using {} {}, the repository blocks {}.",
                    pkg,
                    ver.version,
                    newer.join(", ")
                ));
            }
        }
    }

    pub fn print(&self) {
        for msg in &self.blocked {
            OUTPUT.info(msg);
        }
        for msg in &self.vulnerable {
            OUTPUT.warn(msg);
        }
        if !self.vulnerable.is_empty() {
            OUTPUT.info("Run `rig audit` for details.");
        }
    }
}

/// What one solved target says about one package, for [`proj_lock`]'s summary.
#[derive(PartialEq)]
struct SolvedRow {
    version: String,
    /// `binary`, `source`, or empty for R and the base packages.
    kind: &'static str,
    /// With `--prefer-binary`, the newer version this one was traded for.
    held_back_from: Option<String>,
}

/// One solved target's contribution to [`proj_lock`]'s summary table.
struct TargetSolution {
    r_version: String,
    /// e.g. `macos-arm64`.
    platform: String,
    rows: BTreeMap<String, SolvedRow>,
}

/// One solved target's packages, keyed by package name.
fn solution_rows(
    registry: &RPackageRegistry,
    solution: &RegistrySolution,
) -> BTreeMap<String, SolvedRow> {
    let sorted_solution = solution_to_sorted_vec(registry, solution);
    let mut rows: BTreeMap<String, SolvedRow> = BTreeMap::new();
    for (pkg, ver) in sorted_solution.iter() {
        let kind = if pkg == "R" || BASE_PKGS.contains(&pkg.as_str()) {
            ""
        } else if ver.artifact.is_binary() {
            "binary"
        } else {
            "source"
        };
        // Only set when `--prefer-binary` traded this version for a binary, so
        // that a version an ordinary constraint pushed back is not reported as
        // if the flag had done it.
        let held_back_from = registry.held_back_from(pkg, ver).map(|latest| {
            debug!(
                "Held {} back to {} for a binary package, latest is {}",
                pkg, ver.version, latest
            );
            latest.to_string()
        });
        rows.insert(
            pkg.clone(),
            SolvedRow {
                version: ver.version.to_string(),
                kind,
                held_back_from,
            },
        );
    }
    rows
}

/// The value most targets agree on, with the first target breaking a tie.
fn majority<'a, T: Eq + std::hash::Hash>(values: impl Iterator<Item = &'a T> + Clone) -> &'a T {
    let mut counts: HashMap<&T, usize> = HashMap::new();
    for v in values.clone() {
        *counts.entry(v).or_insert(0) += 1;
    }
    let mut best: Option<(&T, usize)> = None;
    for v in values {
        let count = counts.get(v).copied().unwrap_or(0);
        // Strictly greater, so that a tie keeps the earlier target's value.
        if best.is_none_or(|(_, b)| count > b) {
            best = Some((v, count));
        }
    }
    best.expect("at least one target").0
}

/// The distinct values, in the order they first appear.
fn dedup_in_order<'a>(values: impl Iterator<Item = &'a str>) -> Vec<&'a str> {
    let mut seen: HashSet<&str> = HashSet::new();
    values.filter(|v| seen.insert(v)).collect()
}

/// `a, b and c`, for the target lists in the notes column.
fn join_labels(labels: &[&str]) -> String {
    match labels {
        [] => String::new(),
        [one] => one.to_string(),
        [rest @ .., last] => format!("{} and {}", rest.join(", "), last),
    }
}

/// Name the targets in `subset` (indices into `targets`) as briefly as the
/// matrix allows, for the notes column of [`solution_table`].
///
/// The targets are an R version × platform matrix, so a subset that is itself
/// a full block of that matrix is named by the axes that single it out: every
/// platform of one R version is "R 4.1", every R version of one platform is
/// "macos-arm64". Only a subset that does not line up with the matrix has to
/// name its targets one by one. The empty string means "all of them", which
/// the caller leaves unsaid.
fn describe_targets(subset: &[usize], targets: &[TargetSolution]) -> String {
    let all_rvers = dedup_in_order(targets.iter().map(|t| t.r_version.as_str()));
    let all_platforms = dedup_in_order(targets.iter().map(|t| t.platform.as_str()));
    let rvers = dedup_in_order(subset.iter().map(|&i| targets[i].r_version.as_str()));
    let platforms = dedup_in_order(subset.iter().map(|&i| targets[i].platform.as_str()));

    // Every target in the `rvers` × `platforms` block is in the subset, so the
    // two axes describe it exactly.
    let block = targets
        .iter()
        .filter(|t| {
            rvers.contains(&t.r_version.as_str()) && platforms.contains(&t.platform.as_str())
        })
        .count();
    if block == subset.len() {
        return match (
            rvers.len() == all_rvers.len(),
            platforms.len() == all_platforms.len(),
        ) {
            (true, true) => String::new(),
            (false, true) => format!("R {}", join_labels(&rvers)),
            (true, false) => join_labels(&platforms),
            (false, false) => format!("R {} / {}", join_labels(&rvers), join_labels(&platforms)),
        };
    }

    let one_rver = all_rvers.len() == 1;
    let labels: Vec<String> = subset
        .iter()
        .map(|&i| {
            if one_rver {
                targets[i].platform.clone()
            } else {
                format!("R {} / {}", targets[i].r_version, targets[i].platform)
            }
        })
        .collect();
    join_labels(&labels.iter().map(|l| l.as_str()).collect::<Vec<_>>())
}

/// Print [`proj_lock`]'s summary of everything it solved, as one table.
///
/// The targets nearly always resolve to the same packages at the same
/// versions, differing only in whether a package is available as a binary, so
/// this is one row per package, and a further row only for a package that some
/// targets solved differently -- those rows leave the package column empty and
/// name the targets they hold for in the platform column. With a single target
/// nothing differs and the table is simply that target's packages.
fn print_solution_table(targets: &[TargetSolution], header: Option<&str>) {
    if let Some(header) = header {
        println!("{}", header);
    }
    println!("{}", solution_table(targets));
}

/// The table [`print_solution_table`] prints, see there.
///
/// Built twice: the rule under the header is as wide as the table, and how
/// wide that is only shows once the rows are laid out.
fn solution_table(targets: &[TargetSolution]) -> Table {
    let rows = solution_table_rows(targets);
    let measured = table_of(&rows, 0);
    let width = measured
        .to_string()
        .lines()
        .map(|l| l.trim_end().chars().count())
        .max()
        .unwrap_or(0);
    table_of(&rows, width)
}

/// One `(package, version, type, platform)` row of [`solution_table`].
type SolutionTableRow = (String, String, &'static str, String);

/// [`solution_table`]'s rows, under a header and a `rule` characters wide rule.
fn table_of(rows: &[SolutionTableRow], rule: usize) -> Table {
    let mut tab: Table = Table::new("{:<}   {:<}   {:<}   {:<}");
    tab.add_row(row!["package", "version", "type", "platform"]);
    tab.add_heading("-".repeat(rule));
    for (pkg, version, kind, platform) in rows {
        tab.add_row(row!(pkg, version, kind, platform));
    }
    tab
}

/// The rows of [`solution_table`], see there for what they say.
fn solution_table_rows(targets: &[TargetSolution]) -> Vec<SolutionTableRow> {
    let mut rows: Vec<SolutionTableRow> = vec![];

    let sorted: BTreeSet<&str> = targets
        .iter()
        .flat_map(|t| t.rows.keys().map(|k| k.as_str()))
        .collect();
    // "R" first, then the packages by name, as before.
    let mut packages: Vec<&str> = sorted.iter().copied().filter(|p| *p != "R").collect();
    if sorted.contains("R") {
        packages.insert(0, "R");
    }

    for pkg in packages {
        // Targets that have the package at all, in target order.
        let have: Vec<(usize, &SolvedRow)> = targets
            .iter()
            .enumerate()
            .filter_map(|(i, t)| t.rows.get(pkg).map(|r| (i, r)))
            .collect();
        // A source-only target always solves to source packages, so saying so
        // adds nothing, unless it picked a version no other target did.
        let is_source = |i: usize| targets[i].platform == "source";
        let have: Vec<(usize, &SolvedRow)> = have
            .iter()
            .filter(|(i, r)| {
                !(is_source(*i)
                    && r.kind == "source"
                    && have
                        .iter()
                        .any(|(j, o)| !is_source(*j) && o.version == r.version))
            })
            .copied()
            .collect();

        // The targets a package is missing from are said on its first row.
        let missing: Vec<usize> = targets
            .iter()
            .enumerate()
            .filter(|(_, t)| !t.rows.contains_key(pkg))
            .map(|(i, _)| i)
            .collect();
        let missing = if missing.is_empty() {
            None
        } else {
            Some(format!("not on {}", describe_targets(&missing, targets)))
        };

        // R and the base packages are versioned with R itself, so with more
        // than one R version locked they differ on every target by
        // definition. One row per R version would say the least and take the
        // most room, so they get a placeholder version instead.
        if have.iter().all(|(_, r)| r.kind.is_empty()) {
            let version = majority(have.iter().map(|(_, r)| &r.version));
            let differs = have.iter().any(|(_, r)| &r.version != version);
            let version = if differs { "*" } else { version.as_str() };
            rows.push((
                pkg.to_string(),
                version.to_string(),
                "",
                missing.unwrap_or_default(),
            ));
            continue;
        }

        // Group the targets by everything the row says. Each group is a row of
        // its own -- a package solved to two versions, or to a binary on some
        // targets and a source build on others, is easier to read as two rows
        // than as one row with the differences squeezed into a note.
        let mut groups: Vec<(&SolvedRow, Vec<usize>)> = vec![];
        for (i, row) in &have {
            match groups.iter_mut().find(|(r, _)| *r == *row) {
                Some((_, idx)) => idx.push(*i),
                None => groups.push((row, vec![*i])),
            }
        }
        // Most targets first, so that the package's name is on the row that
        // holds for most of them, and the exceptions read as exceptions. A
        // held-back version loses a tie: it is the exception by nature.
        groups.sort_by_key(|(r, idx)| (std::cmp::Reverse(idx.len()), r.held_back_from.is_some()));
        let versions: HashSet<&str> = groups.iter().map(|(r, _)| r.version.as_str()).collect();

        for (n, (row, idx)) in groups.iter().enumerate() {
            let mut what: Vec<String> = vec![];
            // The first row is the one that holds for most targets, so it is
            // the default and the rows below it are the exceptions to it.
            // Naming its targets would be the longest and least useful cell in
            // the table -- every target the exceptions do not claim.
            if n > 0 {
                what.push(describe_targets(idx, targets));
            }
            if let Some(latest) = &row.held_back_from {
                // The version it was held back from is already in the table
                // when some other target solved to it.
                if versions.contains(latest.as_str()) {
                    what.push("held back for a binary package".to_string());
                } else {
                    what.push(format!(
                        "held back for a binary package, latest is {}",
                        latest
                    ));
                }
            }
            if n == 0 {
                if let Some(missing) = &missing {
                    what.push(missing.clone());
                }
            }
            // Only the first row names the package, the rest belong to it.
            let name = if n == 0 { pkg } else { "" };
            rows.push((
                name.to_string(),
                row.version.clone(),
                row.kind,
                what.join(", "),
            ));
        }
    }

    rows
}

/// Which dependency group(s) (see [`Rproj::dependency_group_roots`]) need
/// each of `packages`, by walking each group's direct dependencies out
/// through the lockfile's own dependency graph. In a workspace, `group_roots`
/// is every member's roots already merged by group name (see
/// `proj_read_solve_roots`), so a walk from one group's roots covers every
/// member's subtree for that group, not just the first member reached.
fn compute_package_groups(
    group_roots: &HashMap<String, Vec<String>>,
    packages: &[RprojLockPackage],
) -> HashMap<String, Vec<String>> {
    let by_name: HashMap<&str, &RprojLockPackage> =
        packages.iter().map(|p| (p.package.as_str(), p)).collect();

    let mut package_groups: HashMap<String, Vec<String>> = HashMap::new();
    for (group_name, roots) in group_roots {
        let mut seen: HashSet<String> = HashSet::new();
        let mut todo: Vec<String> = roots.clone();
        while let Some(name) = todo.pop() {
            if !seen.insert(name.clone()) {
                continue;
            }
            // R and the base packages are dependencies in the manifest, but
            // never lockfile entries, so they simply do not match anything
            // here.
            if let Some(pkg) = by_name.get(name.as_str()) {
                package_groups
                    .entry(pkg.package.clone())
                    .or_default()
                    .push(group_name.clone());
                todo.extend(pkg.dependencies.iter().cloned());
            }
        }
    }
    for names in package_groups.values_mut() {
        names.sort();
        names.dedup();
    }
    package_groups
}

/// The R installation an environment for `r_version` on `arch` uses: its
/// name, as `rig list` shows it, and the absolute path of its R binary.
///
/// The lock file records the R version and the platform its solve is valid
/// for, so neither is a preference, they are what the environment *is*. When
/// that R is missing and `install` is set, install it first -- the thing renv
/// cannot do.
fn rvenv_r_installation(
    r_version: &str,
    arch: &str,
    install: bool,
    dry_run: bool,
) -> Result<(String, PathBuf), Box<dyn Error>> {
    if let Some(name) = find_r_installation(r_version, arch)? {
        let binary = get_r_binary(&name)?;
        return Ok((name, binary));
    }

    let add_args = r_add_args(r_version, arch);
    if dry_run {
        let msg = format!(
            "R {} ({}) is not installed, `rig proj sync` would install it with \
             `rig {}`",
            r_version,
            arch,
            add_args[1..].join(" ")
        );
        bail!("{}", msg);
    }
    if !install {
        let msg = format!(
            "R {} ({}) is not installed, install it with `rig {}` \
             (or drop --no-install-r)",
            r_version,
            arch,
            add_args[1..].join(" ")
        );
        bail!("{}", msg);
    }

    install_r_with_rig_add(r_version, arch)?;

    match find_r_installation(r_version, arch)? {
        Some(name) => {
            let binary = get_r_binary(&name)?;
            Ok((name, binary))
        }
        None => {
            let msg = format!(
                "Installed R {} ({}), but cannot find it now",
                r_version, arch
            );
            bail!("{}", msg)
        }
    }
}

/// Whether `arch` (as rig names it, see [`native_arch_name`]) is not this
/// machine's own architecture.
pub(crate) fn is_foreign_arch(arch: &str) -> bool {
    native_arch_name(arch) != native_arch_name(std::env::consts::ARCH)
}

/// The platform string of OS `os` (`std::env::consts::OS`) on `arch`, in the
/// form `proj_lock` takes, or `None` for an OS where rig has no R builds for
/// other architectures.
fn host_platform_for_arch(os: &str, arch: &str) -> Option<String> {
    let arch = if arch == "arm64" { "aarch64" } else { arch };
    match os {
        "macos" => Some(format!("{}-apple-darwin", arch)),
        "windows" => Some(format!("{}-w64-mingw32", arch)),
        _ => None,
    }
}

/// Install `r_version` for `arch` with `rig add`.
fn install_r_with_rig_add(r_version: &str, arch: &str) -> Result<(), Box<dyn Error>> {
    OUTPUT.status(&format!(
        "R {} ({}) is not installed, installing it now",
        r_version, arch
    ));
    // In admin mode `rig add` escalates by re-running the whole current
    // command line with sudo (gsudo on Windows), so everything after the R
    // installation would run as root too, e.g. installing the packages into
    // the project library (#503). So run `rig add` in a child process then,
    // and only the child escalates.
    if rig_add_in_child(get_mode()?, is_elevated_now()) {
        return install_r_with_rig_add_process(r_version, arch);
    }
    // `rig add` is a subcommand, not a function that takes a version, so go
    // through clap.
    let matches = rig_app().try_get_matches_from(r_add_args(r_version, arch))?;
    let (_name, addargs) = match matches.subcommand() {
        Some(x) => x,
        None => bail!("Internal error: `rig add` did not parse"),
    };
    sc_add(addargs)?;
    Ok(())
}

/// Whether to run `rig add` in a child process, see
/// [`install_r_with_rig_add`]: in admin mode, unless rig is already running
/// as root (administrator on Windows), so `rig add` would escalate.
fn rig_add_in_child(mode: Mode, elevated: bool) -> bool {
    mode == Mode::Admin && !elevated
}

/// The `rig add` command that installs `r_version` for `arch` in a child
/// process, in admin mode.
fn rig_add_command(
    exe: &Path,
    r_version: &str,
    arch: &str,
    no_cache: bool,
    cache_dir: Option<&str>,
) -> std::process::Command {
    let mut cmd = std::process::Command::new(exe);
    // The global flags are not inherited by the child, pass them on.
    // `escalate()` keeps these env vars for the escalated process.
    cmd.arg("--admin");
    if no_cache {
        cmd.env("RIG_NO_CACHE", "true");
    }
    if let Some(dir) = cache_dir {
        cmd.env("RIG_CACHE_DIR", dir);
    }
    cmd.args(&r_add_args(r_version, arch)[1..]);
    cmd
}

/// Install `r_version` for `arch` by running `rig add` in a child process,
/// which escalates on its own.
fn install_r_with_rig_add_process(r_version: &str, arch: &str) -> Result<(), Box<dyn Error>> {
    let exe = std::env::current_exe()?;
    let mut cmd = rig_add_command(
        &exe,
        r_version,
        arch,
        crate::cache::no_cache(),
        crate::cache::cache_dir_flag(),
    );
    debug!("Running {:?}", cmd);
    let status = cmd.status()?;
    if !status.success() {
        let msg = format!("Failed to install R {} ({})", r_version, arch);
        bail!("{}", msg);
    }
    Ok(())
}

/// The installed R that `r_version` (an `--r-version` argument) selects: an
/// installation of that name or alias (`4.6.1`, `release`), else the newest
/// installation of that version on this machine's architecture (`4.5` for
/// `4.5.3`). Installs it with `rig add` if there is none, or, with `dry_run`,
/// only says so and returns `None`.
///
/// Returns the installation's R version and architecture, e.g. `("4.6.1",
/// "arm64")`. These identify the R build the way an alias or a short version
/// cannot: `release` and `4.6` mean different builds over time.
pub(crate) fn requested_r_installation(
    r_version: &str,
    dry_run: bool,
) -> Result<Option<(String, String)>, Box<dyn Error>> {
    let arch = native_arch_name(std::env::consts::ARCH);
    let find = || -> Result<Option<String>, Box<dyn Error>> {
        if let Some(name) = find_installed(r_version)? {
            return Ok(Some(name));
        }
        find_r_installation(r_version, &arch)
    };

    let name = match find()? {
        Some(name) => name,
        None if dry_run => {
            let msg = format!(
                "R {} is not installed, would install it with `rig {}`",
                r_version,
                r_add_args(r_version, &arch)[1..].join(" ")
            );
            OUTPUT.info(&msg);
            return Ok(None);
        }
        None => {
            install_r_with_rig_add(r_version, &arch)?;
            match find()? {
                Some(name) => name,
                None => bail!("Installed R {}, but cannot find it now", r_version),
            }
        }
    };

    Ok(Some((
        get_r_version_data_version(&name)?,
        rvenv_r_arch(&name),
    )))
}

/// The `rig add` command line that installs `r_version` for `arch`. Only
/// macOS has R builds for more than one architecture, and only there does
/// `rig add` take `--arch`.
fn r_add_args(r_version: &str, arch: &str) -> Vec<String> {
    let mut args = vec!["rig".to_string(), "add".to_string()];
    if cfg!(target_os = "macos") {
        args.push("--arch".to_string());
        args.push(arch.to_string());
    }
    args.push(r_version.to_string());
    args
}

/// The installed R that matches `r_version` on `arch`: the installation of
/// that name, or, failing that, one with the very same version -- the lock
/// file records a version like `4.6.1`, while an installation of it can be
/// called `4.6.1` or `4.6.1-arm64`.
///
/// The architecture has to match too: an R of another architecture cannot use
/// the packages the lock file resolved, whatever its version.
pub(crate) fn find_r_installation(
    r_version: &str,
    arch: &str,
) -> Result<Option<String>, Box<dyn Error>> {
    let installed = sc_get_list_details()?;
    if let Some(exact) = installed
        .iter()
        .find(|candidate| rvenv_r_arch(&candidate.name) == arch && candidate.name == r_version)
    {
        return Ok(Some(exact.name.clone()));
    }
    // Several installs can match a minor version like `4.6` (`4.6.1`,
    // `4.6.2`, ...); the newest one wins, same as `select_sync_target` and
    // `proj_lock_r_version` pick the newest among several candidates.
    let mut matching: Vec<_> = installed
        .iter()
        .filter(|candidate| {
            if rvenv_r_arch(&candidate.name) != arch {
                return false;
            }
            // An installation with no version, or a version that is not a
            // number (`devel`, `next`), is never a match for a lock file's R
            // version.
            match &candidate.version {
                Some(version) => r_version_matches(r_version, version),
                None => false,
            }
        })
        .collect();
    // For the same version, prefer an installation named after its version
    // (`4.6.1-x86_64`) over a symbolic one (`next-x86_64`), which can point
    // at another version later.
    matching.sort_by_key(|c| {
        (
            c.version
                .as_deref()
                .and_then(r_components)
                .unwrap_or_default(),
            c.name.starts_with(|ch: char| ch.is_ascii_digit()),
        )
    });
    Ok(matching.pop().map(|v| v.name.clone()))
}

/// The CPU arch a lock target's platform string names, `aarch64` or
/// `x86_64`, or `None` for `source`, or anything else that is not a platform
/// string, see [`parse_platform_string`].
fn platform_arch(platform: &str) -> Option<&'static str> {
    if platform == "source" {
        return None;
    }
    let parsed = parse_platform_string(platform).ok()?;
    normalize_arch(&parsed.arch)
}

/// The architecture the lock file's target platform needs, in the form
/// [`rvenv_r_arch`] reports it, or the machine's own if the platform does not
/// name one.
fn target_r_arch(platform: &str) -> String {
    match platform_arch(platform) {
        Some(arch) => native_arch_name(arch),
        None => native_arch_name(std::env::consts::ARCH),
    }
}

/// The OS family a lock target's platform string implies, or `None` if it
/// names none: `source` (see `RprojLockTarget::from_solution`) matches any
/// machine.
fn target_os_family(platform: &str) -> Option<&'static str> {
    if platform == "source" {
        return None;
    }
    let parsed = parse_platform_string(platform).ok()?;
    if parsed.os.starts_with("darwin") {
        Some("macos")
    } else if parsed.os.ends_with("mingw32") {
        Some("windows")
    } else if parsed.os.starts_with("linux") {
        Some("linux")
    } else {
        None
    }
}

/// This machine's OS family, in [`target_os_family`]'s terms.
fn this_os_family() -> &'static str {
    match std::env::consts::OS {
        "macos" => "macos",
        "windows" => "windows",
        _ => "linux",
    }
}

/// The Linux system a lock file target has to be for, see [`SyncHost`].
#[derive(Debug, Clone, PartialEq, Eq)]
struct LinuxHost {
    /// musl (Alpine) instead of glibc.
    musl: bool,
    /// The distro and release, spelled the way `rig proj lock` writes them
    /// in a platform, e.g. `("ubuntu", "22.04")` or `("rhel", "9")`, if
    /// P3M builds binaries for this distro specifically. `None` if it does
    /// not, so only the generic glibc target fits.
    distro: Option<(String, String)>,
}

impl LinuxHost {
    /// This machine's Linux system. P3M's status document translates the
    /// distro into the spelling of the lock file, e.g. Rocky Linux 9.4 into
    /// `rhel-9`. Without it, the distro is used as `/etc/os-release` names
    /// it, which is the same for Debian and Ubuntu.
    fn detect() -> LinuxHost {
        let host = match detect_platform() {
            Ok(host) => host,
            Err(_) => {
                return LinuxHost {
                    musl: false,
                    distro: None,
                }
            }
        };
        let musl = linux_is_musl(&host);
        let distro = match PpmStatus::load(None) {
            Ok(status) => status
                .ppm_target(&host)
                .and_then(|t| parse_platform_string(&t.triple).ok())
                .and_then(|p| p.distro.zip(p.version)),
            Err(_) => host.distro.clone().zip(host.version.clone()),
        };
        LinuxHost { musl, distro }
    }

    /// Whether a Linux target's platform fits this system, and if so, how
    /// well: 2 for a target for this distro and release, 1 for the generic
    /// glibc one.
    fn fit(&self, platform: &OsVersion) -> Option<u8> {
        if linux_is_musl(platform) != self.musl {
            return None;
        }
        match (&platform.distro, &platform.version) {
            (None, _) => Some(1),
            (Some(distro), Some(version)) => self
                .distro
                .as_ref()
                .is_some_and(|(d, v)| d == distro && v == version)
                .then_some(2),
            // A P3M target name, which lock files do not have.
            (Some(_), None) => None,
        }
    }
}

/// Whether a Linux platform is musl based, the same way
/// [`platform_string`] decides it.
fn linux_is_musl(platform: &OsVersion) -> bool {
    platform.os == "linux-musl" || platform.distro.as_deref() == Some("alpine")
}

/// The machine `rig proj sync` picks a lock file target for: its OS family,
/// in [`target_os_family`]'s terms, the R arch, in [`native_arch_name`]'s,
/// and on Linux, the distro.
#[derive(Debug, Clone)]
struct SyncHost {
    os: &'static str,
    arch: String,
    linux: Option<LinuxHost>,
}

impl SyncHost {
    /// This machine, for an R of architecture `arch` instead of the
    /// machine's own, if `arch` is given, see [`ProjSyncOptions::arch`].
    fn detect(arch: Option<&str>) -> SyncHost {
        let os = this_os_family();
        SyncHost {
            os,
            arch: native_arch_name(arch.unwrap_or(std::env::consts::ARCH)),
            linux: (os == "linux").then(LinuxHost::detect),
        }
    }

    /// How well a lock file target's platform fits this machine, or `None`
    /// if it does not fit at all: 0 for a source-only target, which fits
    /// every machine, 2 for a target for this Linux distro and release, and
    /// 1 for the rest, a target for this OS that names no distro.
    fn fit(&self, platform: &str) -> Option<u8> {
        if let Some(os) = target_os_family(platform) {
            if os != self.os {
                return None;
            }
        }
        if let Some(arch) = platform_arch(platform) {
            if native_arch_name(arch) != self.arch {
                return None;
            }
        }
        match (target_os_family(platform), &self.linux) {
            (None, _) => Some(0),
            (Some("linux"), Some(linux)) => linux.fit(&parse_platform_string(platform).ok()?),
            _ => Some(1),
        }
    }

    /// This machine, for messages, e.g. `linux, ubuntu-22.04`.
    fn describe(&self) -> String {
        match self.linux.as_ref() {
            Some(LinuxHost {
                distro: Some((d, v)),
                ..
            }) => format!("{}, {}-{}", self.os, d, v),
            _ => self.os.to_string(),
        }
    }
}

/// The lock file target `rig proj sync` installs: the one whose platform
/// fits this machine, see [`SyncHost::fit`], further narrowed by
/// `--r-version`/`--platform` if the caller gave them. A target for one
/// Linux distro does not fit another one. Several matches are not an error --
/// the highest R version among them wins, so locking for several R versions
/// just works without extra flags; only zero matches is a hard error. For the
/// same R version a target for this distro wins over the generic Linux one,
/// and a target for this OS wins over a source-only one, which matches every
/// machine.
fn select_sync_target<'a>(
    targets: &'a [RprojLockTarget],
    r_version: Option<&str>,
    platform: Option<&str>,
    host: &SyncHost,
) -> Result<&'a RprojLockTarget, Box<dyn Error>> {
    let mut candidates: Vec<(&RprojLockTarget, u8)> = targets
        .iter()
        .filter(|t| platform.is_none_or(|p| t.platform == p))
        .filter(|t| r_version.is_none_or(|rv| r_version_matches(rv, &t.r_version)))
        .filter_map(|t| host.fit(&t.platform).map(|fit| (t, fit)))
        .collect();

    if candidates.is_empty() {
        let available: Vec<String> = targets
            .iter()
            .map(|t| format!("R {} / {}", t.r_version, t.platform))
            .collect();
        let msg = format!(
            "No target in rproj.lock matches this machine ({}{}{}). Available: {}. \
             Run `rig proj lock` for this machine, or check --r-version/--platform.",
            host.describe(),
            r_version.map(|v| format!(", R {}", v)).unwrap_or_default(),
            platform
                .map(|p| format!(", platform {}", p))
                .unwrap_or_default(),
            if available.is_empty() {
                "none".to_string()
            } else {
                available.join(", ")
            }
        );
        bail!("{}", msg);
    }

    candidates.sort_by_key(|(t, fit)| (r_components(&t.r_version).unwrap_or_default(), *fit));
    Ok(candidates.pop().unwrap().0)
}

/// Whether an installed R version is the one the lock file asks for: the same
/// version, or, if the lock file names a minor version only (`4.6`), any patch
/// release of it (`4.6.1`).
///
/// Another patch release of the same minor version is not a match. R packages
/// are compatible across patch releases, so using one would work, but the lock
/// file says which R the project is for, and `rig proj sync` installs that one
/// instead of silently building the environment for a different R.
fn r_version_matches(want: &str, have: &str) -> bool {
    if want == have {
        return true;
    }
    let (want, have) = match (r_components(want), r_components(have)) {
        (Some(w), Some(h)) => (w, h),
        _ => return false,
    };
    !want.is_empty() && want.len() < 3 && have.len() >= want.len() && have[..want.len()] == want[..]
}

/// The numeric components of an R version, or `None` if it is not a version
/// number at all (`devel`, `next`). Quiet, unlike `minor_r_version`, because
/// this runs over every installed R version, most of which do not match anyway.
fn r_components(version: &str) -> Option<Vec<u32>> {
    RPackageVersion::from_str(version)
        .ok()
        .map(|v| v.components)
}

/// The architecture of an R installation, from its name (`4.6-arm64`), or the
/// machine's own if the name does not say.
pub(crate) fn rvenv_r_arch(name: &str) -> String {
    match name.rsplit_once('-') {
        Some((_, arch)) if arch == "arm64" || arch == "x86_64" => arch.to_string(),
        _ => native_arch_name(std::env::consts::ARCH),
    }
}

/// An architecture the way rig names it: `arm64` on macOS and `aarch64`
/// everywhere else.
fn native_arch_name(arch: &str) -> String {
    match arch {
        "aarch64" | "arm64" if cfg!(target_os = "macos") => "arm64".to_string(),
        "arm64" => "aarch64".to_string(),
        other => other.to_string(),
    }
}

/// What [`proj_sync`] does beyond the defaults, i.e. the options of
/// `rig proj sync`. `rig run` syncs with the defaults.
pub(crate) struct ProjSyncOptions {
    /// Install the `dev` dependency group, in addition to `main` (default:
    /// on). `--no-dev` turns it off; an explicit `--group dev` or
    /// `--all-groups` installs it regardless, since explicit selection wins
    /// over the default-suppressing flag.
    pub dev: bool,
    /// `--group`, repeatable/comma-separated: install these dependency
    /// groups, in addition to the default set (`main`, plus `dev` unless
    /// `--no-dev`).
    pub groups: Vec<String>,
    /// `--all-groups`: install every dependency group the manifest
    /// declares, regardless of `dev`/`groups`.
    pub all_groups: bool,
    /// `--extra`, repeatable/comma-separated: install these
    /// optional-dependency extras. None are installed by default.
    pub extras: Vec<String>,
    /// `--all-extras`: install every optional-dependency extra.
    pub all_extras: bool,
    /// Install the R version the lock file names, if it is missing
    /// (`--no-install-r` turns this off).
    pub install_r: bool,
    /// Install the project's own package (`type = "package"` in
    /// `rproj.toml`), i.e. the `rproj.lock` entry with
    /// [`RprojLockPackage::is_project`] set (`--no-install-project` turns
    /// this off). Even then, the entry stays in the wanted set -- and so
    /// still gets installed -- if some other wanted package actually depends
    /// on it by name; see [`sync_wanted_packages`].
    pub install_project: bool,
    /// How many packages to install at the same time (`--max-concurrent`).
    /// `None` means fall back to `get_concurrent_installs()` (the
    /// `concurrent-installs` config entry / `RIG_CONCURRENT_INSTALLS`, or the
    /// number of CPU cores).
    pub max_concurrent: Option<usize>,
    /// Which target to sync when more than one matches this machine
    /// (`--r-version`). Selects among `rproj.lock`'s existing targets, does
    /// not trigger a new solve.
    pub r_version: Option<String>,
    /// Which target to sync when more than one matches this machine
    /// (`--platform`). Selects among `rproj.lock`'s existing targets, does
    /// not trigger a new solve.
    pub platform: Option<String>,
    /// Leave packages that are installed but not in `rproj.lock` alone,
    /// instead of removing them (`--inexact`).
    pub inexact: bool,
    /// Install only from `rproj.lock`, failing instead of running
    /// `rig proj lock` when it is missing (`--frozen`). Also skips the
    /// repositories file when there is no `rproj.toml` to build it from.
    pub frozen: bool,
    /// Fail if `rproj.lock` is missing or does not fit `rproj.toml` any
    /// more, instead of installing from it (`--locked`).
    pub locked: bool,
    /// Report what sync would install, remove or write, without actually
    /// doing any of it (`--dry-run`).
    pub dry_run: bool,
    /// Like `dry_run`, but fail if sync would change anything (`--check`).
    /// Implies `dry_run`.
    pub check: bool,
    /// `--exclude-newer`: (re)lock with this cutoff before syncing, see
    /// `ProjLockOptions::exclude_newer`.
    pub exclude_newer: Option<ExcludeNewerSpec>,
    /// Sync for an R of this architecture (`arm64`, `x86_64`), instead of the
    /// machine's own: pick a lock target for it, and run an R build for it.
    /// Not a `rig proj sync` option, the environments of scripts with inline
    /// metadata use it, for an `--r-version` like `4.6.1-x86_64` on an arm64
    /// Mac.
    pub arch: Option<String>,
    /// `--sysreqs` / `--no-sysreqs`: whether to install the system packages
    /// the R packages need, overriding the `sysreqs` setting. `None` goes by
    /// the setting.
    pub sysreqs: Option<bool>,
    /// `--with-repos` and `--without-repos`: lock again, with the project's
    /// repositories changed, see [`ProjRepos::apply_args`].
    pub repos: Option<PkgReposArgs>,
    /// `rig pkg sync`: install from this lock file into this library,
    /// instead of the project's `rproj.lock` and project library, and leave
    /// the project environment alone.
    pub pkg_sync: Option<PkgSyncTarget>,
}

/// The lock file and library of `rig pkg sync`, see
/// [`ProjSyncOptions::pkg_sync`].
pub(crate) struct PkgSyncTarget {
    /// The lock file, an absolute path. Its directory stands in for the
    /// project root.
    pub lock_path: PathBuf,
    /// `--library`, as given: a library name or path. `None` is the default
    /// library of the R version the lock file names.
    pub library: Option<String>,
    /// The installed R version to sync for: the one `--r-version` names, or
    /// else the default R version. If the lock file has a target for it,
    /// that target is synced with this R, instead of the highest R version.
    pub r_install: Option<PkgSyncR>,
}

/// An installed R version for [`PkgSyncTarget::r_install`].
pub(crate) struct PkgSyncR {
    /// The name of the installation, e.g. `4.6-arm64`.
    pub name: String,
    /// Its R version, e.g. `4.6.1`.
    pub version: String,
    /// Whether `--r-version` named it. Then it is an error if the lock file
    /// has no target for it, for the default R version it is not.
    pub explicit: bool,
}

impl PkgSyncR {
    /// The name of the installation, and its version if that is different,
    /// e.g. `4.6.1` or `release-x86_64 (4.6.1)`.
    fn describe(&self) -> String {
        if self.name == self.version {
            self.name.clone()
        } else {
            format!("{} ({})", self.name, self.version)
        }
    }
}

impl Default for ProjSyncOptions {
    fn default() -> Self {
        ProjSyncOptions {
            dev: true,
            groups: vec![],
            all_groups: false,
            extras: vec![],
            all_extras: false,
            install_r: true,
            install_project: true,
            max_concurrent: None,
            r_version: None,
            platform: None,
            inexact: false,
            frozen: false,
            locked: false,
            dry_run: false,
            check: false,
            exclude_newer: None,
            arch: None,
            sysreqs: None,
            repos: None,
            pkg_sync: None,
        }
    }
}

fn sc_proj_sync(
    args: &ArgMatches,
    _libargs: &ArgMatches,
    _mainargs: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    let result = proj_sync_cmd(args);
    if args.get_flag("check") {
        check_exit_status(result)
    } else {
        result
    }
}

fn proj_sync_cmd(args: &ArgMatches) -> Result<(), Box<dyn Error>> {
    // The project is the nearest one at or above the current directory, so
    // that `rig proj sync` works from a subdirectory, like `git` does. In a
    // workspace it is the workspace root, which owns the one library every
    // member shares.
    let root = proj_lock_root()?;

    let opts = ProjSyncOptions {
        dev: !args.get_flag("no-dev"),
        groups: args
            .get_many::<String>("group")
            .map(|vs| vs.cloned().collect())
            .unwrap_or_default(),
        all_groups: args.get_flag("all-groups"),
        extras: args
            .get_many::<String>("extra")
            .map(|vs| vs.cloned().collect())
            .unwrap_or_default(),
        all_extras: args.get_flag("all-extras"),
        install_r: !args.get_flag("no-install-r"),
        install_project: !args.get_flag("no-install-project"),
        max_concurrent: args.get_one::<usize>("max-concurrent").copied(),
        r_version: args.get_one::<String>("r-version").cloned(),
        platform: args.get_one::<String>("platform").cloned(),
        inexact: args.get_flag("inexact"),
        frozen: args.get_flag("frozen"),
        locked: args.get_flag("locked"),
        dry_run: args.get_flag("dry-run") || args.get_flag("check"),
        check: args.get_flag("check"),
        exclude_newer: exclude_newer_arg(args)?,
        arch: None,
        sysreqs: crate::sysreqs::cli_flag(args),
        repos: interpret_pkg_repos_args(args)?,
        pkg_sync: None,
    };

    proj_sync(&root, &opts, args)
}

/// Which of a lock target's packages `rig proj sync` should install: `main`
/// always, plus `dev` unless `opts.dev` is off, plus whatever `opts.groups`
/// names, plus every group if `opts.all_groups`; extras work the same way
/// through `opts.extras`/`opts.all_extras`, but none are installed unless
/// asked for. Explicit selection (`--group dev`, `--all-groups`) wins over
/// `--no-dev`, since that flag only skips the automatic `dev` insert below,
/// it never removes a name that got in some other way.
fn sync_wanted_packages(
    packages: &[RprojLockPackage],
    opts: &ProjSyncOptions,
) -> Vec<RprojLockPackage> {
    let mut wanted_groups: HashSet<String> = HashSet::from(["main".to_string()]);
    if opts.all_groups {
        wanted_groups.extend(packages.iter().flat_map(|p| p.groups.iter().cloned()));
    } else {
        if opts.dev {
            wanted_groups.insert("dev".to_string());
        }
        wanted_groups.extend(opts.groups.iter().cloned());
    }
    let wanted_extras: HashSet<String> = if opts.all_extras {
        packages
            .iter()
            .flat_map(|p| p.extra_groups.iter().cloned())
            .collect()
    } else {
        opts.extras.iter().cloned().collect()
    };
    let wanted: Vec<RprojLockPackage> = packages
        .iter()
        .filter(|p| {
            p.groups.iter().any(|g| wanted_groups.contains(g))
                || p.extra_groups.iter().any(|g| wanted_extras.contains(g))
        })
        .cloned()
        .collect();

    // `--no-install-project` (`opts.install_project == false`) drops the
    // project's own package from the wanted set -- but only if nothing else
    // still wanted actually needs it. `self_alias` exists precisely so
    // another package (or the project's own optional dependency graph) can
    // depend on the project by name, and installing it *as a dependency* is
    // not the same thing the flag opts out of.
    if opts.install_project {
        return wanted;
    }
    let still_needed: HashSet<String> = wanted
        .iter()
        .filter(|p| !p.is_project)
        .flat_map(|p| p.dependencies.iter().cloned())
        .collect();
    wanted
        .into_iter()
        .filter(|p| !p.is_project || still_needed.contains(&p.package))
        .collect()
}

/// What [`sync_os_compatible`] leaves out of a sync.
#[derive(Debug, Default)]
struct SyncOsSkipped {
    /// The packages that do not work on the OS, by their `OS_type`.
    incompatible: Vec<String>,
    /// The packages that only those packages need.
    unneeded: Vec<String>,
}

/// The packages of `packages` to install on `os`: without the ones whose
/// `OS_type` does not work on it, and without the ones that only those need.
/// Only a source-only lock target has packages for the other OS, a
/// platform's target was solved without them.
///
/// `roots` are the project's direct dependencies. A package is needed if
/// a root, the project's own package, or a package that no other package
/// depends on (a root of a lock that does not list its roots) needs it,
/// without going through a package that does not work on `os`.
fn sync_os_compatible(
    packages: Vec<RprojLockPackage>,
    roots: &HashSet<&str>,
    os: OsType,
) -> (Vec<RprojLockPackage>, SyncOsSkipped) {
    let (compatible, incompatible): (Vec<_>, Vec<_>) = packages
        .into_iter()
        .partition(|p| os.allows(p.os_type.as_deref()));
    if incompatible.is_empty() {
        return (compatible, SyncOsSkipped::default());
    }

    let dependents: HashSet<&str> = compatible
        .iter()
        .chain(incompatible.iter())
        .flat_map(|p| p.dependencies.iter().map(|d| d.as_str()))
        .collect();
    let by_name: HashMap<&str, &RprojLockPackage> =
        compatible.iter().map(|p| (p.package.as_str(), p)).collect();
    let mut todo: Vec<&str> = compatible
        .iter()
        .filter(|p| {
            roots.contains(p.package.as_str())
                || p.is_project
                || !dependents.contains(p.package.as_str())
        })
        .map(|p| p.package.as_str())
        .collect();
    let mut needed: HashSet<String> = HashSet::new();
    while let Some(name) = todo.pop() {
        // A package that is not here is R, a base package, or one that does
        // not work on `os`.
        let Some(pkg) = by_name.get(name) else {
            continue;
        };
        if needed.insert(name.to_string()) {
            todo.extend(pkg.dependencies.iter().map(|d| d.as_str()));
        }
    }

    let (keep, unneeded): (Vec<_>, Vec<_>) = compatible
        .into_iter()
        .partition(|p| needed.contains(&p.package));
    let sorted = |packages: Vec<RprojLockPackage>| {
        let mut names: Vec<String> = packages.into_iter().map(|p| p.package).collect();
        names.sort_by_key(|n| n.to_lowercase());
        names
    };
    let skipped = SyncOsSkipped {
        incompatible: sorted(incompatible),
        unneeded: sorted(unneeded),
    };
    (keep, skipped)
}

/// The end of a `rig proj sync --check`: fail if `stale` gives any reason why
/// the environment is out of date, with exit status 1, see
/// [`check_exit_status`]. Without `--check` it never fails.
fn sync_check_result(opts: &ProjSyncOptions, stale: &[String]) -> Result<(), Box<dyn Error>> {
    if !opts.check || stale.is_empty() {
        return Ok(());
    }
    let msg = format!(
        "The project environment is out of date: {}. Run `rig proj sync` to update it",
        stale.join("; ")
    );
    Err(check_failed(msg))
}

/// Install the project's locked dependencies into its environment, creating
/// the machine-specific part of `.rvenv` on the way: `rig proj sync`, and the
/// automatic sync of `rig run`.
///
/// `args` is only used for the platform and architecture of an R version that
/// has to be resolved from scratch, so any subcommand's matches will do.
pub(crate) fn proj_sync(
    root: &Path,
    opts: &ProjSyncOptions,
    args: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    // Read the lockfile to get package information, then pick the target
    // this machine's OS matches (see `select_sync_target`), the highest R
    // version among them if there is more than one.
    // No lockfile yet, so create one first, with the default options, instead
    // of erroring out. `rig proj lock` reads the project's `rproj.toml`, and
    // errors out itself if there is none.
    let lock_path = match &opts.pkg_sync {
        Some(pkg_sync) => pkg_sync.lock_path.clone(),
        None => root.join(RPROJ_LOCK_FILE),
    };
    let lock_opts = ProjLockOptions {
        exclude_newer: opts.exclude_newer.clone(),
        repos: opts.repos.clone(),
        ..Default::default()
    };
    // `rig pkg sync` installs the lock file as it is, it never locks.
    if opts.pkg_sync.is_some() && !lock_path.is_file() {
        let msg = format!("Lock file {} does not exist", lock_path.display());
        bail!("{}", msg);
    }
    if opts.locked {
        proj_lock_check(root, RPROJ_LOCK_FILE, "rig proj lock")?;
    }
    if !lock_path.exists() {
        if opts.frozen {
            let msg = format!(
                "No {} found, run `rig proj lock` first (without --frozen)",
                RPROJ_LOCK_FILE
            );
            bail!("{}", msg);
        }
        if opts.dry_run {
            // `rig proj lock` would fail without a manifest, so this is an
            // error, not an out of date environment.
            if !root.join(RPROJ_MANIFEST_FILE).exists() {
                let msg = format!(
                    "No {} or {} found in {}",
                    RPROJ_MANIFEST_FILE,
                    RPROJ_LOCK_FILE,
                    root.display()
                );
                bail!("{}", msg);
            }
            OUTPUT.info(&format!(
                "No {}, `rig proj sync` would run `rig proj lock` first",
                RPROJ_LOCK_FILE
            ));
            return sync_check_result(opts, &[format!("there is no {}", RPROJ_LOCK_FILE)]);
        }
        OUTPUT.info(&format!(
            "No {}, running `rig proj lock` first",
            RPROJ_LOCK_FILE
        ));
        proj_lock(root, &lock_opts, args)?;
    } else if !opts.frozen && (opts.exclude_newer.is_some() || opts.repos.is_some()) {
        // Re-lock with the new cutoff or repositories. `proj_lock` keeps the
        // lock as it is if it was already solved with the same ones.
        // (`--frozen` conflicts with `--exclude-newer`. With `--frozen` the
        // repository arguments only change where packages are downloaded
        // from, see below.)
        if opts.dry_run {
            OUTPUT.info("`rig proj sync` would run `rig proj lock` first");
        } else {
            proj_lock(root, &lock_opts, args)?;
        }
    }

    let lock_content = fs::read_to_string(&lock_path)?;
    let mut lock = RprojLock::parse(&lock_content)?;
    absolute_local_paths(&mut lock, root);
    // `--with-repos <name>=<URL>` of a frozen sync downloads the packages of
    // a repository of the lock file from another server. The lock file on
    // disk does not change.
    let unavailable = match (&opts.repos, opts.frozen) {
        (Some(over), true) => crate::lock_repos::override_lock_repositories(&mut lock, over)?,
        _ => vec![],
    };
    // The lock file has canonical platform strings, so `--platform macos`
    // has to be brought into that form to match.
    let platform = opts
        .platform
        .as_deref()
        .map(normalize_platform)
        .transpose()?;
    // `rig pkg sync` prefers the target of the installed R version it was
    // given, the default R version unless `--r-version` names another one.
    let r_install = opts.pkg_sync.as_ref().and_then(|p| p.r_install.as_ref());
    let preferred = match r_install {
        Some(inst) => {
            let arch = rvenv_r_arch(&inst.name);
            let host = SyncHost::detect(Some(&arch));
            let fitting: Vec<RprojLockTarget> = lock
                .targets
                .iter()
                .filter(|t| r_version_matches(&t.r_version, &inst.version))
                .filter(|t| platform.as_deref().is_none_or(|p| t.platform == p))
                .filter(|t| host.fit(&t.platform).is_some())
                .cloned()
                .collect();
            if fitting.is_empty() {
                let msg = format!(
                    "{} has no target for R {}",
                    lock_file_label(&lock_path),
                    inst.describe()
                );
                if inst.explicit {
                    bail!("{}", msg);
                }
                None
            } else {
                Some(select_sync_target(&fitting, None, platform.as_deref(), &host)?.clone())
            }
        }
        None => None,
    };
    let fallback;
    let target = match &preferred {
        Some(target) => target,
        None => {
            fallback = select_sync_target(
                &lock.targets,
                opts.r_version.as_deref(),
                platform.as_deref(),
                &SyncHost::detect(opts.arch.as_deref()),
            )?;
            if let Some(inst) = r_install {
                let msg = format!(
                    "The default R version {} has no target in {}, using R {}",
                    inst.describe(),
                    lock_file_label(&lock_path),
                    fallback.r_version
                );
                OUTPUT.info(&msg);
            }
            fallback
        }
    };

    let wanted: Vec<RprojLockPackage> = sync_wanted_packages(&target.packages, opts);
    let host_os = OsType::host();
    let roots: HashSet<&str> = target
        .direct_dependencies
        .iter()
        .map(|d| d.name.as_str())
        .collect();
    let (wanted, skipped) = sync_os_compatible(wanted, &roots, host_os);
    crate::lock_repos::Unavailable::check(&unavailable, target, &wanted)?;
    let os_name = if host_os == OsType::Windows {
        "Windows"
    } else {
        "Unix"
    };
    for name in &skipped.incompatible {
        let msg = format!("Skipping {}, it does not work on {}", name, os_name);
        OUTPUT.info(&msg);
    }
    if !skipped.unneeded.is_empty() {
        let msg = format!(
            "Skipping {} package{} only needed by {}: {}",
            skipped.unneeded.len(),
            if skipped.unneeded.len() == 1 { "" } else { "s" },
            if skipped.incompatible.len() == 1 {
                "it"
            } else {
                "them"
            },
            skipped.unneeded.join(", ")
        );
        OUTPUT.info(&msg);
    }
    let wanted: &[RprojLockPackage] = &wanted;

    // Why the environment is out of date, for `--check`, which fails if
    // there is anything here.
    let mut stale: Vec<String> = vec![];

    // The project's own package needs a real `DESCRIPTION` on disk: rig's
    // local-path installer always points `R CMD INSTALL` at a directory
    // containing one (see `src/pkgsource/local.rs`), but `rproj.toml` is
    // the only thing rig otherwise keeps in sync automatically. So, right
    // before installing it, (re)write `DESCRIPTION` from the current
    // manifest -- as if a plain `rig proj export` had just run -- so it never
    // drifts out of sync with `rproj.toml` between syncs. Not `--force`: a
    // `DESCRIPTION` that isn't rig's own (no `Config/rig/note`, see
    // `description_is_rig_generated`) is left alone, same as `rig proj
    // export` without `--force` would refuse to touch it.
    if wanted.iter().any(|p| p.is_project) {
        let description_path = root.join("DESCRIPTION");
        // A lock file only says which package to install, the project to
        // install it from has to be here, e.g. with `--frozen` and no
        // manifest.
        if !root.join(RPROJ_MANIFEST_FILE).exists() {
            let msg = format!(
                "{} installs the project's own package, which needs a {} in {}. \
                 Use --no-install-project to leave it out",
                lock_path.display(),
                RPROJ_MANIFEST_FILE,
                root.display()
            );
            bail!("{}", msg);
        }
        if opts.dry_run {
            OUTPUT.info(&format!("Would write {}", description_path.display()));
        } else if description_path.exists() && !description_is_rig_generated(&description_path) {
            OUTPUT.warn(&format!(
                "{} already exists and was not generated by rig, leaving it as is \
                 -- run `rig proj export --force` to replace it",
                description_path.display()
            ));
        } else {
            let manifest = proj_read_manifest(root)?;
            write_description_to(&description_path, &manifest)?;
        }
    }

    // The project library itself is created below, for a project `rig proj
    // init` has already set up (there is an `rproj.toml`) -- but nothing
    // else here reads `.Renviron`/`.rvenvlib`, they only matter for R
    // started directly, so fill them in if missing rather than failing.
    //
    // None of that is touched by `rig pkg sync`, which only installs.
    if opts.pkg_sync.is_none() {
        if opts.dry_run {
            if let Some(missing) = rvenv_files_missing(root) {
                OUTPUT.info(&format!("Would fill in missing {}", missing));
                stale.push(format!("{} is missing", missing));
            }
        } else {
            ensure_rvenv_files(root)?;
        }
    }

    // Everything below installs against the R version the lock file was
    // solved for, so resolve (and, unless --no-install-r or --dry-run,
    // install) it before touching the library: installed R packages are tied
    // to the R minor version, so the R on `PATH` is not good enough.
    // The architecture comes from the lock file's platform, not from the
    // machine: a lock file solved for macos-x86_64 needs an x86_64 R even on
    // an arm64 Mac.
    // A source-only target names no arch, then `opts.arch` decides, if given.
    let r_arch = match (platform_arch(&target.platform), &opts.arch) {
        (None, Some(arch)) => native_arch_name(arch),
        _ => target_r_arch(&target.platform),
    };
    let (r_name, r_binary) = match (r_install, &preferred) {
        (Some(inst), Some(_)) => (inst.name.clone(), get_r_binary(&inst.name)?),
        _ => rvenv_r_installation(
            &target.r_version,
            &r_arch,
            opts.install_r && !opts.dry_run,
            opts.dry_run,
        )?,
    };

    // `rig pkg sync` installs into a library of that R version, by default
    // its default library, so it can only be resolved now.
    let (library_path, library_tag) = match &opts.pkg_sync {
        Some(pkg_sync) => {
            let lib = crate::pkg::list::resolve_library_for(pkg_sync.library.as_deref(), &r_name)?;
            let tag = lib.tag();
            (lib.path, tag)
        }
        None => {
            let path = project_library(root)?;
            let tag = format!("({})", path.display());
            (path, tag)
        }
    };

    // `rig proj init` does not create the project library, this is where it
    // comes from. Create it now rather than just before the installs: an
    // up-to-date project with nothing to install still gets a sync stamp
    // written into it. Skipped under `--dry-run`, which touches nothing.
    if !opts.dry_run {
        fs::create_dir_all(&library_path)?;
    }

    // The project environment is for the project library, so `rig pkg sync`
    // leaves it alone.
    if opts.pkg_sync.is_none() {
        // When the library is centralized, leave a compatibility symlink at
        // its default in-project location, `.rvenv/lib`, pointing at the real
        // (centralized) library -- mirroring uv's `.venv` junction for its
        // own `centralized-project-envs` feature. Anything that still
        // expects a real `.rvenv/lib` (manual inspection, other tools) keeps
        // working; recreated on every sync like the rest of `.rvenv`.
        if !opts.dry_run && crate::utils::get_proj_library_root()?.is_some() {
            link_library_compat_symlink(&project_library_in_tree(root), &library_path)?;
        }
        // The base of the shared tools library, `__tools` alongside it (see
        // `RvenvCfg::tools_lib`). Resolved here, once, rather than by the
        // shim at R startup: `rig run`'s wrapper sets `R_LIBS_USER` to the
        // project library before R starts, so by the time R gets to read
        // its own default user library it is already gone.
        let (tools_main, _) = get_library_path(&r_name, true)?;
        let cfg = RvenvCfg {
            r_version: r_name.clone(),
            r_minor: minor_r_version(&target.r_version)?,
            r_binary: r_binary.clone(),
            platform: target.platform.clone(),
            r_arch: rvenv_r_arch(&r_name),
            rig_version: env!("CARGO_PKG_VERSION").to_string(),
            tools_lib: tools_main.join("__tools"),
        };
        // An environment that was built against a different R is not stale,
        // it is broken: R packages are tied to the R minor version. Say so,
        // because the packages already in the library are about to be used
        // with a different R than they were installed for.
        if let Some(old) = read_rvenv_cfg(root)? {
            if old.r_minor != cfg.r_minor || old.r_arch != cfg.r_arch {
                let msg = format!(
                    "This environment was built for R {} ({}), rebuilding it for R {} ({}). \
                     Remove {} and sync again if a package misbehaves.",
                    old.r_minor,
                    old.r_arch,
                    cfg.r_minor,
                    cfg.r_arch,
                    library_path.display()
                );
                OUTPUT.warn(&msg);
            }
        }

        // The repositories the lock was solved with, so the environment
        // installs from the same ones, with or without a manifest.
        let repos = &lock.tool.rig.repositories;
        if opts.dry_run {
            // Built for a different R, or out of date in a way `rig proj
            // status` sees, e.g. the lock file changed since the last sync.
            // A different rig version alone does not count, the environment
            // works the same.
            let reason = match read_rvenv_cfg(root)? {
                None => Some("the environment has not been created yet".to_string()),
                Some(old) if old.r_version != cfg.r_version || old.r_arch != cfg.r_arch => Some(
                    format!("it was built for R {} ({})", old.r_version, old.r_arch),
                ),
                Some(old)
                    if RvenvCfg {
                        rig_version: cfg.rig_version.clone(),
                        ..old.clone()
                    } != cfg =>
                {
                    Some(format!("{} is out of date", RVENV_CFG_FILE))
                }
                Some(_) => rvenv_sync_needed(root)?,
            };
            if let Some(reason) = reason {
                OUTPUT.info(&format!(
                    "Would refresh the project environment for R {} ({}), {}",
                    r_name,
                    r_binary.display(),
                    reason
                ));
                stale.push(reason);
            }
        } else {
            let written = rvenv_sync(root, &cfg, repos, target.bioc_version.as_deref())?;
            if written.is_empty() {
                debug!(
                    "Project environment for R {} ({}) is already up to date",
                    r_name,
                    r_binary.display()
                );
            } else {
                for path in &written {
                    let path = path.strip_prefix(root).unwrap_or(path);
                    debug!("Updated {}", path.display());
                }
                OUTPUT.success(&format!(
                    "Updated the project environment for R {} ({})",
                    r_name,
                    r_binary.display()
                ));
            }
        }
    }

    // A package already in the library, at the version and provenance the
    // lockfile asks for, does not need to be downloaded or reinstalled.
    // Under `--dry-run` the library may not exist yet (its creation above was
    // skipped too), which just means nothing is installed.
    let already_installed = if library_path.exists() {
        read_installed(&library_path)?
    } else {
        vec![]
    };

    // A package in the library that is not wanted any more (dropped from
    // `rproj.toml`, or left over from before `--no-dev`) is removed by
    // default, the same as `uv sync`; `--inexact` leaves it alone. The base
    // packages are never touched, even under prune, since they are not
    // something a lockfile ever lists in the first place.
    if !opts.inexact {
        let wanted_names: HashSet<&str> = wanted.iter().map(|p| p.package.as_str()).collect();
        let extras: Vec<&InstalledPackage> = already_installed
            .iter()
            .filter(|p| {
                !wanted_names.contains(p.package.as_str())
                    && !BASE_PKGS.contains(&p.package.as_str())
            })
            .collect();
        if !extras.is_empty() {
            let names = extras
                .iter()
                .map(|p| format!("{} ({})", p.package, p.version))
                .collect::<Vec<_>>()
                .join(", ");
            let word = if extras.len() == 1 {
                "package"
            } else {
                "packages"
            };
            if opts.dry_run {
                OUTPUT.info(&format!(
                    "Would remove {} {} no longer in {}: {}",
                    extras.len(),
                    word,
                    RPROJ_LOCK_FILE,
                    names
                ));
                stale.push(format!(
                    "{} {} not in {}",
                    extras.len(),
                    word,
                    RPROJ_LOCK_FILE
                ));
            } else {
                let mut removed: Vec<&InstalledPackage> = vec![];
                let mut failed: Vec<String> = vec![];
                for extra in &extras {
                    match remove_package(&extra.path) {
                        Ok(()) => removed.push(extra),
                        Err(err) => {
                            OUTPUT.error(&err);
                            failed.push(extra.package.clone());
                        }
                    }
                }
                if !removed.is_empty() {
                    let names = removed
                        .iter()
                        .map(|p| format!("{} ({})", p.package, p.version))
                        .collect::<Vec<_>>()
                        .join(", ");
                    OUTPUT.success(&format!(
                        "Removed {} {} no longer in {}: {}",
                        removed.len(),
                        word,
                        RPROJ_LOCK_FILE,
                        names
                    ));
                    debug!("Removed {} from {}", names, library_path.display());
                }
                if !failed.is_empty() {
                    bail!("Failed to remove {}", failed.join(", "));
                }
            }
        }
    }

    let already_installed: Vec<InstalledPackage> = if library_path.exists() {
        read_installed(&library_path)?
    } else {
        vec![]
    };
    let r_platform = r_platform(&r_binary.to_string_lossy());
    let plan = plan_installs(wanted, &already_installed, false, r_platform.as_deref());
    print_plan(&library_tag, &plan);
    let todo: Vec<&RprojLockPackage> = plan
        .iter()
        .filter(|p| p.install)
        .map(|p| p.package)
        .collect();

    // The `rvenv` package in `.rvenvlib` compares this stamp to
    // `rproj.lock` and warns in every R session while they differ, so it has
    // to be updated even when there was nothing to install. A library of
    // `rig pkg sync` is not a project library, it gets no stamp.
    if todo.is_empty() {
        if !opts.dry_run && opts.pkg_sync.is_none() {
            write_sync_stamp(&library_path, &lock_path)?;
        }
        if stale.is_empty() {
            OUTPUT.success(&format!(
                "Everything is up to date in {}",
                library_path.display()
            ));
        }
        debug!("Nothing to install in {}", library_path.display());
        return sync_check_result(opts, &stale);
    }

    // The OS packages the R packages need, on Linux, before downloading
    // anything: a dry run shows them too.
    crate::sysreqs::ensure(&todo, opts.sysreqs, opts.dry_run)?;

    if opts.dry_run {
        OUTPUT.info(&format!(
            "Would install {} of {} packages to {}",
            todo.len(),
            wanted.len(),
            library_path.display()
        ));
        stale.push(format!(
            "{} package{} to install",
            todo.len(),
            if todo.len() == 1 { "" } else { "s" }
        ));
        return sync_check_result(opts, &stale);
    }

    // Download only the packages that are actually going to be installed
    OUTPUT.status("Downloading packages");
    let to_download: Vec<RprojLockPackage> = todo.iter().map(|p| (*p).clone()).collect();
    download_lockfile_packages(&to_download)?;

    // Get cache directory where packages were downloaded
    let cache_dir = get_cache_dir()?;

    // Install with the R version the lock file was solved for, not whatever
    // is on `PATH`: an installed R package is tied to the R minor version.
    let r_binary = r_binary
        .to_str()
        .ok_or("The R installation path is not valid Unicode")?;

    // Build Vec<PackageInfo> for the packages that need installing
    let built = BuiltCache::new(&target.r_version, r_binary);
    let installing: HashSet<&str> = todo.iter().map(|p| p.package.as_str()).collect();
    let packages: Vec<PackageInfo> = todo
        .iter()
        .map(|pkg| lockfile_package_info(pkg, wanted, &installing, &cache_dir, built.as_ref()))
        .collect();

    let max_concurrent = match opts.max_concurrent {
        Some(n) => n,
        None => crate::utils::get_concurrent_installs()?,
    };

    let total_packages = packages.len();
    OUTPUT.status(&format!(
        "Installing {} of {} packages to {}",
        total_packages,
        wanted.len(),
        library_path.display()
    ));

    let installed = install_packages(packages, &library_path, r_binary, max_concurrent)?;

    if opts.pkg_sync.is_none() {
        write_sync_stamp(&library_path, &lock_path)?;
    }

    OUTPUT.success(&format!(
        "Deployment complete, installed {} packages",
        installed
    ));
    Ok(())
}

/// What to install for one lockfile entry, including the provenance
/// `RprojLockTarget::from_solution` recorded in its `metadata`.
///
/// `built` is the cache of packages rig compiled itself, and only a source
/// package has anything to do with it: a binary is already built, and rig has
/// nothing to add to it. A source package's place in it is keyed on what the
/// lock records about its build, if anything.
///
/// A package whose lock entry records nothing is identified by its
/// downloaded file instead, see [`identify_build`].
///
/// `lock_packages` is every package the lock has for the target, and
/// `installing` names the ones being installed, `pkg` among them.
pub(crate) fn lockfile_package_info(
    pkg: &RprojLockPackage,
    lock_packages: &[RprojLockPackage],
    installing: &HashSet<&str>,
    cache_dir: &Path,
    built: Option<&BuiltCache>,
) -> PackageInfo {
    let mut remote: HashMap<String, String> = HashMap::new();
    for field in REMOTE_GIT_FIELDS {
        if let Some(value) = pkg.metadata.get(*field) {
            remote.insert(field.to_string(), value.clone());
        }
    }
    let mut file_path = lockfile_package_path(pkg, cache_dir);
    // An r-universe package that had to be built from git, see
    // `download_r_universe_packages`: its file is not there, its git
    // checkout is, and it is installed from source.
    let mut binary = pkg.binary;
    if let Some((_, commit, subdir)) = git_fallback(pkg) {
        let checkout = cache_dir
            .join("packages")
            .join(git_fallback_target(&commit));
        if !file_path.exists() && checkout.exists() {
            file_path = match subdir {
                Some(subdir) => checkout.join(subdir),
                None => checkout,
            };
            binary = false;
        }
    }
    let mut info = PackageInfo {
        name: pkg.package.clone(),
        version: pkg.version.clone(),
        binary,
        file_path,
        // A package whose dependency is already installed must not wait for
        // it: the installer only starts a package once every name in its
        // `dependencies` has been installed *by this run*, and a name that is
        // not being installed at all would stall the whole batch.
        dependencies: pkg
            .dependencies
            .iter()
            .filter(|d| installing.contains(d.as_str()))
            .cloned()
            .collect(),
        hash: pkg.metadata.get(REMOTE_HASH_FIELD).cloned(),
        linkingto: pkg
            .metadata
            .get(REMOTE_LINKINGTO_FIELD)
            .map(|s| parse_linkingto(s))
            .unwrap_or_default(),
        built: None,
        remote,
    };
    let Some(cache) = built.filter(|_| !info.binary) else {
        return info;
    };
    match lock_package_source(pkg) {
        // A local package is keyed on its `RemoteSha`, which is a stat digest
        // (path/size/mtime, not content) for a directory and a real content
        // sha256 for a file (see `read_local_package`).
        Some(LockSource::Local { .. }) => {
            if info.remote.contains_key(REMOTE_SHA_FIELD) {
                info.built = cache.path(&info);
            }
        }
        _ => {
            if !info.hash.is_some() && !info.remote.contains_key(REMOTE_SHA_FIELD) {
                identify_build(&mut info, lock_packages, installing, cache_dir);
            }
            info.built = cache.path(&info);
        }
    }
    info
}

/// Where to install a lockfile entry from.
fn lockfile_package_path(pkg: &RprojLockPackage, cache_dir: &Path) -> PathBuf {
    let source = lock_package_source(pkg);
    match &source {
        Some(LockSource::Local { path }) => PathBuf::from(path),
        _ => {
            let base = cache_dir.join("packages").join(&pkg.target);
            match source.as_ref().and_then(|s| s.subdir()) {
                Some(subdir) => base.join(subdir),
                None => base,
            }
        }
    }
}

/// Identify the build of `info` by its downloaded file (when possible).
fn identify_build(
    info: &mut PackageInfo,
    lock_packages: &[RprojLockPackage],
    installing: &HashSet<&str>,
    cache_dir: &Path,
) {
    let digest = |path: &Path| crate::utils::calculate_file_hash(path).ok();
    let Some(description) = crate::built::read_archive_description(&info.file_path) else {
        debug!("Not caching {}: no readable DESCRIPTION", info.name);
        return;
    };
    let Some(identity) = digest(&info.file_path) else {
        debug!("Not caching {}: cannot hash its source", info.name);
        return;
    };

    let mut linkingto: Vec<(String, String, String)> = vec![];
    for name in crate::built::linkingto_names(&description) {
        let Some(dep) = lock_packages.iter().find(|p| p.package == name) else {
            continue;
        };
        let recorded = dep
            .metadata
            .get(REMOTE_HASH_FIELD)
            .or_else(|| dep.metadata.get(REMOTE_SHA_FIELD))
            .cloned();
        let dep_identity = match recorded {
            Some(identity) => Some(identity),
            None if installing.contains(name.as_str()) => {
                digest(&lockfile_package_path(dep, cache_dir))
            }
            None => None,
        };
        let Some(dep_identity) = dep_identity else {
            debug!(
                "Not caching {}: cannot identify its LinkingTo package {}",
                info.name, name
            );
            return;
        };
        linkingto.push((name, dep.version.clone(), dep_identity));
    }
    linkingto.sort();
    info.hash = Some(identity);
    info.linkingto = linkingto;
}

/// Cache package files forever. They are immutable on PPM.
/// This will be different for CRAN and CRAN-like repositories.
pub(crate) const PACKAGE_FILE_TTL: Duration = Duration::MAX;

/// Download every package a lockfile names into the package cache.
///
/// Takes a plain package slice, not a whole lockfile, so any caller with a
/// `Vec<RprojLockPackage>` can use it directly — `rig pkg install`, which
/// solves in memory and never writes a lockfile, and `rig proj sync`, which
/// reads one target's packages out of `rproj.lock`.
pub(crate) fn download_lockfile_packages(
    packages: &[RprojLockPackage],
) -> Result<(), Box<dyn Error>> {
    // Get cache directory
    let cache_dir = get_cache_dir()?;

    // An r-universe package can be built from git if its file is gone, see
    // `download_r_universe_packages`.
    let (fallback_packages, packages): (Vec<&RprojLockPackage>, Vec<&RprojLockPackage>) =
        packages.iter().partition(|pkg| git_fallback(pkg).is_some());
    // A git/GitHub/url package's `target` is a directory, fetched by
    // checking out a git worktree or downloading and extracting an archive,
    // not a plain HTTP download to a file -- handled separately, see
    // `fetch_git_lockfile_packages`.
    let (git_packages, http_packages): (Vec<&RprojLockPackage>, Vec<&RprojLockPackage>) =
        packages.into_iter().partition(|pkg| {
            !matches!(
                lock_package_source(pkg),
                None | Some(LockSource::Http { .. })
            )
        });

    fetch_git_lockfile_packages(&git_packages, &cache_dir)?;
    download_http_lockfile_packages(&http_packages, &cache_dir)?;
    download_r_universe_packages(&fallback_packages, &cache_dir)
}

/// The git source after the file of a lockfile package, if it has one: an
/// r-universe package, see [`crate::repos::r_universe`]. Its URL, commit and
/// subdirectory.
fn git_fallback(pkg: &RprojLockPackage) -> Option<(String, String, Option<String>)> {
    if !matches!(lock_package_source(pkg), Some(LockSource::Http { .. })) {
        return None;
    }
    pkg.sources
        .iter()
        .skip(1)
        .find_map(|s| match LockSource::parse(s) {
            Ok(LockSource::Git {
                url,
                commit,
                subdir,
            }) => Some((url, commit, subdir)),
            _ => None,
        })
}

/// Where the git checkout of an r-universe package goes in the package
/// cache, see [`git_fallback`].
fn git_fallback_target(commit: &str) -> String {
    format!("git/r-universe/{}", commit)
}

/// Download r-universe packages, see [`crate::repos::r_universe`]. r-universe
/// replaces the file of a package when its git repository changes, so the
/// locked file may be gone, or a file of the same name may be another build.
/// A file that cannot be downloaded, or does not have the locked sha256, is
/// built from git instead, at the locked commit.
fn download_r_universe_packages(
    packages: &[&RprojLockPackage],
    cache_dir: &Path,
) -> Result<(), Box<dyn Error>> {
    for pkg in packages {
        let Some((url, commit, subdir)) = git_fallback(pkg) else {
            continue;
        };
        let file = cache_dir.join("packages").join(&pkg.target);
        let checkout = cache_dir
            .join("packages")
            .join(git_fallback_target(&commit));
        if !file.exists() && checkout.exists() {
            OUTPUT.success(&format!(
                "{} is cached at {}",
                pkg.package,
                checkout.display()
            ));
            continue;
        }

        let urls: Vec<String> = pkg
            .sources
            .iter()
            .filter(|s| matches!(LockSource::parse(s), Ok(LockSource::Http { .. })))
            .cloned()
            .collect();
        let urls: Vec<&str> = urls.iter().map(|s| s.as_str()).collect();
        create_parent_dir_if_needed(&file)?;
        // The sha256 of the file is in its URL. Without one, `RemoteHash`
        // is the sha256 of a source package, but not of a binary, see
        // `url_sha256`.
        let want = urls.iter().find_map(|u| url_sha256(u)).or_else(|| {
            pkg.metadata
                .get(REMOTE_HASH_FIELD)
                .filter(|_| !pkg.binary)
                .cloned()
        });
        let problem = match crate::download::download_first_available_(
            &urls,
            &file,
            Some(PACKAGE_FILE_TTL),
            None,
            None,
        ) {
            Err(e) => Some(format!("cannot download it: {}", e)),
            Ok(_) => match want.as_ref() {
                Some(want) => match crate::utils::calculate_file_hash(&file) {
                    Ok(have) if have == *want => None,
                    Ok(_) => Some("r-universe has another build of it now".to_string()),
                    Err(e) => Some(format!("cannot read it: {}", e)),
                },
                None => None,
            },
        };
        let Some(problem) = problem else {
            OUTPUT.success(&format!("Downloaded {}", pkg.package));
            continue;
        };

        if file.exists() {
            std::fs::remove_file(&file)?;
        }
        let msg = format!(
            "{} {}: {}, building it from {} at {}",
            pkg.package, pkg.version, problem, url, commit
        );
        OUTPUT.warn(&msg);
        create_parent_dir_if_needed(&checkout)?;
        crate::pkgsource::git::fetch_git_checkout(
            &url,
            Some(&commit),
            subdir.as_deref(),
            &checkout,
        )?;
        OUTPUT.success(&format!("Fetched {}", pkg.package));
    }
    Ok(())
}

/// The parsed `sources` entry of a lockfile package, see [`LockSource`].
/// `None` if it has no sources, or its first one does not parse.
fn lock_package_source(pkg: &RprojLockPackage) -> Option<LockSource> {
    pkg.sources.first().and_then(|s| LockSource::parse(s).ok())
}

/// Fetch every git/GitHub/url package in `packages` into its cache
/// directory: a shallow (`--depth 1`), sparse-checkout-scoped `git` fetch of
/// the locked commit (see [`crate::pkgsource::git::fetch_git_checkout`]) for
/// a git/GitHub source, or a cached archive download, verified against its
/// sha256, and extraction (see [`crate::pkgsource::url::fetch_url_checkout`])
/// for a `url` source. Everything comes from the package's `sources` entry,
/// see [`LockSource`], not from its `metadata`. Skipped entirely when the
/// target directory already exists -- the target is keyed by the commit sha
/// (or archive sha256), so an existing one is always the right content.
fn fetch_git_lockfile_packages(
    packages: &[&RprojLockPackage],
    cache_dir: &Path,
) -> Result<(), Box<dyn Error>> {
    for pkg in packages {
        let source = match pkg.sources.first() {
            Some(s) => LockSource::parse(s)?,
            None => bail!("{} has no sources in the lockfile", pkg.package),
        };
        // A local source is already on disk, where the user pointed rig at
        // it, so there is nothing to fetch and nothing to cache.
        if matches!(source, LockSource::Local { .. }) {
            continue;
        }
        let target_dir = cache_dir.join("packages").join(&pkg.target);
        if target_dir.exists() {
            OUTPUT.success(&format!(
                "{} is cached at {}",
                pkg.package,
                target_dir.display()
            ));
            continue;
        }
        create_parent_dir_if_needed(&target_dir)?;

        match &source {
            LockSource::Git {
                url,
                commit,
                subdir,
            } => {
                OUTPUT.status(&format!("Fetching {} from {}", pkg.package, url));
                crate::pkgsource::git::fetch_git_checkout(
                    url,
                    Some(commit),
                    subdir.as_deref(),
                    &target_dir,
                )?;
            }
            LockSource::Archive { url, sha256, .. } => {
                OUTPUT.status(&format!("Fetching {} from {}", pkg.package, url));
                crate::pkgsource::url::fetch_url_checkout(url, Some(sha256), &target_dir)?;
            }
            LockSource::Local { .. } | LockSource::Http { .. } => unreachable!(),
        }
        OUTPUT.success(&format!("Fetched {}", pkg.package));
    }
    Ok(())
}

fn download_http_lockfile_packages(
    packages: &[&RprojLockPackage],
    cache_dir: &Path,
) -> Result<(), Box<dyn Error>> {
    // Build download list: (sources, target_path) for each package
    let mut downloads: Vec<(Vec<String>, PathBuf)> = Vec::new();
    for pkg in packages {
        let target_path = cache_dir.join("packages").join(&pkg.target);
        create_parent_dir_if_needed(&target_path)?;
        downloads.push((pkg.sources.clone(), target_path));
    }

    let total = downloads.len();
    if total == 0 {
        return Ok(());
    }

    // Track results using Cell for interior mutability
    let success_count = Cell::new(0);
    let cached_count = Cell::new(0);
    let errors: RefCell<Vec<(usize, String)>> = RefCell::new(Vec::new());

    // Download all packages concurrently with progress updates
    OUTPUT.status(&format!("Downloading {} packages", total));
    let overall_pb = OUTPUT.progress(total as u64, "Downloading");
    let result = download_multiple_first_available_with_progress(
        downloads,
        Some(PACKAGE_FILE_TTL),
        None,
        |idx, result| match result {
            Ok((downloaded, _etag)) => {
                if *downloaded {
                    success_count.set(success_count.get() + 1);
                    overall_pb.println(&format!("Downloaded: {}", packages[idx].package));
                } else {
                    cached_count.set(cached_count.get() + 1);
                    overall_pb.println(&format!("Cached: {}", packages[idx].package));
                }
                overall_pb.inc(1);
            }
            Err(e) => {
                errors.borrow_mut().push((idx, e.to_string()));
            }
        },
    );
    overall_pb.finish();
    result?;

    // Report every failure, in package order, before failing
    let mut errors = errors.into_inner();
    errors.sort_by_key(|(idx, _)| *idx);
    let messages: Vec<String> = errors
        .iter()
        .map(|(idx, err)| format!("Failed to download {}: {}", packages[*idx].package, err))
        .collect();
    match messages.len() {
        0 => {}
        1 => bail!("{}", messages[0]),
        n => {
            for msg in &messages {
                OUTPUT.error(msg);
            }
            bail!("Failed to download {} packages", n);
        }
    }

    OUTPUT.success(&format!(
        "{} packages downloaded, {} already cached",
        success_count.get(),
        cached_count.get()
    ));

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A lockfile package of an r-universe repository: its file at `url`,
    /// with sha256 `hash`, and the git commit `commit` of `repo`.
    fn r_universe_lock_package(
        name: &str,
        url: &str,
        hash: &str,
        repo: &str,
        commit: &str,
    ) -> RprojLockPackage {
        RprojLockPackage {
            package: name.to_string(),
            version: "1.0".to_string(),
            binary: true,
            platform: "testos".to_string(),
            dependencies: vec![],
            metadata: HashMap::from([(REMOTE_HASH_FIELD.to_string(), hash.to_string())]),
            sources: vec![
                url.to_string(),
                LockSource::Git {
                    url: repo.to_string(),
                    commit: commit.to_string(),
                    subdir: None,
                }
                .to_string(),
            ],
            target: format!("bin/{}_1.0.tgz", name),
            groups: vec![],
            extra_groups: vec![],
            is_project: false,
            repository: Some("rlib".to_string()),
            system_requirements: None,
            os_type: None,
        }
    }

    // `#[ignore]`d for the same reason as the git tests in
    // `crate::pkgsource::git`: `git` spawns `git-upload-pack` via `PATH`,
    // which other tests change while the suite runs. Run with
    // `cargo test -- --ignored`.
    #[test]
    #[ignore]
    fn r_universe_packages_are_built_from_git_if_their_file_is_gone() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let fixture = crate::pkgsource::git::tests::bare_fixture();
        let repo = format!("file://{}", fixture.path().join("work").display());
        let probe = tempfile::tempdir().unwrap();
        let commit =
            crate::pkgsource::git::fetch_git_checkout(&repo, Some("main"), None, probe.path())
                .unwrap();

        let rt = tokio::runtime::Runtime::new().unwrap();
        let server = rt.block_on(MockServer::start());
        for (p, status, body) in [
            ("/good.tgz", 200, "good"),
            ("/changed.tgz", 200, "rebuilt"),
            ("/gone.tgz", 404, ""),
        ] {
            rt.block_on(
                Mock::given(method("GET"))
                    .and(path(p))
                    .respond_with(ResponseTemplate::new(status).set_body_string(body))
                    .mount(&server),
            );
        }
        let good_file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(good_file.path(), "good").unwrap();
        let hash = crate::utils::calculate_file_hash(good_file.path()).unwrap();

        let cache = tempfile::tempdir().unwrap();
        let pkgs: Vec<RprojLockPackage> = ["good", "changed", "gone"]
            .iter()
            .map(|n| {
                // The binary's sha256 is in its URL, like on r-universe.
                let url = format!("{}/{}.tgz?sha256={}", server.uri(), n, hash);
                r_universe_lock_package(n, &url, &hash, &repo, &commit)
            })
            .collect();
        let refs: Vec<&RprojLockPackage> = pkgs.iter().collect();
        download_r_universe_packages(&refs, cache.path()).unwrap();

        let checkout = cache
            .path()
            .join("packages")
            .join(git_fallback_target(&commit));
        let installing: HashSet<&str> = pkgs.iter().map(|p| p.package.as_str()).collect();
        let good = lockfile_package_info(&pkgs[0], &pkgs, &installing, cache.path(), None);
        assert!(good.binary);
        assert_eq!(
            good.file_path,
            cache.path().join("packages/bin/good_1.0.tgz")
        );
        assert!(good.file_path.exists());
        for pkg in &pkgs[1..] {
            let info = lockfile_package_info(pkg, &pkgs, &installing, cache.path(), None);
            assert!(!info.binary, "{}", pkg.package);
            assert_eq!(info.file_path, checkout, "{}", pkg.package);
            assert!(checkout.join("DESCRIPTION").exists());
            assert!(!cache.path().join("packages").join(&pkg.target).exists());
        }
    }

    #[test]
    fn git_fallback_needs_a_file_first() {
        let pkg = r_universe_lock_package("a", "https://x/a.tgz", "h", "https://g/a", "abc");
        assert_eq!(
            git_fallback(&pkg),
            Some(("https://g/a".to_string(), "abc".to_string(), None))
        );
        let mut git_only = pkg.clone();
        git_only.sources.remove(0);
        assert_eq!(git_fallback(&git_only), None);
    }
    use crate::dcf::RDepType;
    use crate::rproj::{Dependency, Group, Workspace};
    use std::collections::BTreeMap;

    fn exit_status(result: Result<(), Box<dyn Error>>) -> Option<i32> {
        result
            .err()
            .map(|e| e.downcast_ref::<ExitStatusError>().map_or(1, |e| e.status))
    }

    #[test]
    fn check_exit_status_codes() {
        assert_eq!(exit_status(check_exit_status(Ok(()))), None);
        assert_eq!(
            exit_status(check_exit_status(Err(check_failed("stale".to_string())))),
            Some(1)
        );
        assert_eq!(exit_status(check_exit_status(Err("boom".into()))), Some(2));
    }

    #[test]
    fn proj_lock_check_exit_status() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let check = || check_exit_status(proj_lock_check(root, RPROJ_LOCK_FILE, "rig proj lock"));
        // No project at all is an error.
        assert_eq!(exit_status(check()), Some(2));
        // A project without a lock file is out of date.
        fs::write(
            root.join(RPROJ_MANIFEST_FILE),
            "[project]\nname = \"p\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        assert_eq!(exit_status(check()), Some(1));
    }

    #[test]
    fn solve_repos_description_names_each_repo_once() {
        use crate::repos::feed::{CranlikeRepo, MetadataFeed};
        // P3M has CRAN's extended metadata, so it is named CRAN, like the
        // plain CRAN entry after it.
        let repos = vec![
            PkgRepo::Extended(MetadataFeed::cran()),
            PkgRepo::Cranlike(CranlikeRepo::new("CRAN", "https://cloud.r-project.org")),
        ];
        let (description, _) = describe_solve_repos(&repos, &RepoFilter::default());
        assert_eq!(description.as_deref(), Some("CRAN"));

        let repos = vec![
            PkgRepo::Extended(MetadataFeed::cran()),
            PkgRepo::Cranlike(CranlikeRepo::new("acme", "https://cran.acme.com")),
            PkgRepo::Cranlike(CranlikeRepo::new("CRAN", "https://cloud.r-project.org")),
        ];
        let (description, _) = describe_solve_repos(&repos, &RepoFilter::default());
        assert_eq!(description.as_deref(), Some("CRAN or acme"));
    }

    #[test]
    fn numeric_r_versions_are_not_installed_r_names() {
        assert!(is_numeric_r_version("4"));
        assert!(is_numeric_r_version("4.5"));
        assert!(is_numeric_r_version("4.5.1"));
        assert!(!is_numeric_r_version(""));
        assert!(!is_numeric_r_version("4."));
        assert!(!is_numeric_r_version("devel"));
        assert!(!is_numeric_r_version("4.0.5-x86_64"));
        assert!(!is_numeric_r_version("4.5-arm64"));
    }

    /// One target's rows for [`solution_table`], from `(package, version,
    /// kind, held back from)` tuples.
    fn solved_target(
        r_version: &str,
        platform: &str,
        rows: &[(&str, &str, &'static str, Option<&str>)],
    ) -> TargetSolution {
        TargetSolution {
            r_version: r_version.to_string(),
            platform: platform.to_string(),
            rows: rows
                .iter()
                .map(|(pkg, version, kind, held_back_from)| {
                    (
                        pkg.to_string(),
                        SolvedRow {
                            version: version.to_string(),
                            kind,
                            held_back_from: held_back_from.map(|v| v.to_string()),
                        },
                    )
                })
                .collect(),
        }
    }

    /// The table rows, without the header and with the column padding
    /// squeezed to a single space, so that the tests read as rows and not as
    /// whatever width the columns happen to have.
    fn table_rows(targets: &[TargetSolution]) -> Vec<String> {
        solution_table(targets)
            .to_string()
            .lines()
            .skip(2)
            .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
            .collect()
    }

    #[test]
    fn one_target_is_that_target() {
        let rows = table_rows(&[solved_target(
            "4.5.1",
            "macos-arm64",
            &[
                ("R", "4.5.1", "", None),
                ("cli", "3.6.5", "binary", None),
                ("glue", "1.8.0", "source", Some("1.8.1")),
            ],
        )]);
        assert_eq!(
            rows,
            vec![
                "R 4.5.1",
                "cli 3.6.5 binary",
                "glue 1.8.0 source held back for a binary package, latest is 1.8.1",
            ]
        );
    }

    #[test]
    fn agreeing_targets_collapse_to_one_row_each() {
        let rows = table_rows(&[
            solved_target("4.5.1", "macos-arm64", &[("cli", "3.6.5", "binary", None)]),
            solved_target(
                "4.5.1",
                "windows-x86_64",
                &[("cli", "3.6.5", "binary", None)],
            ),
        ]);
        assert_eq!(rows, vec!["cli 3.6.5 binary"]);
    }

    #[test]
    fn the_source_target_is_left_unsaid_unless_its_version_differs() {
        let rows = table_rows(&[
            solved_target(
                "4.5.1",
                "macos-arm64",
                &[
                    ("cli", "3.6.5", "binary", None),
                    ("glue", "1.8.0", "binary", None),
                ],
            ),
            solved_target(
                "4.5.1",
                "source",
                &[
                    ("cli", "3.6.5", "source", None),
                    ("glue", "1.8.1", "source", None),
                ],
            ),
        ]);
        assert_eq!(
            rows,
            vec![
                "cli 3.6.5 binary",
                "glue 1.8.0 binary",
                "1.8.1 source source"
            ]
        );
    }

    #[test]
    fn a_target_that_solved_differently_is_a_row_of_its_own() {
        let rows = table_rows(&[
            solved_target(
                "4.5.1",
                "macos-arm64",
                &[
                    ("cli", "3.6.5", "binary", None),
                    ("glue", "1.8.0", "binary", None),
                ],
            ),
            solved_target(
                "4.5.1",
                "windows-x86_64",
                &[
                    ("cli", "3.6.5", "source", None),
                    ("glue", "1.7.0", "source", None),
                ],
            ),
            solved_target(
                "4.5.1",
                "manylinux-x86_64",
                &[
                    ("cli", "3.6.5", "binary", None),
                    ("glue", "1.8.0", "binary", None),
                ],
            ),
        ]);
        // The first row of a package is the one most targets got, and only
        // the rows below it, the exceptions, name their targets.
        assert_eq!(
            rows,
            vec![
                "cli 3.6.5 binary",
                "3.6.5 source windows-x86_64",
                "glue 1.8.0 binary",
                "1.7.0 source windows-x86_64",
            ]
        );
    }

    #[test]
    fn a_whole_row_or_column_of_the_matrix_is_named_by_its_axis() {
        let held = |version: &'static str, from: Option<&'static str>| {
            move |rver: &str, platform: &str| {
                solved_target(rver, platform, &[("bslib", version, "binary", from)])
            }
        };
        let old = held("0.10.0", Some("0.12.0"));
        let new = held("0.12.0", None);
        let rows = table_rows(&[
            old("4.1", "macos-arm64"),
            old("4.1", "windows-x86_64"),
            new("4.4", "macos-arm64"),
            new("4.4", "windows-x86_64"),
            new("4.5", "macos-arm64"),
            new("4.5", "windows-x86_64"),
        ]);
        // Every platform of R 4.1, so the platforms need no naming, and the
        // version it was held back from is a row of the table already.
        assert_eq!(
            rows,
            vec![
                "bslib 0.12.0 binary",
                "0.10.0 binary R 4.1, held back for a binary package",
            ]
        );

        // The same the other way round: every R version of one platform.
        let rows = table_rows(&[
            solved_target("4.4", "macos-arm64", &[("cli", "3.6.5", "binary", None)]),
            solved_target("4.4", "windows-x86_64", &[("cli", "3.6.5", "source", None)]),
            solved_target("4.5", "macos-arm64", &[("cli", "3.6.5", "binary", None)]),
            solved_target("4.5", "windows-x86_64", &[("cli", "3.6.5", "source", None)]),
        ]);
        assert_eq!(
            rows,
            vec!["cli 3.6.5 binary", "3.6.5 source windows-x86_64"]
        );
    }

    #[test]
    fn r_and_the_base_packages_do_not_list_every_r_version() {
        let rows = table_rows(&[
            solved_target(
                "4.4",
                "macos-arm64",
                &[("R", "4.4", "", None), ("methods", "4.4", "", None)],
            ),
            solved_target(
                "4.6",
                "macos-arm64",
                &[("R", "4.6", "", None), ("methods", "4.6", "", None)],
            ),
        ]);
        assert_eq!(rows, vec!["R *", "methods *"]);
    }

    #[test]
    fn a_package_only_some_targets_have_says_which() {
        let rows = table_rows(&[
            solved_target("4.5.1", "macos-arm64", &[("cli", "3.6.5", "binary", None)]),
            solved_target(
                "4.5.1",
                "windows-x86_64",
                &[
                    ("cli", "3.6.5", "binary", None),
                    ("curl", "6.0.1", "binary", None),
                ],
            ),
        ]);
        assert_eq!(
            rows,
            vec!["cli 3.6.5 binary", "curl 6.0.1 binary not on macos-arm64"]
        );
    }

    #[test]
    fn a_held_back_version_no_other_target_has_names_the_version_it_lost() {
        let rows = table_rows(&[
            solved_target(
                "4.5.1",
                "macos-arm64",
                &[("glue", "1.8.0", "binary", Some("1.8.1"))],
            ),
            solved_target(
                "4.5.1",
                "windows-x86_64",
                &[("glue", "1.8.0", "binary", Some("1.8.1"))],
            ),
        ]);
        assert_eq!(
            rows,
            vec!["glue 1.8.0 binary held back for a binary package, latest is 1.8.1"]
        );

        let rows = table_rows(&[
            solved_target(
                "4.5.1",
                "macos-arm64",
                &[("glue", "1.8.0", "binary", Some("1.8.1"))],
            ),
            solved_target(
                "4.5.1",
                "windows-x86_64",
                &[("glue", "1.8.0", "binary", None)],
            ),
        ]);
        assert_eq!(
            rows,
            vec![
                "glue 1.8.0 binary",
                "1.8.0 binary macos-arm64, held back for a binary package, latest is 1.8.1",
            ]
        );
    }

    /// One lockfile entry: its name and the packages it depends on.
    fn locked(name: &str, deps: &[&str]) -> RprojLockPackage {
        RprojLockPackage {
            package: name.to_string(),
            version: "1.0.0".to_string(),
            binary: true,
            platform: "testos".to_string(),
            dependencies: deps.iter().map(|d| d.to_string()).collect(),
            metadata: HashMap::new(),
            sources: vec![],
            target: format!("bin/{}_1.0.0.tgz", name),
            groups: vec![],
            extra_groups: vec![],
            is_project: false,
            repository: None,
            system_requirements: None,
            os_type: None,
        }
    }

    fn dep(version: &str) -> Dependency {
        Dependency::Version(version.to_string())
    }

    /// A [`locked`] fixture tagged with the given `groups`/`extra_groups`,
    /// for [`sync_wanted_packages`] tests.
    fn locked_in(name: &str, groups: &[&str], extra_groups: &[&str]) -> RprojLockPackage {
        let mut pkg = locked(name, &[]);
        pkg.groups = groups.iter().map(|g| g.to_string()).collect();
        pkg.extra_groups = extra_groups.iter().map(|g| g.to_string()).collect();
        pkg
    }

    fn sync_opts() -> ProjSyncOptions {
        ProjSyncOptions::default()
    }

    fn names(packages: &[RprojLockPackage]) -> Vec<String> {
        let mut names: Vec<String> = packages.iter().map(|p| p.package.clone()).collect();
        names.sort();
        names
    }

    #[test]
    fn sync_wanted_packages_default_is_main_and_dev_only() {
        let packages = vec![
            locked_in("cli", &["main"], &[]),
            locked_in("devtools", &["dev"], &[]),
            locked_in("testthat", &["test"], &[]),
            locked_in("ggplot2", &[], &["viz"]),
        ];
        let wanted = sync_wanted_packages(&packages, &sync_opts());
        assert_eq!(names(&wanted), vec!["cli", "devtools"]);
    }

    #[test]
    fn sync_wanted_packages_no_dev_keeps_main_only() {
        let packages = vec![
            locked_in("cli", &["main"], &[]),
            locked_in("devtools", &["dev"], &[]),
        ];
        let opts = ProjSyncOptions {
            dev: false,
            ..sync_opts()
        };
        assert_eq!(names(&sync_wanted_packages(&packages, &opts)), vec!["cli"]);
    }

    #[test]
    fn sync_wanted_packages_group_adds_to_the_default_set() {
        let packages = vec![
            locked_in("cli", &["main"], &[]),
            locked_in("devtools", &["dev"], &[]),
            locked_in("testthat", &["test"], &[]),
        ];
        let opts = ProjSyncOptions {
            groups: vec!["test".to_string()],
            ..sync_opts()
        };
        assert_eq!(
            names(&sync_wanted_packages(&packages, &opts)),
            vec!["cli", "devtools", "testthat"]
        );
    }

    #[test]
    fn sync_wanted_packages_no_dev_with_explicit_group_dev_still_installs_dev() {
        let packages = vec![
            locked_in("cli", &["main"], &[]),
            locked_in("devtools", &["dev"], &[]),
        ];
        let opts = ProjSyncOptions {
            dev: false,
            groups: vec!["dev".to_string()],
            ..sync_opts()
        };
        assert_eq!(
            names(&sync_wanted_packages(&packages, &opts)),
            vec!["cli", "devtools"]
        );
    }

    #[test]
    fn sync_wanted_packages_all_groups_installs_every_group() {
        let packages = vec![
            locked_in("cli", &["main"], &[]),
            locked_in("devtools", &["dev"], &[]),
            locked_in("pkgdown", &["docs"], &[]),
            locked_in("ggplot2", &[], &["viz"]),
        ];
        let opts = ProjSyncOptions {
            all_groups: true,
            ..sync_opts()
        };
        assert_eq!(
            names(&sync_wanted_packages(&packages, &opts)),
            vec!["cli", "devtools", "pkgdown"]
        );
    }

    #[test]
    fn sync_os_compatible_skips_the_other_os() {
        let os_typed = |name: &str, os_type: Option<&str>| {
            let mut pkg = locked(name, &[]);
            pkg.os_type = os_type.map(|s| s.to_string());
            pkg
        };
        let packages = vec![
            os_typed("cli", None),
            os_typed("unix", Some("unix")),
            os_typed("RDesk", Some("windows")),
        ];

        let roots = HashSet::from(["cli", "unix", "RDesk"]);

        let (keep, skip) = sync_os_compatible(packages.clone(), &roots, OsType::Unix);
        assert_eq!(names(&keep), vec!["cli", "unix"]);
        assert_eq!(skip.incompatible, vec!["RDesk"]);
        assert!(skip.unneeded.is_empty());

        let (keep, skip) = sync_os_compatible(packages, &roots, OsType::Windows);
        assert_eq!(names(&keep), vec!["RDesk", "cli"]);
        assert_eq!(skip.incompatible, vec!["unix"]);
    }

    fn windows_only(name: &str, deps: &[&str]) -> RprojLockPackage {
        let mut pkg = locked(name, deps);
        pkg.os_type = Some("windows".to_string());
        pkg
    }

    #[test]
    fn sync_os_compatible_skips_what_only_skipped_packages_need() {
        let packages = vec![
            locked("cli", &["jsonlite"]),
            windows_only("RDesk", &["mirai", "jsonlite", "R6"]),
            locked("mirai", &["nanonext"]),
            locked("nanonext", &[]),
            locked("jsonlite", &[]),
            locked("R6", &[]),
        ];
        // `R6` is a direct dependency itself, `jsonlite` is also needed by
        // `cli`.
        let roots = HashSet::from(["cli", "RDesk", "R6"]);
        let (keep, skip) = sync_os_compatible(packages.clone(), &roots, OsType::Unix);
        assert_eq!(names(&keep), vec!["R6", "cli", "jsonlite"]);
        assert_eq!(skip.incompatible, vec!["RDesk"]);
        assert_eq!(skip.unneeded, vec!["mirai", "nanonext"]);

        // A lock without its roots: `cli` has no dependents, so it is one,
        // but `R6` is only reached through `RDesk`.
        let (keep, skip) = sync_os_compatible(packages.clone(), &HashSet::new(), OsType::Unix);
        assert_eq!(names(&keep), vec!["cli", "jsonlite"]);
        assert_eq!(skip.unneeded, vec!["mirai", "nanonext", "R6"]);

        // Nothing to skip on Windows, everything stays.
        let (keep, skip) = sync_os_compatible(packages, &roots, OsType::Windows);
        assert_eq!(keep.len(), 6);
        assert!(skip.incompatible.is_empty() && skip.unneeded.is_empty());
    }

    #[test]
    fn sync_wanted_packages_extra_installs_only_that_extra() {
        let packages = vec![
            locked_in("cli", &["main"], &[]),
            locked_in("ggplot2", &[], &["viz"]),
            locked_in("dbi", &[], &["db"]),
        ];
        let opts = ProjSyncOptions {
            extras: vec!["viz".to_string()],
            ..sync_opts()
        };
        assert_eq!(
            names(&sync_wanted_packages(&packages, &opts)),
            vec!["cli", "ggplot2"]
        );
    }

    #[test]
    fn sync_wanted_packages_all_extras_installs_every_extra_but_no_extra_groups() {
        let packages = vec![
            locked_in("cli", &["main"], &[]),
            locked_in("devtools", &["dev"], &[]),
            locked_in("pkgdown", &["docs"], &[]),
            locked_in("ggplot2", &[], &["viz"]),
            locked_in("dbi", &[], &["db"]),
        ];
        let opts = ProjSyncOptions {
            all_extras: true,
            ..sync_opts()
        };
        assert_eq!(
            names(&sync_wanted_packages(&packages, &opts)),
            vec!["cli", "dbi", "devtools", "ggplot2"]
        );
    }

    #[test]
    fn a_lock_files_r_version_matches_that_version_only() {
        assert!(r_version_matches("4.6.1", "4.6.1"));
        // A different patch release is a different R
        assert!(!r_version_matches("4.6.1", "4.6.0"));
        assert!(!r_version_matches("4.6.1", "4.6.2"));
        assert!(!r_version_matches("4.6.1", "4.5.1"));
        // A minor version matches all of its patch releases
        assert!(r_version_matches("4.6", "4.6.1"));
        assert!(r_version_matches("4.6", "4.6"));
        assert!(!r_version_matches("4.6", "4.5.1"));
        // `devel` and `next` are not version numbers
        assert!(!r_version_matches("4.6.1", "devel"));
        assert!(!r_version_matches("devel", "4.6.1"));
        assert!(r_version_matches("devel", "devel"));
    }

    #[test]
    fn the_target_platform_decides_the_architecture() {
        let native = native_arch_name(std::env::consts::ARCH);
        assert_eq!(target_r_arch("macos-x86_64"), "x86_64");
        assert_eq!(target_r_arch("linux-ubuntu-24.04-x86_64"), "x86_64");
        assert_eq!(target_r_arch("x86_64-apple-darwin"), "x86_64");
        assert_eq!(
            target_r_arch("x86_64-unknown-linux-gnu-ubuntu-24.04"),
            "x86_64"
        );
        assert_eq!(target_r_arch("not-a-platform"), native);
        assert_eq!(target_r_arch("source"), native);
        if cfg!(target_os = "macos") {
            assert_eq!(target_r_arch("macos-arm64"), "arm64");
            assert_eq!(target_r_arch("macos-aarch64"), "arm64");
            assert_eq!(target_r_arch("aarch64-apple-darwin"), "arm64");
        } else {
            assert_eq!(target_r_arch("linux-ubuntu-24.04-aarch64"), "aarch64");
        }
    }

    #[test]
    fn r_is_installed_for_the_architecture_the_lock_file_needs() {
        assert_eq!(
            r_add_args("4.6.1", "x86_64"),
            if cfg!(target_os = "macos") {
                vec!["rig", "add", "--arch", "x86_64", "4.6.1"]
            } else {
                vec!["rig", "add", "4.6.1"]
            }
        );
    }

    #[test]
    fn r_is_installed_in_a_child_process_only_if_rig_add_would_escalate() {
        // #503: in admin mode `rig add` re-runs the whole command line with
        // sudo, so the rest of `rig proj sync` would run as root.
        assert!(rig_add_in_child(Mode::Admin, false));
        assert!(!rig_add_in_child(Mode::Admin, true));
        assert!(!rig_add_in_child(Mode::User, false));
        assert!(!rig_add_in_child(Mode::User, true));
    }

    #[test]
    fn rig_add_child_command_is_a_valid_admin_mode_rig_add() {
        let cmd = rig_add_command(Path::new("/path/to/rig"), "4.6.1", "x86_64", false, None);
        assert_eq!(cmd.get_program(), "/path/to/rig");
        let args: Vec<String> = cmd
            .get_args()
            .map(|a| a.to_string_lossy().to_string())
            .collect();
        let mut expected = vec!["--admin".to_string()];
        expected.extend(r_add_args("4.6.1", "x86_64").into_iter().skip(1));
        assert_eq!(args, expected);
        assert_eq!(cmd.get_envs().count(), 0);

        // clap must accept it as `rig add` in admin mode
        let argv = std::iter::once("rig".to_string()).chain(args);
        let matches = rig_app().try_get_matches_from(argv).unwrap();
        assert!(matches.get_flag("admin"));
        let (name, addargs) = matches.subcommand().unwrap();
        assert_eq!(name, "add");
        assert_eq!(addargs.get_one::<String>("str").unwrap(), "4.6.1");
    }

    #[test]
    fn rig_add_child_command_keeps_the_cache_settings() {
        let cmd = rig_add_command(Path::new("rig"), "4.6.1", "x86_64", true, Some("/my/cache"));
        let envs: HashMap<String, String> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().to_string(),
                    v.unwrap().to_string_lossy().to_string(),
                )
            })
            .collect();
        assert_eq!(envs.get("RIG_NO_CACHE").map(|s| s.as_str()), Some("true"));
        assert_eq!(
            envs.get("RIG_CACHE_DIR").map(|s| s.as_str()),
            Some("/my/cache")
        );
    }

    #[test]
    fn lock_options_are_empty_without_exclude_newer() {
        let existing = RprojLockOptions {
            exclude_newer: Some("2020-01-01".to_string()),
            exclude_newer_span: None,
            prefer_binary: Some(3),
            ..Default::default()
        };
        let opts =
            resolve_lock_options(None, None, &ProjRepos::default(), Some(&existing)).unwrap();
        assert_eq!(
            opts,
            RprojLockOptions {
                repositories: ProjRepos::default().lock_repositories(),
                ..Default::default()
            }
        );
    }

    #[test]
    fn lock_options_record_prefer_binary() {
        let opts = resolve_lock_options(None, Some(5), &ProjRepos::default(), None).unwrap();
        assert_eq!(opts.prefer_binary, Some(5));
        assert_eq!(opts.exclude_newer, None);

        // An unchanged span keeps its cutoff, but takes the new lookback.
        let spec: ExcludeNewerSpec = "7 days".parse().unwrap();
        let existing = RprojLockOptions {
            exclude_newer: Some("2020-01-01".to_string()),
            exclude_newer_span: Some("7 days".to_string()),
            prefer_binary: None,
            ..Default::default()
        };
        let opts =
            resolve_lock_options(Some(&spec), Some(3), &ProjRepos::default(), Some(&existing))
                .unwrap();
        assert_eq!(opts.exclude_newer.as_deref(), Some("2020-01-01"));
        assert_eq!(opts.prefer_binary, Some(3));
        assert_ne!(opts, existing);
    }

    #[test]
    fn lock_options_record_an_absolute_cutoff() {
        let spec: ExcludeNewerSpec = "2020-01-01".parse().unwrap();
        let opts = resolve_lock_options(Some(&spec), None, &ProjRepos::default(), None).unwrap();
        assert_eq!(opts.exclude_newer.as_deref(), Some("2020-01-01"));
        assert_eq!(opts.exclude_newer_span, None);
    }

    #[test]
    fn lock_options_record_the_repositories() {
        let repos = ProjRepos::new(
            &[Repository::at_url("acme", "https://cran.acme.com")],
            BTreeMap::new(),
        );
        let opts = resolve_lock_options(None, None, &repos, None).unwrap();
        let names: Vec<&str> = opts.repositories.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["acme", "bioc", "cran"]);
        assert!(!opts.is_empty());

        let lock = RprojLock {
            version: RPROJ_LOCK_VERSION,
            tool: RprojLockTool { rig: opts.clone() },
            targets: vec![],
        };
        let text = lock.to_toml().unwrap();
        assert!(text.contains("[[tool.rig.repository]]"), "{}", text);
        let back: RprojLock = toml::from_str(&text).unwrap();
        assert_eq!(back.tool.rig, opts);

        // The type and `extend` of a repository round trip, too.
        let mut typed = lock;
        typed.tool.rig.repositories[0].repo_type = Some(crate::repos::detect::RepoType::Cran);
        typed.tool.rig.repositories[0].extend = Some(false);
        let text = typed.to_toml().unwrap();
        assert!(text.contains("type = \"cran\""), "{}", text);
        assert!(text.contains("extend = false"), "{}", text);
        let back: RprojLock = toml::from_str(&text).unwrap();
        assert_eq!(back.tool.rig, typed.tool.rig);
    }

    #[test]
    fn lock_target_repos_fit_checks_pins() {
        let mut pins = BTreeMap::new();
        pins.insert("cli".to_string(), "acme".to_string());
        let repos = ProjRepos::new(&[Repository::at_url("acme", "https://cran.acme.com")], pins);
        let mut target = RprojLockTarget {
            r_version: "4.5.1".to_string(),
            platform: "source".to_string(),
            direct_dependencies: vec![],
            bioc_version: None,
            packages: vec![locked_in("cli", &["main"], &[])],
        };
        assert!(!lock_target_repos_fit(&target, &repos));
        target.packages[0].repository = Some("acme".to_string());
        assert!(lock_target_repos_fit(&target, &repos));
    }

    #[test]
    fn lock_options_keep_the_cutoff_of_an_unchanged_span() {
        let spec: ExcludeNewerSpec = "7 days".parse().unwrap();
        let existing = RprojLockOptions {
            exclude_newer: Some("2020-01-01".to_string()),
            exclude_newer_span: Some("7 days".to_string()),
            prefer_binary: None,
            repositories: ProjRepos::default().lock_repositories(),
        };
        let opts = resolve_lock_options(Some(&spec), None, &ProjRepos::default(), Some(&existing))
            .unwrap();
        assert_eq!(opts, existing);

        // A different span resolves afresh, from today.
        let spec: ExcludeNewerSpec = "8 days".parse().unwrap();
        let opts = resolve_lock_options(Some(&spec), None, &ProjRepos::default(), Some(&existing))
            .unwrap();
        assert_eq!(opts.exclude_newer_span.as_deref(), Some("8 days"));
        assert_ne!(opts.exclude_newer.as_deref(), Some("2020-01-01"));
    }

    #[test]
    fn lock_options_round_trip_through_the_lock_file() {
        let lock = RprojLock {
            version: RPROJ_LOCK_VERSION,
            tool: RprojLockTool {
                rig: RprojLockOptions {
                    exclude_newer: Some("2020-01-01".to_string()),
                    exclude_newer_span: Some("7 days".to_string()),
                    prefer_binary: Some(5),
                    ..Default::default()
                },
            },
            targets: vec![],
        };
        let text = lock.to_toml().unwrap();
        assert!(
            text.contains("[tool.rig]\nexclude-newer = \"2020-01-01\"\n"),
            "{}",
            text
        );
        let back: RprojLock = toml::from_str(&text).unwrap();
        assert_eq!(back.tool, lock.tool);

        // No options, no `[tool]` table, as in older lock files.
        let lock = RprojLock {
            version: RPROJ_LOCK_VERSION,
            tool: Default::default(),
            targets: vec![],
        };
        let text = lock.to_toml().unwrap();
        assert!(!text.contains("[tool"), "{}", text);
        let back: RprojLock = toml::from_str(&text).unwrap();
        assert!(back.tool.is_empty());

        // Other tools' tables in a lock file are ignored, not an error.
        let text = format!(
            "version = {}\ntargets = []\n\n[tool.other]\nkey = 1\n\n[tool.rig]\nexclude-newer = \"2020-01-01\"\n",
            RPROJ_LOCK_VERSION
        );
        let back: RprojLock = toml::from_str(&text).unwrap();
        assert_eq!(back.tool.rig.exclude_newer.as_deref(), Some("2020-01-01"));
    }

    #[test]
    fn add_platform_extends_the_default_platform_set() {
        let opts = ProjLockOptions {
            add_platforms: vec!["ubuntu-24.04".to_string()],
            ..Default::default()
        };
        assert_eq!(
            lock_platform_specs(&opts, None),
            vec![
                None,
                Some("x86_64-w64-mingw32".to_string()),
                Some("x86_64-unknown-linux-gnu-manylinux_2_28".to_string()),
                Some("aarch64-apple-darwin".to_string()),
                Some("source".to_string()),
                Some("ubuntu-24.04".to_string()),
            ]
        );
    }

    #[test]
    fn host_only_locks_for_this_machine_only() {
        let opts = ProjLockOptions {
            host_only: true,
            add_platforms: vec!["windows".to_string()],
            ..Default::default()
        };
        assert_eq!(lock_platform_specs(&opts, None), vec![None]);
    }

    #[test]
    fn add_platform_extends_an_explicit_platform_list() {
        let opts = ProjLockOptions {
            platforms: vec!["macos".to_string()],
            add_platforms: vec!["windows".to_string(), "linux".to_string()],
            ..Default::default()
        };
        assert_eq!(
            lock_platform_specs(&opts, None),
            vec![
                Some("macos".to_string()),
                Some("windows".to_string()),
                Some("linux".to_string()),
            ]
        );
    }

    #[test]
    fn manifest_platforms_replace_the_default_set() {
        let manifest = vec!["aarch64-apple-darwin".to_string(), "source".to_string()];
        let opts = ProjLockOptions {
            add_platforms: vec!["x86_64-w64-mingw32".to_string()],
            ..Default::default()
        };
        assert_eq!(
            lock_platform_specs(&opts, Some(&manifest)),
            vec![
                Some("aarch64-apple-darwin".to_string()),
                Some("source".to_string()),
                Some("x86_64-w64-mingw32".to_string()),
            ]
        );
        // `--platform` wins over the manifest.
        let opts = ProjLockOptions {
            platforms: vec!["windows".to_string()],
            ..Default::default()
        };
        assert_eq!(
            lock_platform_specs(&opts, Some(&manifest)),
            vec![Some("windows".to_string())]
        );
    }

    #[test]
    fn manifest_r_versions_are_used_unless_given() {
        let manifest = vec!["4.5".to_string(), "4.6".to_string()];
        let opts = ProjLockOptions::default();
        assert_eq!(lock_r_versions(&opts, None), None);
        assert_eq!(
            lock_r_versions(&opts, Some(&manifest)),
            Some(manifest.clone())
        );
        // `--r-version` wins over the manifest.
        let opts = ProjLockOptions {
            r_versions: vec!["4.4".to_string()],
            ..Default::default()
        };
        assert_eq!(
            lock_r_versions(&opts, Some(&manifest)),
            Some(vec!["4.4".to_string()])
        );
    }

    #[test]
    fn lock_has_r_versions_matches_the_manifest() {
        let lock = |versions: &[&str]| RprojLock {
            version: RPROJ_LOCK_VERSION,
            tool: Default::default(),
            targets: versions
                .iter()
                .map(|v| RprojLockTarget {
                    r_version: v.to_string(),
                    platform: "source".to_string(),
                    direct_dependencies: vec![],
                    bioc_version: None,
                    packages: vec![],
                })
                .collect(),
        };
        let want =
            |versions: &[&str]| -> Vec<String> { versions.iter().map(|v| v.to_string()).collect() };
        assert!(lock_has_r_versions(
            &lock(&["4.5", "4.6"]),
            &want(&["4.6", "4.5"])
        ));
        assert!(lock_has_r_versions(&lock(&["4.5.2"]), &want(&["4.5"])));
        assert!(!lock_has_r_versions(
            &lock(&["4.5"]),
            &want(&["4.5", "4.6"])
        ));
        assert!(!lock_has_r_versions(
            &lock(&["4.5", "4.6"]),
            &want(&["4.5"])
        ));
        assert!(!lock_has_r_versions(&lock(&["4.50"]), &want(&["4.5"])));
    }

    #[test]
    fn default_lock_platforms_parse_to_the_expected_targets() {
        // These literals are `proj_lock`'s default `--platform` set (used
        // when the user gives none): host-independent so they resolve the
        // same regardless of which OS `rig proj lock` runs on.
        let windows = parse_platform_string("x86_64-w64-mingw32").unwrap();
        assert_eq!(windows.arch, "x86_64");
        assert_eq!(windows.os, "mingw32");

        let manylinux = parse_platform_string("x86_64-unknown-linux-gnu-manylinux_2_28").unwrap();
        assert_eq!(manylinux.arch, "x86_64");
        assert!(manylinux.os.starts_with("linux"));
        assert_eq!(manylinux.distro, None);

        let macos_arm64 = parse_platform_string("aarch64-apple-darwin").unwrap();
        assert_eq!(macos_arm64.arch, "aarch64");
        assert!(macos_arm64.os.starts_with("darwin"));
    }

    #[test]
    fn target_os_family_reads_the_platform_string() {
        assert_eq!(target_os_family("macos-arm64"), Some("macos"));
        assert_eq!(target_os_family("macos-x86_64"), Some("macos"));
        assert_eq!(target_os_family("windows-x86_64"), Some("windows"));
        assert_eq!(target_os_family("jammy-x86_64"), Some("linux"));
        assert_eq!(target_os_family("linux-ubuntu-24.04-x86_64"), Some("linux"));
        assert_eq!(target_os_family("aarch64-apple-darwin"), Some("macos"));
        assert_eq!(target_os_family("x86_64-w64-mingw32"), Some("windows"));
        assert_eq!(
            target_os_family("x86_64-unknown-linux-gnu-manylinux_2_28"),
            Some("linux")
        );
        assert_eq!(
            target_os_family("aarch64-unknown-linux-gnu-ubuntu-24.04"),
            Some("linux")
        );
        // A `--platform source` solve's platform has no OS. (Older lock
        // files used the bare CPU arch.)
        assert_eq!(target_os_family("source"), None);
        assert_eq!(target_os_family("aarch64"), None);
        assert_eq!(target_os_family("x86_64"), None);
    }

    fn target(r_version: &str, platform: &str) -> RprojLockTarget {
        RprojLockTarget {
            r_version: r_version.to_string(),
            platform: platform.to_string(),
            direct_dependencies: vec![],
            bioc_version: None,
            packages: vec![],
        }
    }

    /// The `(r_version, platform)` of the target [`similar_lock_target`]
    /// picks from a lock of `targets`, for a new `rver` / `platform`.
    fn similar(targets: &[(&str, &str)], rver: &str, platform: &str) -> Option<(String, String)> {
        let lock = RprojLock {
            version: RPROJ_LOCK_VERSION,
            tool: Default::default(),
            targets: targets.iter().map(|(r, p)| target(r, p)).collect(),
        };
        similar_lock_target(&lock, rver, platform)
            .map(|t| (t.r_version.clone(), t.platform.clone()))
    }

    fn pair(r: &str, p: &str) -> Option<(String, String)> {
        Some((r.to_string(), p.to_string()))
    }

    const U2204: &str = "x86_64-unknown-linux-gnu-ubuntu-22.04";
    const U2404: &str = "x86_64-unknown-linux-gnu-ubuntu-24.04";
    const U2604: &str = "x86_64-unknown-linux-gnu-ubuntu-26.04";
    const U2404_ARM: &str = "aarch64-unknown-linux-gnu-ubuntu-24.04";
    const D12: &str = "x86_64-unknown-linux-gnu-debian-12";
    const MANYLINUX: &str = "x86_64-unknown-linux-gnu-manylinux_2_28";
    const WIN: &str = "x86_64-w64-mingw32";
    const MAC_ARM: &str = "aarch64-apple-darwin";
    const MAC_X86: &str = "x86_64-apple-darwin";

    #[test]
    fn similar_lock_target_is_the_same_target_if_there_is_one() {
        let lock = [("4.5", WIN), ("4.5", U2404), ("4.4", U2404)];
        assert_eq!(similar(&lock, "4.4", U2404), pair("4.4", U2404));
        assert_eq!(similar(&lock, "4.5", WIN), pair("4.5", WIN));
    }

    #[test]
    fn similar_lock_target_prefers_the_closest_release_of_the_same_distro() {
        let lock = [
            ("4.5", WIN),
            ("4.5", D12),
            ("4.5", U2204),
            ("4.5", U2404),
            ("4.5", MANYLINUX),
        ];
        assert_eq!(similar(&lock, "4.5", U2604), pair("4.5", U2404));
        // A tie goes to the older release.
        let lock = [
            ("4.5", "x86_64-unknown-linux-gnu-ubuntu-26.10"),
            ("4.5", U2404),
        ];
        assert_eq!(
            similar(&lock, "4.5", "x86_64-unknown-linux-gnu-ubuntu-25.04"),
            pair("4.5", U2404)
        );
    }

    #[test]
    fn similar_lock_target_prefers_the_same_distro_on_another_arch() {
        let lock = [("4.5", D12), ("4.5", WIN), ("4.5", U2404_ARM)];
        assert_eq!(similar(&lock, "4.5", U2604), pair("4.5", U2404_ARM));
    }

    #[test]
    fn similar_lock_target_prefers_the_same_os() {
        let lock = [("4.5", U2404), ("4.5", WIN), ("4.5", MAC_X86)];
        assert_eq!(similar(&lock, "4.5", MAC_ARM), pair("4.5", MAC_X86));
        let lock = [("4.5", "source"), ("4.5", MAC_ARM), ("4.5", U2404)];
        assert_eq!(similar(&lock, "4.5", U2604), pair("4.5", U2404));
    }

    #[test]
    fn similar_lock_target_prefers_binaries_over_source() {
        let lock = [("4.5", "source"), ("4.5", U2404)];
        assert_eq!(similar(&lock, "4.5", WIN), pair("4.5", U2404));
        // A source target matches a source target, though.
        assert_eq!(similar(&lock, "4.4", "source"), pair("4.5", "source"));
    }

    #[test]
    fn similar_lock_target_takes_the_closest_r_version() {
        let lock = [("3.6", U2404), ("4.3", U2404), ("4.4", U2404), ("4.4", WIN)];
        assert_eq!(similar(&lock, "4.5", U2404), pair("4.4", U2404));
        // The platform counts first.
        assert_eq!(similar(&lock, "4.5", MAC_ARM), pair("4.4", U2404));
        assert_eq!(similar(&lock, "4.5", WIN), pair("4.4", WIN));
        // A tie goes to the older R version.
        let lock = [("4.6", U2404), ("4.4", U2404)];
        assert_eq!(similar(&lock, "4.5", U2404), pair("4.4", U2404));
        // Full versions, too.
        let lock = [("4.4.3", U2404), ("4.5.1", U2404)];
        assert_eq!(similar(&lock, "4.5.2", U2404), pair("4.5.1", U2404));
    }

    #[test]
    fn similar_lock_target_of_an_empty_lock_is_none() {
        assert_eq!(similar(&[], "4.5", U2404), None);
    }

    #[test]
    fn lock_target_preferences_use_a_similar_target() {
        let mut old = target("4.4", U2404);
        old.packages = vec![locked_version("cli", "3.6.3", &[])];
        let mut other = target("4.4", WIN);
        other.packages = vec![locked_version("cli", "3.6.1", &[])];
        let lock = RprojLock {
            version: RPROJ_LOCK_VERSION,
            tool: Default::default(),
            targets: vec![other, old],
        };
        let prefs = lock_target_preferences(&lock, "4.5", U2604, &HashSet::new());
        assert_eq!(
            prefs.get("cli"),
            Some(&RPackageVersion::from_str("3.6.3").unwrap())
        );
    }

    /// A direct dependency requirement, e.g. for [`lock_target_satisfies`]
    /// tests: `direct_dep("dplyr", ">= 1.0")`.
    fn direct_dep(name: &str, constraint: &str) -> DepVersionSpec {
        DepVersionSpec {
            name: name.to_string(),
            types: vec![],
            constraints: crate::rproj::parse_constraints(constraint).unwrap(),
        }
    }

    /// A [`RprojLockPackage`] fixture with a version other than `locked`'s
    /// hard-coded `"1.0.0"`, for [`lock_target_satisfies`] tests.
    fn locked_version(name: &str, version: &str, deps: &[&str]) -> RprojLockPackage {
        let mut pkg = locked(name, deps);
        pkg.version = version.to_string();
        pkg
    }

    /// A git/GitHub-sourced [`RprojLockPackage`] fixture, for
    /// [`lock_target_satisfies`]/[`lock_target_git_sources_fresh`] tests.
    fn locked_git(name: &str, url: &str, sha: &str) -> RprojLockPackage {
        let mut pkg = locked(name, &[]);
        pkg.metadata
            .insert(REMOTE_TYPE_FIELD.to_string(), "git".to_string());
        pkg.metadata.insert(
            crate::install::REMOTE_URL_FIELD.to_string(),
            url.to_string(),
        );
        pkg.metadata.insert(
            crate::install::REMOTE_SHA_FIELD.to_string(),
            sha.to_string(),
        );
        pkg
    }

    // ----------------------------------------------------------------
    // Packages whose lock entry does not identify their build

    /// A source tarball of `name` at `path`, with the given `DESCRIPTION`
    /// fields and a distinguishing `payload`.
    fn source_tarball(path: &Path, name: &str, fields: &str, payload: &str) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let enc = flate2::write::GzEncoder::new(
            fs::File::create(path).unwrap(),
            flate2::Compression::fast(),
        );
        let mut ar = tar::Builder::new(enc);
        let description = format!("Package: {name}\nVersion: 1.0.0\n{fields}");
        for (entry, text) in [
            ("DESCRIPTION", description.as_str()),
            ("src/code.c", payload),
        ] {
            let mut header = tar::Header::new_gnu();
            header.set_size(text.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            ar.append_data(&mut header, format!("{name}/{entry}"), text.as_bytes())
                .unwrap();
        }
        ar.into_inner().unwrap().finish().unwrap();
    }

    /// A lock entry without a hash, as a repository without checksums gives
    /// it, for the file `<cache>/packages/<target>`.
    fn unrecorded(name: &str, deps: &[&str], binary: bool) -> RprojLockPackage {
        let mut pkg = locked(name, deps);
        pkg.binary = binary;
        pkg.target = if binary {
            format!("bin/linux/jammy-x86_64/4.4/{name}_1.0.0.tar.gz")
        } else {
            format!("src/contrib/{name}_1.0.0.tar.gz")
        };
        pkg
    }

    /// Where each of `lock` would be cached, after the lock is planned.
    fn planned_builds(
        lock: &[RprojLockPackage],
        cache: &Path,
        built: &BuiltCache,
    ) -> Vec<PackageInfo> {
        let installing: HashSet<&str> = lock.iter().map(|p| p.package.as_str()).collect();
        lock.iter()
            .map(|p| lockfile_package_info(p, lock, &installing, cache, Some(built)))
            .collect()
    }

    fn built_of(infos: &[PackageInfo], name: &str) -> Option<PathBuf> {
        infos.iter().find(|i| i.name == name).unwrap().built.clone()
    }

    #[test]
    fn a_build_without_a_recorded_identity_is_keyed_by_its_files() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let built = BuiltCache::in_dir(&tmp.path().join("built"));
        let packages = cache.join("packages");
        source_tarball(
            &packages.join("src/contrib/cpp11_1.0.0.tar.gz"),
            "cpp11",
            "",
            "a",
        );
        source_tarball(
            &packages.join("src/contrib/foo_1.0.0.tar.gz"),
            "foo",
            "LinkingTo: cpp11 (>= 0.1), notinthelock\n",
            "foo",
        );
        // A binary package is not built, so it has no place in the cache.
        source_tarball(
            &packages.join("bin/linux/jammy-x86_64/4.4/bar_1.0.0.tar.gz"),
            "bar",
            "Built: R 4.4.0; x86_64-pc-linux-gnu; 2024-01-01 00:00:00 UTC; unix\n",
            "bar",
        );
        let lock = vec![
            unrecorded("cpp11", &[], false),
            unrecorded("foo", &["cpp11"], false),
            unrecorded("bar", &[], true),
        ];

        let infos = planned_builds(&lock, &cache, &built);
        for name in ["cpp11", "foo"] {
            assert!(built_of(&infos, name).is_some(), "{name}");
        }
        assert_eq!(built_of(&infos, "bar"), None);
        assert!(infos.iter().find(|i| i.name == "bar").unwrap().binary);
        // The identities are recorded as the packages' provenance.
        let cpp11 = infos.iter().find(|i| i.name == "cpp11").unwrap();
        let foo = infos.iter().find(|i| i.name == "foo").unwrap();
        let cpp11_hash = cpp11.hash.clone().unwrap();
        assert_eq!(
            foo.linkingto,
            vec![("cpp11".to_string(), "1.0.0".to_string(), cpp11_hash)]
        );
        assert!(foo.hash.is_some());
        let bar = infos.iter().find(|i| i.name == "bar").unwrap();
        assert!(bar.hash.is_none() && bar.linkingto.is_empty());

        // The same files give the same keys.
        let again = planned_builds(&lock, &cache, &built);
        for name in ["cpp11", "foo"] {
            assert_eq!(built_of(&infos, name), built_of(&again, name), "{name}");
        }

        // A different file for a package that is linked to changes the
        // dependent's key as well as its own.
        source_tarball(
            &packages.join("src/contrib/cpp11_1.0.0.tar.gz"),
            "cpp11",
            "",
            "b",
        );
        let changed = planned_builds(&lock, &cache, &built);
        assert_ne!(built_of(&infos, "cpp11"), built_of(&changed, "cpp11"));
        assert_ne!(built_of(&infos, "foo"), built_of(&changed, "foo"));

        // So does a different version of it.
        source_tarball(
            &packages.join("src/contrib/cpp11_1.0.0.tar.gz"),
            "cpp11",
            "",
            "a",
        );
        let mut newer = lock.clone();
        newer[0].version = "1.0.1".to_string();
        let versioned = planned_builds(&newer, &cache, &built);
        assert_ne!(built_of(&infos, "foo"), built_of(&versioned, "foo"));
    }

    #[test]
    fn a_recorded_identity_is_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let built = BuiltCache::in_dir(&tmp.path().join("built"));
        source_tarball(
            &cache.join("packages/src/contrib/foo_1.0.0.tar.gz"),
            "foo",
            "",
            "x",
        );
        let mut pkg = unrecorded("foo", &[], false);
        pkg.metadata
            .insert(REMOTE_HASH_FIELD.to_string(), "abc".to_string());
        let lock = vec![pkg];
        let after = planned_builds(&lock, &cache, &built);
        assert_eq!(after[0].hash.as_deref(), Some("abc"));
        assert!(after[0].built.is_some());
        assert_eq!(after[0].built, built.path(&after[0]));
    }

    #[test]
    fn a_build_that_cannot_be_identified_is_not_cached() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let built = BuiltCache::in_dir(&tmp.path().join("built"));
        let packages = cache.join("packages");
        source_tarball(
            &packages.join("src/contrib/foo_1.0.0.tar.gz"),
            "foo",
            "LinkingTo: cpp11\n",
            "x",
        );
        // `cpp11` is in the lock but its file is not there.
        let lock = vec![
            unrecorded("cpp11", &[], false),
            unrecorded("foo", &["cpp11"], false),
        ];
        let infos = planned_builds(&lock, &cache, &built);
        assert_eq!(built_of(&infos, "foo"), None);
    }

    /// A `LinkingTo` package without a hash that is installed already is not
    /// known to be the file the lock points at, so it does not identify the
    /// build of a package compiled against it.
    #[test]
    fn an_installed_linkingto_package_without_a_hash_is_not_identified() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let built = BuiltCache::in_dir(&tmp.path().join("built"));
        let packages = cache.join("packages");
        source_tarball(
            &packages.join("src/contrib/cpp11_1.0.0.tar.gz"),
            "cpp11",
            "",
            "a",
        );
        source_tarball(
            &packages.join("src/contrib/foo_1.0.0.tar.gz"),
            "foo",
            "LinkingTo: cpp11\n",
            "foo",
        );
        let lock = vec![
            unrecorded("cpp11", &[], false),
            unrecorded("foo", &["cpp11"], false),
        ];
        // Only `foo` is installed, `cpp11` is up to date in the library.
        let installing = HashSet::from(["foo"]);
        let info = lockfile_package_info(&lock[1], &lock, &installing, &cache, Some(&built));
        assert_eq!(info.built, None);

        // With a hash in the lock, the installed one is the one the lock has.
        let mut recorded = lock.clone();
        recorded[0]
            .metadata
            .insert(REMOTE_HASH_FIELD.to_string(), "abc".to_string());
        let info =
            lockfile_package_info(&recorded[1], &recorded, &installing, &cache, Some(&built));
        assert!(info.built.is_some());
    }

    /// An `R` that installs what `R CMD INSTALL ... -l LIB TARBALL` is given
    /// by writing a built package, and logs every install it does. The library
    /// is the argument after `-l`, the tarball the last argument.
    #[cfg(unix)]
    fn fake_r(dir: &Path) -> (String, PathBuf) {
        use std::os::unix::fs::PermissionsExt;
        let log = dir.join("installs.log");
        let r = dir.join("R");
        fs::write(
            &r,
            format!(
                "#!/bin/sh\n\
                 while [ $# -gt 0 ]; do\n\
                 \x20 if [ \"$1\" = \"-l\" ]; then lib=\"$2\"; fi\n\
                 \x20 pkg=\"$1\"\n\
                 \x20 shift\n\
                 done\n\
                 name=$(basename \"$pkg\" | cut -d_ -f1)\n\
                 echo \"$name\" >> '{}'\n\
                 mkdir -p \"$lib/$name/libs\"\n\
                 printf 'Package: %s\\nVersion: 1.0.0\\nBuilt: R 4.4.0\\n' \"$name\" > \"$lib/$name/DESCRIPTION\"\n\
                 echo compiled > \"$lib/$name/libs/$name.so\"\n",
                log.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&r, fs::Permissions::from_mode(0o755)).unwrap();
        (r.to_str().unwrap().to_string(), log)
    }

    #[cfg(unix)]
    fn compiled(log: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_to_string(log)
            .unwrap_or_default()
            .lines()
            .map(String::from)
            .collect();
        names.sort();
        names
    }

    /// The second library a lock is synced into gets the packages the first
    /// one compiled, also without a `RemoteHash` in the lock.
    #[cfg(unix)]
    #[test]
    fn a_second_library_reuses_what_the_first_one_compiled() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = tmp.path().join("cache");
        let built = BuiltCache::in_dir(&tmp.path().join("built"));
        let packages = cache.join("packages");
        source_tarball(
            &packages.join("src/contrib/cpp11_1.0.0.tar.gz"),
            "cpp11",
            "",
            "a",
        );
        source_tarball(
            &packages.join("src/contrib/foo_1.0.0.tar.gz"),
            "foo",
            "LinkingTo: cpp11\n",
            "foo",
        );
        let lock = vec![
            unrecorded("cpp11", &[], false),
            unrecorded("foo", &["cpp11"], false),
        ];
        let (r, log) = fake_r(tmp.path());
        let sync = |library: &str| {
            let library = tmp.path().join(library);
            fs::create_dir_all(&library).unwrap();
            let infos = planned_builds(&lock, &cache, &built);
            install_packages(infos, &library, &r, 2).unwrap();
            library
        };

        let first = sync("lib1");
        assert_eq!(compiled(&log), vec!["cpp11", "foo"]);
        let second = sync("lib2");
        assert_eq!(compiled(&log), vec!["cpp11", "foo"]);
        for lib in [&first, &second] {
            for name in ["cpp11", "foo"] {
                assert!(lib.join(name).join(format!("libs/{name}.so")).exists());
            }
            // What it was built from is recorded.
            let desc = fs::read_to_string(lib.join("foo/DESCRIPTION")).unwrap();
            assert!(desc.contains("RemoteHash"), "{desc}");
            assert!(
                desc.contains("RemoteLinkingToHashes: cpp11@1.0.0="),
                "{desc}"
            );
        }

        // A changed dependency compiles it and what is linked to it again,
        // but not the rest.
        source_tarball(
            &packages.join("src/contrib/cpp11_1.0.0.tar.gz"),
            "cpp11",
            "",
            "b",
        );
        sync("lib3");
        assert_eq!(compiled(&log), vec!["cpp11", "cpp11", "foo", "foo"]);
    }

    /// Where to install from comes from `sources`, not from `metadata`: a
    /// git package's subdir, and a local package's path.
    #[test]
    fn lockfile_package_path_reads_the_install_location_from_sources() {
        let cache = Path::new("/cache");
        let mut git = locked("mypkg", &[]);
        git.metadata.clear();
        git.sources = vec!["git+https://example.com/repo.git#commit=3f2a&subdir=pkgs/mypkg".into()];
        git.target = "git/git/3f2a".to_string();
        assert_eq!(
            lockfile_package_path(&git, cache),
            cache
                .join("packages")
                .join("git/git/3f2a")
                .join("pkgs/mypkg")
        );

        let mut local = locked("lpkg", &[]);
        local.metadata.clear();
        let dir = std::env::temp_dir().join("lpkg");
        local.sources = vec![reqwest::Url::from_directory_path(&dir).unwrap().to_string()];
        local.target = String::new();
        assert_eq!(
            lockfile_package_path(&local, cache)
                .components()
                .collect::<Vec<_>>(),
            dir.components().collect::<Vec<_>>()
        );
    }

    fn resolved_git_source(name: &str, url: &str, sha: &str) -> ResolvedGitSource {
        ResolvedGitSource {
            name: name.to_string(),
            version: RegistryPackageVersion::new(name, "1.0.0").unwrap(),
            ranges: HashMap::default(),
            git_source: GitSourceInfo {
                remote_type: "git",
                url: url.to_string(),
                host: None,
                repo: None,
                username: None,
                subdir: None,
                ref_: None,
                sha: sha.to_string(),
                binary: false,
            },
            system_requirements: None,
            os_type: None,
        }
    }

    #[test]
    fn existing_release_refs_reads_the_pinned_tag_and_sha() {
        let mut pkg = locked_git("mypkg", "https://github.com/me/mypkg.git", "abc123");
        pkg.metadata.insert(
            crate::install::REMOTE_REF_FIELD.to_string(),
            "v1.2.0".to_string(),
        );
        let mut t = target("4.6.1", "testos");
        t.packages = vec![pkg];
        let lock = RprojLock {
            version: RPROJ_LOCK_VERSION,
            tool: Default::default(),
            targets: vec![t],
        };
        let refs = existing_release_refs(&lock, &HashSet::new());
        assert_eq!(
            refs.get(&("https://github.com/me/mypkg.git".to_string(), None)),
            Some(&("v1.2.0".to_string(), "abc123".to_string()))
        );
    }

    #[test]
    fn lock_target_satisfies_an_unchanged_manifest() {
        let mut t = target("4.6.1", "testos");
        t.packages = vec![locked_version("dplyr", "1.1.0", &[])];
        t.direct_dependencies = vec![LockDirectDependency {
            name: "dplyr".to_string(),
            constraint: ">= 1.0.0".to_string(),
        }];
        let direct_deps = vec![direct_dep("dplyr", ">= 1.0.0")];
        assert!(lock_target_satisfies(&t, &direct_deps));
    }

    /// A project in `dir` with the manifest dependencies `deps`, and a lock
    /// with one R 4.6.1 target that pins dplyr 1.1.0.
    fn write_dplyr_project(dir: &Path, deps: &[(&str, &str)]) {
        let mut manifest = Rproj::minimal("test");
        for (name, req) in deps {
            manifest
                .dependencies
                .insert(name.to_string(), Dependency::Version(req.to_string()));
        }
        fs::write(
            dir.join(RPROJ_MANIFEST_FILE),
            toml::to_string(&manifest).unwrap(),
        )
        .unwrap();
        let mut t = target("4.6.1", "source");
        t.packages = vec![locked_version("dplyr", "1.1.0", &[])];
        t.direct_dependencies = vec![LockDirectDependency {
            name: "dplyr".to_string(),
            constraint: "*".to_string(),
        }];
        let lock = RprojLock {
            version: RPROJ_LOCK_VERSION,
            tool: RprojLockTool {
                rig: RprojLockOptions {
                    repositories: ProjRepos::default().lock_repositories(),
                    ..Default::default()
                },
            },
            targets: vec![t],
        };
        fs::write(dir.join(RPROJ_LOCK_FILE), lock.to_toml().unwrap()).unwrap();
    }

    #[test]
    fn lock_fits_an_unchanged_manifest() {
        crate::proj_repos::use_public_ppm();
        let dir = tempfile::tempdir().unwrap();
        write_dplyr_project(dir.path(), &[("R", "*"), ("dplyr", "*")]);
        assert!(lock_fits_manifest(dir.path()).unwrap());
    }

    #[test]
    fn lock_fits_settings_the_manifest_does_not_have() {
        crate::proj_repos::use_public_ppm();
        // E.g. from the user config of whoever made the lock.
        let dir = tempfile::tempdir().unwrap();
        write_dplyr_project(dir.path(), &[("dplyr", "*")]);
        let mut lock = read_existing_lock(dir.path()).unwrap();
        lock.tool.rig.prefer_binary = Some(5);
        lock.tool.rig.exclude_newer = Some("2024-01-01".to_string());
        fs::write(dir.path().join(RPROJ_LOCK_FILE), lock.to_toml().unwrap()).unwrap();
        assert!(lock_fits_manifest(dir.path()).unwrap());

        // But a setting in the manifest must match.
        let manifest = dir.path().join(RPROJ_MANIFEST_FILE);
        let text = fs::read_to_string(&manifest).unwrap();
        let with_tool = |tool: &str| {
            fs::write(&manifest, format!("{}\n[tool.rig]\n{}\n", text, tool)).unwrap();
        };
        with_tool("prefer-binary = 5");
        assert!(lock_fits_manifest(dir.path()).unwrap());
        with_tool("prefer-binary = false");
        assert!(!lock_fits_manifest(dir.path()).unwrap());
        with_tool("exclude-newer = \"2024-01-01\"");
        assert!(lock_fits_manifest(dir.path()).unwrap());
        with_tool("exclude-newer = \"2025-01-01\"");
        assert!(!lock_fits_manifest(dir.path()).unwrap());
    }

    #[test]
    fn lock_does_not_fit_a_changed_manifest() {
        crate::proj_repos::use_public_ppm();
        let dir = tempfile::tempdir().unwrap();
        write_dplyr_project(dir.path(), &[("dplyr", "*"), ("cli", "*")]);
        assert!(!lock_fits_manifest(dir.path()).unwrap());

        let dir = tempfile::tempdir().unwrap();
        write_dplyr_project(dir.path(), &[("dplyr", ">= 2.0.0")]);
        assert!(!lock_fits_manifest(dir.path()).unwrap());

        // The lock is for R 4.6.1, which the manifest does not allow.
        let dir = tempfile::tempdir().unwrap();
        write_dplyr_project(dir.path(), &[("R", ">= 4.7"), ("dplyr", "*")]);
        assert!(!lock_fits_manifest(dir.path()).unwrap());
    }

    #[test]
    fn no_lock_does_not_fit() {
        let dir = tempfile::tempdir().unwrap();
        write_dplyr_project(dir.path(), &[("dplyr", "*")]);
        fs::remove_file(dir.path().join(RPROJ_LOCK_FILE)).unwrap();
        assert!(!lock_fits_manifest(dir.path()).unwrap());
    }

    #[test]
    fn proj_lock_check_fails_for_a_missing_or_stale_lock() {
        crate::proj_repos::use_public_ppm();
        let dir = tempfile::tempdir().unwrap();
        write_dplyr_project(dir.path(), &[("dplyr", "*")]);
        assert!(proj_lock_check(dir.path(), RPROJ_LOCK_FILE, "rig proj lock").is_ok());

        let dir = tempfile::tempdir().unwrap();
        write_dplyr_project(dir.path(), &[("dplyr", ">= 2.0.0")]);
        let err = proj_lock_check(dir.path(), RPROJ_LOCK_FILE, "rig proj lock").unwrap_err();
        assert!(err.to_string().contains("is out of date"));

        fs::remove_file(dir.path().join(RPROJ_LOCK_FILE)).unwrap();
        let err = proj_lock_check(dir.path(), RPROJ_LOCK_FILE, "rig proj lock").unwrap_err();
        assert!(err.to_string().contains("No rproj.lock found"));
    }

    #[test]
    fn lock_target_does_not_satisfy_a_tightened_constraint() {
        let mut t = target("4.6.1", "testos");
        t.packages = vec![locked_version("dplyr", "1.1.0", &[])];
        t.direct_dependencies = vec![LockDirectDependency {
            name: "dplyr".to_string(),
            constraint: ">= 1.0.0".to_string(),
        }];
        // The manifest now asks for something newer than what's pinned.
        let direct_deps = vec![direct_dep("dplyr", ">= 2.0.0")];
        assert!(!lock_target_satisfies(&t, &direct_deps));
    }

    #[test]
    fn lock_target_does_not_satisfy_a_newly_added_dependency() {
        let mut t = target("4.6.1", "testos");
        t.packages = vec![locked_version("dplyr", "1.1.0", &[])];
        t.direct_dependencies = vec![LockDirectDependency {
            name: "dplyr".to_string(),
            constraint: "*".to_string(),
        }];
        // `tidyr` was just added to rproj.toml and has no fingerprint entry.
        let direct_deps = vec![direct_dep("dplyr", "*"), direct_dep("tidyr", "*")];
        assert!(!lock_target_satisfies(&t, &direct_deps));
    }

    #[test]
    fn lock_target_does_not_satisfy_a_removed_dependency() {
        let mut t = target("4.6.1", "testos");
        t.packages = vec![
            locked_version("dplyr", "1.1.0", &[]),
            locked_version("tidyr", "1.3.0", &[]),
        ];
        t.direct_dependencies = vec![
            LockDirectDependency {
                name: "dplyr".to_string(),
                constraint: "*".to_string(),
            },
            LockDirectDependency {
                name: "tidyr".to_string(),
                constraint: "*".to_string(),
            },
        ];
        // `tidyr` was just removed from rproj.toml.
        let direct_deps = vec![direct_dep("dplyr", "*")];
        assert!(!lock_target_satisfies(&t, &direct_deps));
    }

    #[test]
    fn lock_target_satisfies_skips_the_numeric_check_for_a_git_dependency() {
        let mut t = target("4.6.1", "testos");
        t.packages = vec![locked_git(
            "mypkg",
            "https://github.com/me/mypkg.git",
            "abc123",
        )];
        t.direct_dependencies = vec![LockDirectDependency {
            name: "mypkg".to_string(),
            constraint: "*".to_string(),
        }];
        let direct_deps = vec![direct_dep("mypkg", "*")];
        assert!(lock_target_satisfies(&t, &direct_deps));
    }

    #[test]
    fn git_sources_are_fresh_when_unchanged() {
        let mut t = target("4.6.1", "testos");
        t.packages = vec![locked_git(
            "mypkg",
            "https://github.com/me/mypkg.git",
            "abc123",
        )];
        let sources = vec![resolved_git_source(
            "mypkg",
            "https://github.com/me/mypkg.git",
            "abc123",
        )];
        assert!(lock_target_git_sources_fresh(&t, &sources));
    }

    #[test]
    fn git_sources_are_stale_when_the_resolved_commit_changed() {
        let mut t = target("4.6.1", "testos");
        t.packages = vec![locked_git(
            "mypkg",
            "https://github.com/me/mypkg.git",
            "abc123",
        )];
        // The branch moved since the lock was last written.
        let sources = vec![resolved_git_source(
            "mypkg",
            "https://github.com/me/mypkg.git",
            "def456",
        )];
        assert!(!lock_target_git_sources_fresh(&t, &sources));
    }

    #[test]
    fn resolve_git_sources_skips_the_project_itself() {
        // E.g. a dependency's `Remotes:` names the project, which comes from
        // its own directory: it is not fetched, so the bad URL is fine.
        let git_deps = vec![(
            "mypkg".to_string(),
            DepTable {
                git: Some("https://invalid.invalid/mypkg.git".to_string()),
                ..Default::default()
            },
        )];
        let own = HashSet::from(["mypkg".to_string()]);
        let sources =
            resolve_git_sources(&git_deps, &own, &HashMap::new(), &HashMap::new()).unwrap();
        assert!(sources.is_empty());
    }

    /// This machine, for an R of architecture `arch`, as a glibc Linux with
    /// no specific P3M build if it runs Linux, so the tests do not depend on
    /// the distro they run on, nor on P3M's status document.
    fn this_host_for_arch(arch: &str) -> SyncHost {
        let os = this_os_family();
        SyncHost {
            os,
            arch: native_arch_name(arch),
            linux: (os == "linux").then_some(LinuxHost {
                musl: false,
                distro: None,
            }),
        }
    }

    fn this_host() -> SyncHost {
        this_host_for_arch(std::env::consts::ARCH)
    }

    /// An x86_64 Linux machine, with `distro` as P3M's build for it.
    fn linux_host(musl: bool, distro: Option<(&str, &str)>) -> SyncHost {
        SyncHost {
            os: "linux",
            arch: native_arch_name("x86_64"),
            linux: Some(LinuxHost {
                musl,
                distro: distro.map(|(d, v)| (d.to_string(), v.to_string())),
            }),
        }
    }

    #[test]
    fn select_sync_target_ignores_other_linux_distros() {
        let fedora = linux_host(false, None);
        let targets = vec![target("4.6.1", "x86_64-unknown-linux-gnu-ubuntu-22.04")];
        assert!(select_sync_target(&targets, None, None, &fedora).is_err());
        let noble = linux_host(false, Some(("ubuntu", "24.04")));
        assert!(select_sync_target(&targets, None, None, &noble).is_err());
        let jammy = linux_host(false, Some(("ubuntu", "22.04")));
        let picked = select_sync_target(&targets, None, None, &jammy).unwrap();
        assert_eq!(picked.platform, "x86_64-unknown-linux-gnu-ubuntu-22.04");

        // The generic glibc target is used instead.
        let targets = vec![
            target("4.6.1", "x86_64-unknown-linux-gnu-ubuntu-22.04"),
            target("4.6.1", "x86_64-unknown-linux-gnu-manylinux_2_28"),
            target("4.6.1", "source"),
        ];
        for host in [&fedora, &noble] {
            let picked = select_sync_target(&targets, None, None, host).unwrap();
            assert_eq!(picked.platform, "x86_64-unknown-linux-gnu-manylinux_2_28");
        }
    }

    #[test]
    fn select_sync_target_prefers_this_distro_over_generic_linux() {
        let jammy = linux_host(false, Some(("ubuntu", "22.04")));
        let specific = target("4.6.1", "x86_64-unknown-linux-gnu-ubuntu-22.04");
        let generic = target("4.6.1", "x86_64-unknown-linux-gnu-manylinux_2_28");
        for targets in [
            vec![specific.clone(), generic.clone()],
            vec![generic.clone(), specific.clone()],
        ] {
            let picked = select_sync_target(&targets, None, None, &jammy).unwrap();
            assert_eq!(picked.platform, specific.platform);
        }

        // A higher R version still wins.
        let targets = vec![
            specific,
            target("4.6.2", "x86_64-unknown-linux-gnu-manylinux_2_28"),
        ];
        let picked = select_sync_target(&targets, None, None, &jammy).unwrap();
        assert_eq!(picked.platform, "x86_64-unknown-linux-gnu-manylinux_2_28");
    }

    #[test]
    fn select_sync_target_keeps_glibc_and_musl_apart() {
        let alpine = linux_host(true, None);
        let targets = vec![
            target("4.6.1", "x86_64-unknown-linux-gnu-manylinux_2_28"),
            target("4.6.1", "x86_64-unknown-linux-gnu-ubuntu-22.04"),
        ];
        assert!(select_sync_target(&targets, None, None, &alpine).is_err());
        let targets = vec![target("4.6.1", "x86_64-unknown-linux-musl")];
        let picked = select_sync_target(&targets, None, None, &alpine).unwrap();
        assert_eq!(picked.platform, "x86_64-unknown-linux-musl");
        let glibc = linux_host(false, None);
        assert!(select_sync_target(&targets, None, None, &glibc).is_err());
    }

    #[test]
    fn select_sync_target_is_a_noop_with_a_single_target() {
        let this_os = this_os_family();
        let platform = format!("{}-{}", this_os, std::env::consts::ARCH);
        let targets = vec![target("4.6.1", &platform)];
        let picked = select_sync_target(&targets, None, None, &this_host()).unwrap();
        assert_eq!(picked.r_version, "4.6.1");
    }

    #[test]
    fn select_sync_target_picks_the_requested_arch() {
        let this_os = this_os_family();
        let native = native_arch_name(std::env::consts::ARCH);
        // "arm64" on macOS, "aarch64" on Linux and Windows
        let other = native_arch_name(if native == "x86_64" {
            "arm64"
        } else {
            "x86_64"
        });
        let targets = vec![
            target("4.6.1", &format!("{}-{}", this_os, native)),
            target("4.6.1", &format!("{}-{}", this_os, other)),
        ];
        let picked = select_sync_target(&targets, None, None, &this_host_for_arch(&other)).unwrap();
        assert_eq!(
            platform_arch(&picked.platform)
                .map(native_arch_name)
                .as_deref(),
            Some(other.as_str())
        );
        let picked = select_sync_target(&targets, None, None, &this_host()).unwrap();
        assert_eq!(
            platform_arch(&picked.platform)
                .map(native_arch_name)
                .as_deref(),
            Some(native.as_str())
        );
    }

    #[test]
    fn host_platform_for_arch_uses_lock_platform_names() {
        let p = |os, arch| host_platform_for_arch(os, arch);
        assert_eq!(p("macos", "x86_64").as_deref(), Some("x86_64-apple-darwin"));
        assert_eq!(p("macos", "arm64").as_deref(), Some("aarch64-apple-darwin"));
        assert_eq!(
            p("windows", "x86_64").as_deref(),
            Some("x86_64-w64-mingw32")
        );
        assert_eq!(
            p("windows", "aarch64").as_deref(),
            Some("aarch64-w64-mingw32")
        );
        assert_eq!(p("linux", "x86_64"), None);
    }

    #[test]
    fn select_sync_target_ignores_foreign_os_targets() {
        let this_os = this_os_family();
        let other_os = if this_os == "linux" { "macos" } else { "linux" };
        let targets = vec![
            target("4.6.1", &format!("{}-{}", other_os, std::env::consts::ARCH)),
            target("4.5.0", &format!("{}-{}", this_os, std::env::consts::ARCH)),
        ];
        let picked = select_sync_target(&targets, None, None, &this_host()).unwrap();
        assert_eq!(picked.r_version, "4.5.0");
    }

    #[test]
    fn select_sync_target_matches_a_source_only_target_on_any_os() {
        // A `--platform source` solve's platform has no OS marker, so it
        // matches this machine regardless of OS. Older lock files used the
        // bare CPU arch, which also has no OS marker.
        let targets = vec![target("4.6.1", "source")];
        let picked = select_sync_target(&targets, None, None, &this_host()).unwrap();
        assert_eq!(picked.r_version, "4.6.1");
        let targets = vec![target("4.6.1", std::env::consts::ARCH)];
        let picked = select_sync_target(&targets, None, None, &this_host()).unwrap();
        assert_eq!(picked.r_version, "4.6.1");
    }

    #[test]
    fn select_sync_target_prefers_this_os_over_source() {
        let platform = format!("{}-{}", this_os_family(), std::env::consts::ARCH);
        for targets in [
            vec![target("4.6.1", &platform), target("4.6.1", "source")],
            vec![target("4.6.1", "source"), target("4.6.1", &platform)],
        ] {
            let picked = select_sync_target(&targets, None, None, &this_host()).unwrap();
            assert_eq!(picked.platform, platform);
        }

        // A higher R version still wins, even if it is source-only.
        let targets = vec![target("4.5.0", &platform), target("4.6.1", "source")];
        let picked = select_sync_target(&targets, None, None, &this_host()).unwrap();
        assert_eq!(picked.platform, "source");
    }

    #[test]
    fn select_sync_target_ignores_foreign_arch_targets() {
        let this_os = this_os_family();
        let other_arch = if std::env::consts::ARCH == "x86_64" {
            "arm64"
        } else {
            "x86_64"
        };
        let targets = vec![
            target("4.6.1", &format!("{}-{}", this_os, other_arch)),
            target("4.5.0", &format!("{}-{}", this_os, std::env::consts::ARCH)),
        ];
        let picked = select_sync_target(&targets, None, None, &this_host()).unwrap();
        assert_eq!(picked.r_version, "4.5.0");
    }

    #[test]
    fn select_sync_target_picks_the_highest_r_version_among_matches() {
        let this_os = this_os_family();
        let platform = format!("{}-{}", this_os, std::env::consts::ARCH);
        let targets = vec![
            target("4.5.0", &platform),
            target("4.6.1", &platform),
            target("4.4.2", &platform),
        ];
        let picked = select_sync_target(&targets, None, None, &this_host()).unwrap();
        assert_eq!(picked.r_version, "4.6.1");
    }

    #[test]
    fn select_sync_target_honors_an_explicit_r_version() {
        let this_os = this_os_family();
        let platform = format!("{}-{}", this_os, std::env::consts::ARCH);
        let targets = vec![target("4.5.0", &platform), target("4.6.1", &platform)];
        let picked = select_sync_target(&targets, Some("4.5.0"), None, &this_host()).unwrap();
        assert_eq!(picked.r_version, "4.5.0");
    }

    #[test]
    fn select_sync_target_errors_when_nothing_matches() {
        let other_os = if this_os_family() == "linux" {
            "macos"
        } else {
            "linux"
        };
        let targets = vec![target("4.6.1", &format!("{}-x86_64", other_os))];
        assert!(select_sync_target(&targets, None, None, &this_host()).is_err());
    }

    #[test]
    fn the_r_requirement_reads_as_it_does_in_the_manifest() {
        let deps = Rproj::minimal("mypkg").to_dep_version_specs(false).unwrap();
        let req = deps.dependencies.iter().find(|d| d.name == "R");
        assert_eq!(r_requirement(req), ">= 4.1");
        assert_eq!(r_requirement(None), "*");
    }

    #[test]
    fn compute_package_groups_keeps_the_non_dev_closure_only() {
        let mut manifest = Rproj::minimal("mypkg");
        manifest.dependencies.insert("cli".to_string(), dep("*"));
        manifest.dependency_groups.insert(
            "dev".to_string(),
            Group {
                include_groups: vec![],
                dependencies: BTreeMap::from([("testthat".to_string(), dep("*"))]),
            },
        );

        let packages = vec![
            locked("cli", &["glue"]),
            locked("glue", &[]),
            locked("testthat", &["waldo", "glue"]),
            locked("waldo", &[]),
        ];

        let groups = compute_package_groups(&manifest.dependency_group_roots().unwrap(), &packages);
        // `glue` is a dev dependency too, but a non-dev one pulls it in
        assert_eq!(groups.get("cli").unwrap(), &vec!["main".to_string()]);
        assert_eq!(
            groups.get("glue").unwrap(),
            &vec!["dev".to_string(), "main".to_string()]
        );
        assert_eq!(groups.get("testthat").unwrap(), &vec!["dev".to_string()]);
        assert_eq!(groups.get("waldo").unwrap(), &vec!["dev".to_string()]);
    }

    #[test]
    fn compute_package_groups_extras_are_tracked_separately_from_groups() {
        let mut manifest = Rproj::minimal("mypkg");
        manifest.dependencies.insert("cli".to_string(), dep("*"));
        manifest.optional_dependencies.insert(
            "viz".to_string(),
            BTreeMap::from([("ggplot2".to_string(), dep("*"))]),
        );

        let packages = vec![locked("cli", &[]), locked("ggplot2", &[])];

        let groups = compute_package_groups(&manifest.main_and_group_roots().unwrap(), &packages);
        assert_eq!(groups.get("cli").unwrap(), &vec!["main".to_string()]);
        assert_eq!(groups.get("ggplot2"), None);

        let extra_groups = compute_package_groups(&manifest.optional_dependency_roots(), &packages);
        assert_eq!(
            extra_groups.get("ggplot2").unwrap(),
            &vec!["viz".to_string()]
        );
        assert_eq!(extra_groups.get("cli"), None);
    }

    /// Write `manifest` into `dir`, creating it, as one project or one
    /// workspace member.
    fn write_manifest(dir: &Path, manifest: &Rproj) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join(RPROJ_MANIFEST_FILE), manifest.to_toml().unwrap()).unwrap();
    }

    /// A workspace of two members, `a` and `b`, under `root`: `a` depends on
    /// the sibling `b` and on `cli`, `b` on `glue`. The root manifest is a
    /// member too, and depends on nothing of its own.
    fn two_member_workspace(root: &Path) {
        let mut ws_root = Rproj::minimal("ws");
        ws_root.workspace = Some(Workspace {
            members: vec!["packages/*".to_string()],
            ..Default::default()
        });
        write_manifest(root, &ws_root);

        let mut a = Rproj::minimal("a");
        a.dependencies.insert("b".to_string(), dep("*"));
        a.dependencies.insert("cli".to_string(), dep("*"));
        write_manifest(&root.join("packages/a"), &a);

        let mut b = Rproj::minimal("b");
        b.dependencies.insert("glue".to_string(), dep("*"));
        write_manifest(&root.join("packages/b"), &b);
    }

    #[test]
    fn a_workspace_has_one_solve_root_per_member() {
        crate::proj_repos::use_public_ppm();
        let dir = tempfile::tempdir().unwrap();
        two_member_workspace(dir.path());
        let solve = proj_read_solve_roots(dir.path()).unwrap();
        let names: Vec<&str> = solve.roots.iter().map(|r| r.name.as_str()).collect();
        // The workspace root is a member of its own workspace.
        assert_eq!(names, vec!["ws", "a", "b"]);
        assert_eq!(
            solve.members,
            vec![
                dir.path().to_path_buf(),
                dir.path().join("packages/a"),
                dir.path().join("packages/b"),
            ]
        );
    }

    #[test]
    fn a_plain_project_has_one_synthetic_solve_root() {
        crate::proj_repos::use_public_ppm();
        let dir = tempfile::tempdir().unwrap();
        write_manifest(dir.path(), &Rproj::minimal("mypkg"));
        let solve = proj_read_solve_roots(dir.path()).unwrap();
        assert_eq!(solve.roots.len(), 1);
        assert_eq!(solve.roots[0].name, PROJECT_ROOT_PKG);
        // `Rproj::minimal` marks the project `type = "project"`, not a
        // package, so there is nothing for another dependency to resolve to.
        assert!(solve.self_alias.is_none());
    }

    /// A [`SolveRoot`] fixture for [`project_lock_package`]/
    /// [`project_entry_fresh`] tests: same shape `self_alias` is built with in
    /// [`proj_read_solve_roots`].
    fn self_alias(name: &str, version: &str, deps: &[&str]) -> SolveRoot {
        SolveRoot {
            name: name.to_string(),
            version: RPackageVersion::from_str(version).unwrap(),
            deps: PackageDependencies {
                dependencies: deps
                    .iter()
                    .map(|d| {
                        let mut dep = direct_dep(d, "*");
                        dep.types = vec![RDepType::Imports];
                        dep
                    })
                    .collect(),
            },
        }
    }

    #[test]
    fn project_lock_package_records_name_version_path_and_sha() {
        let alias = self_alias("mypkg", "1.2.0", &["cli", "rlang"]);
        let root = Path::new("/tmp/mypkg");
        let pkg = project_lock_package(&alias, root, Some("abc123"));

        assert_eq!(pkg.package, "mypkg");
        assert_eq!(pkg.version, "1.2.0");
        assert!(pkg.is_project);
        assert_eq!(names(std::slice::from_ref(&pkg)), vec!["mypkg"]);
        assert_eq!(
            pkg.dependencies.iter().collect::<HashSet<_>>(),
            HashSet::from([&"cli".to_string(), &"rlang".to_string()])
        );
        assert_eq!(pkg.groups, vec!["main".to_string()]);
        assert!(pkg.extra_groups.is_empty());
        assert_eq!(pkg.sources, project_sources(root));
        #[cfg(unix)]
        assert_eq!(pkg.sources, vec!["file:///tmp/mypkg/".to_string()]);
        assert!(pkg.target.is_empty());
        assert_eq!(
            pkg.metadata.get(REMOTE_TYPE_FIELD),
            Some(&"local".to_string())
        );
        assert_eq!(
            pkg.metadata.get(crate::install::REMOTE_URL_FIELD),
            Some(&root.display().to_string())
        );
        assert_eq!(
            pkg.metadata.get(crate::install::REMOTE_SHA_FIELD),
            Some(&"abc123".to_string())
        );
    }

    #[test]
    fn project_lock_package_drops_r_and_base_packages_from_dependencies() {
        let alias = self_alias("mypkg", "1.0.0", &["R", "methods", "cli"]);
        let pkg = project_lock_package(&alias, Path::new("/tmp/mypkg"), None);
        assert_eq!(pkg.dependencies, vec!["cli".to_string()]);
        assert!(!pkg.metadata.contains_key(crate::install::REMOTE_SHA_FIELD));
    }

    #[test]
    fn project_entry_fresh_with_no_self_alias_always_passes() {
        let t = target("4.6.1", "testos");
        assert!(project_entry_fresh(&t, None, Path::new("/tmp/mypkg"), None));
    }

    #[test]
    fn project_entry_fresh_requires_a_project_entry_to_exist() {
        let alias = self_alias("mypkg", "1.0.0", &[]);
        let t = target("4.6.1", "testos");
        assert!(!project_entry_fresh(
            &t,
            Some(&alias),
            Path::new("/tmp/mypkg"),
            Some(&"abc".to_string())
        ));
    }

    #[test]
    fn project_entry_fresh_detects_a_changed_digest() {
        let alias = self_alias("mypkg", "1.0.0", &[]);
        let mut t = target("4.6.1", "testos");
        t.packages = vec![project_lock_package(
            &alias,
            Path::new("/tmp/mypkg"),
            Some("old-sha"),
        )];
        assert!(!project_entry_fresh(
            &t,
            Some(&alias),
            Path::new("/tmp/mypkg"),
            Some(&"new-sha".to_string())
        ));
        assert!(project_entry_fresh(
            &t,
            Some(&alias),
            Path::new("/tmp/mypkg"),
            Some(&"old-sha".to_string())
        ));
    }

    #[test]
    fn project_entry_fresh_requires_the_file_url_source() {
        let alias = self_alias("mypkg", "1.0.0", &[]);
        // Must be absolute on every platform (`/tmp/mypkg` is not, on
        // Windows), otherwise there is no `file://` URL to compare.
        let root_buf = std::env::temp_dir().join("mypkg");
        let root = root_buf.as_path();
        let mut t = target("4.6.1", "testos");
        t.packages = vec![project_lock_package(&alias, root, Some("sha"))];
        assert!(!t.packages[0].sources.is_empty());
        let sha = "sha".to_string();
        assert!(project_entry_fresh(&t, Some(&alias), root, Some(&sha)));
        // A lock written before `sources` was recorded.
        t.packages[0].sources.clear();
        assert!(!project_entry_fresh(&t, Some(&alias), root, Some(&sha)));
    }

    #[test]
    fn project_entry_fresh_detects_a_version_bump() {
        let alias = self_alias("mypkg", "1.0.0", &[]);
        let mut t = target("4.6.1", "testos");
        t.packages = vec![project_lock_package(
            &alias,
            Path::new("/tmp/mypkg"),
            Some("sha"),
        )];
        let bumped = self_alias("mypkg", "2.0.0", &[]);
        assert!(!project_entry_fresh(
            &t,
            Some(&bumped),
            Path::new("/tmp/mypkg"),
            Some(&"sha".to_string())
        ));
    }

    #[test]
    fn local_paths_are_relative_in_the_lock_file_only() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("proj");
        let near = base.join("near");
        let far = base.join("far");
        for d in [&root, &near, &far, &root.join("sub")] {
            fs::create_dir_all(d).unwrap();
        }
        let local = |name: &str, path: &Path| {
            let mut pkg = locked_in(name, &["main"], &[]);
            pkg.metadata
                .insert(REMOTE_TYPE_FIELD.to_string(), "local".to_string());
            pkg.metadata.insert(
                crate::install::REMOTE_URL_FIELD.to_string(),
                path.display().to_string(),
            );
            pkg.sources = vec![LockSource::Local {
                path: path.display().to_string(),
            }
            .to_string()];
            pkg
        };
        let alias = self_alias("mypkg", "1.0.0", &[]);
        let mut t = target("4.6.1", "testos");
        t.packages = vec![
            project_lock_package(&alias, &root, None),
            local("near", &near),
            local("sub", &root.join("sub")),
            local("far", &far),
            locked_in("cli", &["main"], &[]),
        ];
        let mut lock = RprojLock {
            version: RPROJ_LOCK_VERSION,
            tool: Default::default(),
            targets: vec![t],
        };
        let before = lock.to_toml().unwrap();

        // `far` is an absolute `path` in the manifest, the others relative.
        let relative = HashSet::from(["near".to_string(), "sub".to_string()]);
        relative_local_paths(&mut lock, &root, &relative);
        let url = |i: usize, lock: &RprojLock| {
            let pkg = &lock.targets[0].packages[i];
            (
                pkg.sources.clone(),
                pkg.metadata
                    .get(crate::install::REMOTE_URL_FIELD)
                    .cloned()
                    .unwrap_or_default(),
            )
        };
        assert_eq!(url(0, &lock), (vec![".".to_string()], ".".to_string()));
        assert_eq!(
            url(1, &lock),
            (vec!["../near".to_string()], "../near".to_string())
        );
        assert_eq!(
            url(2, &lock),
            (vec!["./sub".to_string()], "./sub".to_string())
        );
        assert_eq!(url(3, &lock).1, far.display().to_string());

        // Reading it back gives the same absolute paths as before.
        let mut read = RprojLock::parse(&lock.to_toml().unwrap()).unwrap();
        absolute_local_paths(&mut read, &root);
        assert_eq!(read.to_toml().unwrap(), before);
    }

    #[test]
    fn sync_wanted_packages_no_install_project_drops_the_project_package() {
        let mut project = locked_in("mypkg", &["main"], &[]);
        project.is_project = true;
        let packages = vec![locked_in("cli", &["main"], &[]), project];
        let opts = ProjSyncOptions {
            install_project: false,
            ..sync_opts()
        };
        assert_eq!(names(&sync_wanted_packages(&packages, &opts)), vec!["cli"]);
    }

    #[test]
    fn sync_wanted_packages_no_install_project_keeps_it_if_still_a_dependency() {
        let mut project = locked_in("mypkg", &["main"], &[]);
        project.is_project = true;
        let mut dependent = locked_in("otherpkg", &["main"], &[]);
        dependent.dependencies = vec!["mypkg".to_string()];
        let packages = vec![dependent, project];
        let opts = ProjSyncOptions {
            install_project: false,
            ..sync_opts()
        };
        assert_eq!(
            names(&sync_wanted_packages(&packages, &opts)),
            vec!["mypkg", "otherpkg"]
        );
    }

    #[test]
    fn sync_wanted_packages_no_install_project_keeps_it_for_a_dev_dependency() {
        let mut project = locked_in("mypkg", &["main"], &[]);
        project.is_project = true;
        let mut dependent = locked_in("otherpkg", &["dev"], &[]);
        dependent.dependencies = vec!["mypkg".to_string()];
        let packages = vec![dependent, project];
        let opts = ProjSyncOptions {
            install_project: false,
            ..sync_opts()
        };
        assert_eq!(
            names(&sync_wanted_packages(&packages, &opts)),
            vec!["mypkg", "otherpkg"]
        );
        // With `--no-dev` the dev dependency is not wanted, so neither is
        // the project package.
        let opts = ProjSyncOptions {
            install_project: false,
            dev: false,
            ..sync_opts()
        };
        assert!(names(&sync_wanted_packages(&packages, &opts)).is_empty());
    }

    #[test]
    fn a_plain_package_project_gets_a_self_alias() {
        crate::proj_repos::use_public_ppm();
        let dir = tempfile::tempdir().unwrap();
        let mut manifest = Rproj::minimal("rlang");
        manifest.project.type_ = Some("package".to_string());
        manifest.project.version = "1.0.1".to_string();
        write_manifest(dir.path(), &manifest);
        let solve = proj_read_solve_roots(dir.path()).unwrap();
        let alias = solve
            .self_alias
            .expect("package project should get a self-alias root");
        assert_eq!(alias.name, "rlang");
        assert_eq!(alias.version, RPackageVersion::from_str("1.0.1").unwrap());
    }

    #[test]
    fn a_workspace_has_no_self_alias() {
        crate::proj_repos::use_public_ppm();
        let dir = tempfile::tempdir().unwrap();
        two_member_workspace(dir.path());
        let solve = proj_read_solve_roots(dir.path()).unwrap();
        assert!(solve.self_alias.is_none());
    }

    #[test]
    fn two_members_of_one_name_are_an_error() {
        let dir = tempfile::tempdir().unwrap();
        two_member_workspace(dir.path());
        let mut clash = Rproj::minimal("a");
        clash.project.version = "9.9.9".to_string();
        write_manifest(&dir.path().join("packages/also-a"), &clash);
        let err = proj_read_solve_roots(dir.path()).unwrap_err().to_string();
        assert!(err.contains("Two workspace members"), "{}", err);
        assert!(err.contains("packages"), "{}", err);
        assert!(err.contains("also-a"), "{}", err);
    }

    #[test]
    fn a_member_cannot_be_called_r_or_a_base_package() {
        let dir = tempfile::tempdir().unwrap();
        two_member_workspace(dir.path());
        write_manifest(&dir.path().join("packages/stats"), &Rproj::minimal("stats"));
        let err = proj_read_solve_roots(dir.path()).unwrap_err().to_string();
        assert!(err.contains("stats"), "{}", err);
    }

    #[test]
    fn the_merged_r_requirement_intersects_the_members() {
        crate::proj_repos::use_public_ppm();
        let dir = tempfile::tempdir().unwrap();
        two_member_workspace(dir.path());
        let mut b = Rproj::minimal("b");
        b.dependencies.insert("R".to_string(), dep(">= 4.4, < 4.6"));
        write_manifest(&dir.path().join("packages/b"), &b);

        let solve = proj_read_solve_roots(dir.path()).unwrap();
        let r = solve
            .merged
            .dependencies
            .iter()
            .find(|d| d.name == "R")
            .unwrap();
        // `>= 4.1` from the other members and `>= 4.4, < 4.6` from `b`: the
        // solve has to satisfy all of them at once.
        assert!(r.satisfies("4.5.0").unwrap());
        assert!(!r.satisfies("4.6.1").unwrap());
        assert!(!r.satisfies("4.3.0").unwrap());
    }

    #[test]
    fn compute_package_groups_unions_every_members_direct_deps() {
        crate::proj_repos::use_public_ppm();
        let dir = tempfile::tempdir().unwrap();
        two_member_workspace(dir.path());

        // `b` is a member, so it is not a lockfile entry: the walk has to get
        // to `glue` from `b`'s own manifest, not by following `a` -> `b`.
        let packages = vec![locked("cli", &[]), locked("glue", &[])];
        let solve = proj_read_solve_roots(dir.path()).unwrap();
        let groups = compute_package_groups(&solve.group_roots, &packages);
        assert_eq!(groups.get("cli").unwrap(), &vec!["main".to_string()]);
        assert_eq!(groups.get("glue").unwrap(), &vec!["main".to_string()]);
    }

    #[test]
    fn a_local_directory_gets_a_stat_digest() {
        let dir = tempfile::tempdir().unwrap();
        let pkg_dir = dir.path().join("mypkg");
        std::fs::create_dir(&pkg_dir).unwrap();
        std::fs::write(
            pkg_dir.join("DESCRIPTION"),
            "Package: mypkg\nVersion: 1.0.0\n",
        )
        .unwrap();

        let (_pkg, source, _remotes) = read_local_package(&pkg_dir).unwrap();
        assert_ne!(source.sha, "");
        assert_eq!(
            source.sha,
            compute_dir_stat_digest(&pkg_dir, false).unwrap()
        );
    }

    #[test]
    fn an_unchanged_directory_has_a_stable_digest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("DESCRIPTION"), "Package: mypkg\n").unwrap();
        std::fs::create_dir(dir.path().join("R")).unwrap();
        std::fs::write(dir.path().join("R/foo.R"), "foo <- function() 1\n").unwrap();

        let first = compute_dir_stat_digest(dir.path(), false).unwrap();
        let second = compute_dir_stat_digest(dir.path(), false).unwrap();
        assert_eq!(first, second);
    }

    #[test]
    fn touching_a_files_mtime_changes_the_digest() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("DESCRIPTION");
        std::fs::write(&file, "Package: mypkg\n").unwrap();
        let before = compute_dir_stat_digest(dir.path(), false).unwrap();

        let newer = std::time::SystemTime::now() + std::time::Duration::from_secs(3600);
        crate::utils::set_file_mtime(&file, newer).unwrap();

        let after = compute_dir_stat_digest(dir.path(), false).unwrap();
        assert_ne!(before, after);
    }

    #[test]
    fn adding_or_removing_a_file_changes_the_digest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("DESCRIPTION"), "Package: mypkg\n").unwrap();
        let before = compute_dir_stat_digest(dir.path(), false).unwrap();

        let extra = dir.path().join("NEWS.md");
        std::fs::write(&extra, "# mypkg 1.0.0\n").unwrap();
        let with_extra = compute_dir_stat_digest(dir.path(), false).unwrap();
        assert_ne!(before, with_extra);

        std::fs::remove_file(&extra).unwrap();
        let after_removal = compute_dir_stat_digest(dir.path(), false).unwrap();
        assert_eq!(before, after_removal);
    }

    #[test]
    fn rbuildignore_excludes_matching_files_from_the_digest() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("DESCRIPTION"), "Package: mypkg\n").unwrap();
        std::fs::write(dir.path().join(".Rbuildignore"), "^ignored\\.txt$\n").unwrap();
        std::fs::write(dir.path().join("ignored.txt"), "v1").unwrap();

        let before = compute_dir_stat_digest(dir.path(), false).unwrap();
        std::fs::write(dir.path().join("ignored.txt"), "a very different value").unwrap();
        let after = compute_dir_stat_digest(dir.path(), false).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn dot_git_changes_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("DESCRIPTION"), "Package: mypkg\n").unwrap();
        let before = compute_dir_stat_digest(dir.path(), false).unwrap();

        let git_dir = dir.path().join(".git");
        std::fs::create_dir(&git_dir).unwrap();
        std::fs::write(git_dir.join("HEAD"), "ref: refs/heads/main\n").unwrap();

        let after = compute_dir_stat_digest(dir.path(), false).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn rvenv_and_the_lock_file_are_ignored_at_the_root() {
        // Both are rig's own output, rewritten by every `rig proj lock`/
        // `sync` -- hashing either would make a package project's own digest
        // (see `ProjectSolve::self_alias`) change just from having run.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("DESCRIPTION"), "Package: mypkg\n").unwrap();
        let before = compute_dir_stat_digest(dir.path(), false).unwrap();

        std::fs::write(dir.path().join(RPROJ_LOCK_FILE), "version = 1\n").unwrap();
        let rvenv_dir = dir.path().join(RVENV_DIR);
        std::fs::create_dir(&rvenv_dir).unwrap();
        std::fs::write(rvenv_dir.join("rvenv.cfg"), "r_version = \"4.5.0\"\n").unwrap();

        let after = compute_dir_stat_digest(dir.path(), false).unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn skip_description_ignores_the_root_description_only_when_asked() {
        // `rig proj sync` rewrites the project's own `DESCRIPTION` from
        // `rproj.toml` on every sync (`write_description_to`), so hashing it
        // for the project's own `is_project` entry would make `rig proj
        // lock` see a "changed" project after every sync that touched
        // nothing else. An ordinary `path` dependency's `DESCRIPTION`, in
        // contrast, is real content and must still be hashed.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("DESCRIPTION"), "Package: mypkg\n").unwrap();
        let before_skip = compute_dir_stat_digest(dir.path(), true).unwrap();
        let before_hash = compute_dir_stat_digest(dir.path(), false).unwrap();

        std::fs::write(
            dir.path().join("DESCRIPTION"),
            "Package: mypkg\nImports: cli\n",
        )
        .unwrap();

        let after_skip = compute_dir_stat_digest(dir.path(), true).unwrap();
        let after_hash = compute_dir_stat_digest(dir.path(), false).unwrap();
        assert_eq!(before_skip, after_skip);
        assert_ne!(before_hash, after_hash);
    }

    #[test]
    fn a_local_file_is_hashed() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("mypkg_1.0.0.tar.gz");
        {
            let file = std::fs::File::create(&archive).unwrap();
            let enc = flate2::write::GzEncoder::new(file, flate2::Compression::default());
            let mut ar = tar::Builder::new(enc);
            let contents: &[u8] = b"Package: mypkg\nVersion: 1.0.0\n";
            let mut header = tar::Header::new_gnu();
            header.set_size(contents.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            ar.append_data(&mut header, "mypkg/DESCRIPTION", contents)
                .unwrap();
            ar.finish().unwrap();
        }

        let (_pkg, source, _remotes) = read_local_package(&archive).unwrap();
        assert_eq!(
            source.sha,
            crate::utils::calculate_file_hash(&archive).unwrap()
        );
        assert_ne!(source.sha, "");
    }
}
