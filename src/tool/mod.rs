//! `rig tool`: install and run command line tools, like `uv tool`.
//!
//! Two kinds of tools: external tools (`bin:` prefix, see [`bin`]) and the
//! commands of R packages (no prefix, see [`rpkg`]). The registry also
//! defines groups of external tools (`@` prefix, e.g. `@check`), for
//! installing, upgrading and uninstalling several tools at once. One
//! version of a tool is installed in the tool directory and linked into the
//! binary directory. Every version of an external tool that rig downloads
//! stays in the cache, unpacked, so switching versions and `rig tool run
//! tool@version` are fast and work offline. `rig tool run` keeps the
//! environments of R package tools in the cache, too.
//!
//! In admin mode the tools are installed system-wide, see
//! `crate::utils::get_tool_dir()`, and the links go next to R's quick
//! links. rig downloads them as the user, into the user's cache, then
//! re-runs itself with `sudo` (or gsudo) to copy them into place, see
//! [`AdminPlan`]. R package tools are built the same way: the user's rig
//! builds the tool's environment in a staging directory in the user's cache,
//! for the tool's final place, and the elevated rig copies it there.

use std::collections::HashSet;
use std::error::Error;
use std::path::{Path, PathBuf};

use clap::ArgMatches;

use crate::output::OUTPUT;

mod bin;
mod links;
mod rpkg;
mod rtools;
mod run;
pub mod spec;
mod store;

use crate::utils::Mode;
use bin::Registry;
use links::LinkOwner;
use spec::{Backend, ToolArg, ToolSpec, VersionReq, GROUP_PREFIX};
use store::{CacheEntry, Entrypoint, Receipt};

/// The environment variable that passes an [`AdminPlan`] to the elevated
/// rig.
const PLAN_ENV: &str = "RIG_TOOL_PLAN";

/// The tools to install in admin mode, from the user's cache. The rig
/// process of the user resolves and downloads them, and the elevated rig
/// only copies them into place, without the network, and without writing
/// to the user's cache.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct AdminPlan {
    items: Vec<PlanItem>,
}

#[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum PlanItem {
    /// An external tool.
    Bin {
        /// The unpacked tool in the cache.
        cache_dir: PathBuf,
        requirement: String,
        force: bool,
    },
    /// An R package tool.
    R {
        /// The built tool, with its receipt, in the staging directory of
        /// the user's cache, see `store::staging_dir()`.
        staged_dir: PathBuf,
        force: bool,
        /// For an upgrade, the version before it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        upgrade_from: Option<String>,
    },
}

/// Whether this rig must collect an [`AdminPlan`] and hand it to an elevated
/// rig, instead of installing the tools itself.
fn needs_admin_plan() -> Result<bool, Box<dyn Error>> {
    Ok(crate::utils::get_mode()? == Mode::Admin && !crate::escalate::is_elevated_now())
}

/// Re-run rig elevated, to carry out `plan`. Does not return if the
/// elevated rig succeeds.
fn escalate_plan(plan: &AdminPlan, task: &str) -> Result<(), Box<dyn Error>> {
    std::env::set_var(PLAN_ENV, serde_json::to_string(plan)?);
    crate::escalate::escalate(task)?;
    // Only here if escalate() did not re-run rig, i.e. we are elevated
    // after all: then do the work here.
    apply_admin_plan()?;
    Ok(())
}

/// In the elevated rig: install the tools of the plan the user's rig made,
/// if there is one. Returns whether there was a plan.
fn apply_admin_plan() -> Result<bool, Box<dyn Error>> {
    if crate::utils::get_mode()? != Mode::Admin || !crate::escalate::is_elevated_now() {
        return Ok(false);
    }
    let Some(text) = std::env::var_os(PLAN_ENV) else {
        return Ok(false);
    };
    std::env::remove_var(PLAN_ENV);
    let plan: AdminPlan = serde_json::from_str(&text.to_string_lossy())
        .map_err(|err| format!("Invalid {}: {}", PLAN_ENV, err))?;
    for item in &plan.items {
        match item {
            PlanItem::Bin {
                cache_dir,
                requirement,
                force,
            } => {
                let receipt = Receipt::read(&store::cache_receipt_path(cache_dir))?;
                let entry = CacheEntry {
                    dir: cache_dir.clone(),
                    receipt,
                };
                let backend = entry.receipt.tool.backend().ok_or_else(|| {
                    format!("Unknown tool backend `{}`", entry.receipt.tool.backend)
                })?;
                let installed = store::read_installed(backend, &entry.receipt.tool.name)?;
                install_entry(&entry, requirement, installed.as_ref(), *force)?;
            }
            PlanItem::R {
                staged_dir,
                force,
                upgrade_from,
            } => install_staged_r(staged_dir, *force, upgrade_from.as_deref())?,
        }
    }
    Ok(true)
}

/// In the elevated rig: copy the R package tool that the user's rig built in
/// `staged`, into its place, and link its commands. The copies belong to
/// the elevated user, see `store::copy_tree()`.
fn install_staged_r(
    staged: &Path,
    force: bool,
    upgrade_from: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    let mut receipt = Receipt::read(&staged.join(store::RECEIPT_FILE))?;
    if receipt.tool.backend() != Some(Backend::R) {
        bail!("{} is not an R package tool", staged.display());
    }
    let install_dir = store::tool_install_dir(Backend::R, &receipt.tool.name)?;
    let installed = store::read_installed(Backend::R, &receipt.tool.name)?;
    // Check again, the links might have changed since the user's rig did.
    let remove = check_links(&mut receipt.tool.entrypoints, &install_dir, force)?;
    if let Some(parent) = install_dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = store::temp_sibling(&install_dir, "new");
    let copied =
        store::copy_tree(staged, &tmp).and_then(|_| receipt.write(&tmp.join(store::RECEIPT_FILE)));
    if let Err(err) = copied {
        remove_failed(&tmp);
        bail!("Cannot install {}: {}", receipt.tool.name, err);
    }
    swap_in_r(&tmp, &receipt, installed, &remove)?;
    report_r(&receipt, upgrade_from);
    // The user's rig cannot do this, it does not run again.
    if let Err(err) = std::fs::remove_dir_all(staged) {
        log::debug!("Cannot remove {}: {}", staged.display(), err);
    }
    Ok(())
}

/// Put the R package tool `new`, with `receipt`, in place of the
/// `installed` one, if any, and update the links. `remove`: see
/// [`check_links`].
fn swap_in_r(
    new: &Path,
    receipt: &Receipt,
    mut installed: Option<Receipt>,
    remove: &[PathBuf],
) -> Result<(), Box<dyn Error>> {
    let install_dir = store::tool_install_dir(Backend::R, &receipt.tool.name)?;
    // A tool installed under another case of its name, e.g. `rapp` before
    // the real name was known.
    if let Some(rc) = &installed {
        if rc.tool.name != receipt.tool.name {
            uninstall_one(Backend::R, &rc.tool.name)?;
            installed = None;
        }
    }
    store::replace_dir(new, &install_dir)?;
    update_links(
        installed.as_ref(),
        &receipt.tool.entrypoints,
        &install_dir,
        remove,
    )
}

/// Say that the R package tool of `receipt` was installed, or upgraded
/// from the version `upgrade_from`.
fn report_r(receipt: &Receipt, upgrade_from: Option<&str>) {
    let t = &receipt.tool;
    match upgrade_from {
        None => {
            let names: Vec<&str> = t.entrypoints.iter().map(|e| e.name.as_str()).collect();
            OUTPUT.success(&format!(
                "Installed {} {} for R {} (commands: {})",
                t.name,
                t.version,
                t.r_version,
                names.join(", ")
            ));
        }
        Some(old) if old == t.version => {
            OUTPUT.success(&format!(
                "Upgraded the dependencies of {} {}",
                t.name, t.version
            ));
        }
        Some(old) => {
            OUTPUT.success(&format!("Upgraded {} {} -> {}", t.name, old, t.version));
        }
    }
}

pub fn sc_tool(args: &ArgMatches, _mainargs: &ArgMatches) -> Result<i32, Box<dyn Error>> {
    match args.subcommand() {
        Some(("install", s)) => sc_tool_install(s),
        Some(("uninstall", s)) => sc_tool_uninstall(s),
        Some(("upgrade", s)) => sc_tool_upgrade(s),
        Some(("list", s)) => sc_tool_list(s),
        Some(("run", s)) => sc_tool_run(s),
        Some(("dir", s)) => sc_tool_dir(s),
        Some(("update-shell", _)) => sc_tool_update_shell(),
        _ => Ok(0),
    }
}

fn binary_dir() -> Result<PathBuf, Box<dyn Error>> {
    Ok(PathBuf::from(crate::utils::get_binary_dir()?))
}

fn strings(args: &ArgMatches, id: &str) -> Vec<String> {
    args.get_many::<String>(id)
        .map(|v| v.cloned().collect())
        .unwrap_or_default()
}

/// A tool to work on, and the group it comes from, if it was not named
/// on its own.
struct Target {
    spec: ToolSpec,
    group: Option<String>,
}

/// The tools of the arguments, with the groups expanded to their tools.
/// Each tool is there once: a tool named on its own wins over the same
/// tool of a group, otherwise the first one wins.
fn expand_args(args: &[String], registry: &Registry) -> Result<Vec<Target>, Box<dyn Error>> {
    let mut out: Vec<Target> = Vec::new();
    let mut add = |target: Target| match out.iter_mut().find(|t| t.spec.id() == target.spec.id()) {
        Some(old) if old.group.is_some() && target.group.is_none() => *old = target,
        Some(_) => {}
        None => out.push(target),
    };
    for arg in args {
        match ToolArg::parse(arg)? {
            ToolArg::Tool(spec) => add(Target { spec, group: None }),
            ToolArg::Group(name) => {
                for spec in registry.group(&name)? {
                    add(Target {
                        spec,
                        group: Some(name.clone()),
                    });
                }
            }
        }
    }
    Ok(out)
}

fn expand_specs(
    args: &ArgMatches,
    id: &str,
    registry: &Registry,
) -> Result<Vec<Target>, Box<dyn Error>> {
    expand_args(&strings(args, id), registry)
}

/// Say so for each group of `targets` that had no installed tools.
fn report_untouched_groups(targets: &[Target], done: &HashSet<String>, what: &str) {
    let mut seen = HashSet::new();
    for group in targets.iter().filter_map(|t| t.group.as_ref()) {
        if !done.contains(group) && seen.insert(group) {
            OUTPUT.info(&format!(
                "No tools of {}{} are installed, nothing to {}",
                GROUP_PREFIX, group, what
            ));
        }
    }
}

/// The version of a tool to use, from the cache if possible. `req` is
/// resolved against the tool's releases, and the newest matching version is
/// downloaded into the cache if it is not there yet. If the releases cannot
/// be checked, e.g. offline, the newest matching cached version is used.
fn ensure_cached(
    registry: &Registry,
    name: &str,
    req: &VersionReq,
    platform: &str,
) -> Result<CacheEntry, Box<dyn Error>> {
    let recipe = registry.get(name)?;
    recipe.check_platform(name, platform)?;
    if let Some(version) = req.exact() {
        if let Some(entry) = store::read_cache_entry(Backend::Bin, name, &version, platform)? {
            log::debug!("Using cached {} {}", name, version);
            return Ok(entry);
        }
    }
    match bin::resolve(recipe, name, req, platform) {
        Ok(resolved) => {
            if let Some(entry) =
                store::read_cache_entry(Backend::Bin, name, &resolved.version, platform)?
            {
                log::debug!("Using cached {} {}", name, resolved.version);
                return Ok(entry);
            }
            bin::fetch(recipe, &resolved, platform)
        }
        Err(err) => {
            let mut cached: Vec<CacheEntry> = store::cached_versions(Backend::Bin, name, platform)?
                .into_iter()
                .filter(|e| req.matches_str(&e.receipt.tool.version))
                .collect();
            cached.sort_by_key(|e| {
                crate::dcf::RPackageVersion::from_str(&e.receipt.tool.version).ok()
            });
            match cached.pop() {
                Some(entry) => {
                    OUTPUT.warn(&format!(
                        "Cannot check for new versions of {}{}: {}",
                        Backend::Bin.prefix(),
                        name,
                        err
                    ));
                    OUTPUT.info(&format!(
                        "Using version {} from the cache",
                        entry.receipt.tool.version
                    ));
                    Ok(entry)
                }
                None => Err(err),
            }
        }
    }
}

fn requirement_text(req: &VersionReq) -> String {
    match req {
        VersionReq::Constraints { text, .. } => text.clone(),
        _ => String::new(),
    }
}

fn requirement_of(receipt: &Receipt) -> Result<VersionReq, Box<dyn Error>> {
    if receipt.tool.requirement.is_empty() {
        Ok(VersionReq::Any)
    } else {
        VersionReq::parse(&receipt.tool.requirement)
    }
}

/// Check that the commands `entrypoints` of the tool in `install_dir` can be
/// linked into the binary directory, and fill in their `install_path`s.
/// Nothing changes if one is in the way, unless `force`. Returns the
/// launchers of `Rapp::install_pkg_cli_apps()` to remove first, with
/// `force`: on Windows those are `.bat` files, which rig's `.exe` links
/// would hide on the `PATH`.
fn check_links(
    entrypoints: &mut [Entrypoint],
    install_dir: &Path,
    force: bool,
) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let tool_dir = crate::utils::get_tool_dir()?;
    let bin_dir = binary_dir()?;
    let mut remove = vec![];
    let rapp_clash = |path: &Path, pkg: &str| {
        format!(
            "{} was made by `Rapp::install_pkg_cli_apps()` for the package {}. \
             Use `--force` to replace it.",
            path.display(),
            pkg
        )
    };
    for ep in entrypoints.iter_mut() {
        links::check_name(&ep.name)?;
        let link = links::link_path(&bin_dir, &ep.name);
        match links::owner(&link, &tool_dir) {
            LinkOwner::Missing => {}
            LinkOwner::Tool { dir, .. } if dir == install_dir => {}
            LinkOwner::Tool { dir, .. } => {
                if !force {
                    bail!(
                        "{} belongs to another tool, installed in {}. Use `--force` to replace it.",
                        link.display(),
                        dir.display()
                    );
                }
            }
            LinkOwner::Other => {
                if !force {
                    if let Some(pkg) = links::rapp_launcher_package(&link) {
                        bail!("{}", rapp_clash(&link, &pkg));
                    }
                    bail!(
                        "{} already exists, and rig did not install it. Use `--force` to replace it.",
                        link.display()
                    );
                }
            }
        }
        if cfg!(windows) {
            let bat = links::rapp_bat_path(&bin_dir, &ep.name);
            if let Some(pkg) = links::rapp_launcher_package(&bat) {
                if !force {
                    bail!("{}", rapp_clash(&bat, &pkg));
                }
                remove.push(bat);
            }
        }
        ep.install_path = link.to_string_lossy().to_string();
    }
    Ok(remove)
}

/// Update the links of the tool in `install_dir` after it was installed:
/// remove the links of the commands that the `old` version had and the new
/// one does not have, then create the links of `entrypoints`.
fn update_links(
    old: Option<&Receipt>,
    entrypoints: &[Entrypoint],
    install_dir: &Path,
    remove: &[PathBuf],
) -> Result<(), Box<dyn Error>> {
    let tool_dir = crate::utils::get_tool_dir()?;
    let bin_dir = binary_dir()?;
    if let Some(old) = old {
        for ep in &old.tool.entrypoints {
            if entrypoints.iter().any(|n| n.name == ep.name) {
                continue;
            }
            let link = links::link_path(&bin_dir, &ep.name);
            if matches!(links::owner(&link, &tool_dir), LinkOwner::Tool { dir, .. } if dir == install_dir)
            {
                links::remove_link(&link)?;
            }
        }
    }
    for path in remove {
        std::fs::remove_file(path)
            .map_err(|err| format!("Cannot remove {}: {}", path.display(), err))?;
    }
    for ep in entrypoints {
        let link = links::link_path(&bin_dir, &ep.name);
        let target = install_dir.join(&ep.path);
        if ep.kind == "exe" || cfg!(unix) {
            links::create_link(&link, &target)?;
        } else {
            links::create_shim_copy(&link, &target)?;
        }
    }
    Ok(())
}

/// Install the cached version `entry`, replacing the installed version, if
/// any, and update the links.
fn install_entry(
    entry: &CacheEntry,
    requirement: &str,
    installed: Option<&Receipt>,
    force: bool,
) -> Result<(), Box<dyn Error>> {
    let tool = &entry.receipt.tool;
    let backend = tool
        .backend()
        .ok_or_else(|| format!("Unknown tool backend `{}`", tool.backend))?;
    let install_dir = store::tool_install_dir(backend, &tool.name)?;

    // Check the links first, so nothing changes if one is in the way.
    let mut entrypoints = tool.entrypoints.clone();
    let remove = check_links(&mut entrypoints, &install_dir, force)?;

    // Put the files in place: a new directory, then swap it in.
    if let Some(parent) = install_dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = store::temp_sibling(&install_dir, "new");
    let receipt = Receipt {
        tool: store::ReceiptTool {
            requirement: requirement.to_string(),
            entrypoints: entrypoints.clone(),
            installed_at: store::now(),
            rig_version: env!("CARGO_PKG_VERSION").to_string(),
            ..tool.clone()
        },
    };
    // In admin mode the tool is shared by all users, so it gets its own
    // copy of the files, not links to the cache of one user.
    let copied = if crate::utils::get_mode()? == Mode::Admin {
        store::copy_tree(&entry.dir, &tmp)
    } else {
        crate::install::link_package_tree(&entry.dir, &tmp)
    };
    let staged = copied.and_then(|_| receipt.write(&tmp.join(store::RECEIPT_FILE)));
    if let Err(err) = staged {
        let _ = std::fs::remove_dir_all(&tmp);
        bail!("Cannot install {}: {}", tool.id(), err);
    }
    store::replace_dir(&tmp, &install_dir)?;
    update_links(installed, &entrypoints, &install_dir, &remove)?;

    let names: Vec<&str> = entrypoints.iter().map(|e| e.name.as_str()).collect();
    OUTPUT.success(&format!(
        "Installed {} {} (commands: {})",
        tool.id(),
        tool.version,
        names.join(", ")
    ));
    Ok(())
}

/// Put the binary directory on the PATH. Only in user mode: R's quick links
/// are already on the PATH in admin mode.
fn check_path() -> Result<(), Box<dyn Error>> {
    if crate::utils::get_mode()? == Mode::Admin {
        return Ok(());
    }
    #[cfg(unix)]
    crate::utils::check_local_bin_path()?;
    #[cfg(windows)]
    if !crate::utils::skip_path_setup() {
        crate::windows::add_user_bin_to_path()?;
    }
    Ok(())
}

/// The options of R package tools, from the command line.
struct ROptions {
    from: Option<String>,
    with: Vec<String>,
    r_version: Option<String>,
    exclude_newer: Option<String>,
    /// `--startup-files` or `--no-startup-files`, `None` for neither.
    startup_files: Option<bool>,
}

impl ROptions {
    fn from_args(args: &ArgMatches) -> Result<ROptions, Box<dyn Error>> {
        let opt = |id: &str| {
            args.try_get_one::<String>(id)
                .ok()
                .flatten()
                .cloned()
                .filter(|s| !s.is_empty())
        };
        let exclude_newer = opt("exclude-newer");
        if let Some(value) = &exclude_newer {
            value.parse::<crate::exclude_newer::ExcludeNewerSpec>()?;
        }
        let flag = |id: &str| args.try_get_one::<bool>(id).ok().flatten() == Some(&true);
        let startup_files = if flag("startup-files") {
            Some(true)
        } else if flag("no-startup-files") {
            Some(false)
        } else {
            None
        };
        Ok(ROptions {
            from: opt("from"),
            with: args
                .try_get_many::<String>("with")
                .ok()
                .flatten()
                .map(|v| v.cloned().collect())
                .unwrap_or_default(),
            r_version: opt("r-version"),
            exclude_newer,
            startup_files,
        })
    }

    /// Fail if an R package option is given for an external tool.
    fn check_bin(&self, tool: &str) -> Result<(), Box<dyn Error>> {
        if !self.with.is_empty()
            || self.r_version.is_some()
            || self.exclude_newer.is_some()
            || self.startup_files.is_some()
        {
            bail!(
                "`--with`, `--r-version`, `--exclude-newer` and `--startup-files` are \
                 only for R package tools, not for {}",
                tool
            );
        }
        Ok(())
    }
}

/// What an R package tool request means: the environment to build, the
/// version requirement, and the command, if the request names one.
struct RRequest {
    spec: rpkg::EnvSpec,
    req: VersionReq,
}

/// Build the request for the R package `tool` (a `ToolSpec` without a
/// prefix), or for `opts.from`, if given. Anything not given on the command
/// line comes from the `installed` tool, if `keep` is set: the `--from`
/// reference, if the request has no version, the `--with` packages,
/// `--exclude-newer` and `--startup-files`.
fn r_request(
    tool: Option<&ToolSpec>,
    opts: &ROptions,
    installed: Option<&Receipt>,
    keep: bool,
) -> Result<RRequest, Box<dyn Error>> {
    let kept = installed.filter(|_| keep);
    let (pkg, dep, req, requirement, from) = match (&opts.from, tool) {
        (Some(from), _) if rpkg::is_repo_reference(from) => {
            let ts = ToolSpec::parse(from)?;
            if ts.backend != Backend::R {
                bail!("Invalid R package `{}`", from);
            }
            let pkg = rpkg::real_package_name(&ts.name);
            let dep = rpkg::requirement_dep(&ts.req);
            let requirement = requirement_text(&ts.req);
            (pkg, dep, ts.req, requirement, None)
        }
        (Some(from), _) => {
            let (pkg, dep) = rpkg::reference_dep(from)?;
            (pkg, dep, VersionReq::Any, String::new(), Some(from.clone()))
        }
        (None, Some(ts)) => {
            let pkg = rpkg::real_package_name(&ts.name);
            let reference = kept
                .and_then(|rc| rc.tool.source.reference.clone())
                .filter(|r| !r.is_empty() && ts.req == VersionReq::Any);
            match reference {
                Some(reference) => {
                    let (pkg, dep) = rpkg::reference_dep(&reference)?;
                    (pkg, dep, VersionReq::Any, String::new(), Some(reference))
                }
                None => {
                    let dep = rpkg::requirement_dep(&ts.req);
                    let requirement = requirement_text(&ts.req);
                    (pkg, dep, ts.req.clone(), requirement, None)
                }
            }
        }
        (None, None) => bail!("No R package given"),
    };
    let with = if opts.with.is_empty() {
        kept.map(|rc| rc.tool.with.clone()).unwrap_or_default()
    } else {
        opts.with.clone()
    };
    let mut with_deps = vec![];
    for w in &with {
        with_deps.push(rpkg::reference_dep(w)?);
    }
    let exclude_newer = opts.exclude_newer.clone().or_else(|| {
        kept.map(|rc| rc.tool.exclude_newer.clone())
            .filter(|e| !e.is_empty())
    });
    Ok(RRequest {
        spec: rpkg::EnvSpec {
            pkg,
            dep,
            requirement,
            from,
            with,
            with_deps,
            exclude_newer,
            startup_files: opts
                .startup_files
                .or_else(|| kept.map(|rc| rc.tool.startup_files))
                .unwrap_or(false),
        },
        req,
    })
}

/// The `package has no command` error, with the package's commands.
fn no_command_error(pkg: &str, command: &str, names: &[String]) -> Box<dyn Error> {
    let first = names.first().map(String::as_str).unwrap_or("<command>");
    format!(
        "package `{}` has no command `{}`. Its commands: {}.\n\
         Run one with e.g. `rig tool run --from {} {}`.",
        pkg,
        command,
        names.join(", "),
        pkg,
        first
    )
    .into()
}

/// Remove `dir`, quietly, after a failed build.
fn remove_failed(dir: &Path) {
    if let Err(err) = std::fs::remove_dir_all(dir) {
        log::debug!("Cannot remove {}: {}", dir.display(), err);
    }
}

/// The directory to build the R package tool `name` in, for its install
/// directory `install_dir`: next to it, or with an admin `plan`, in the
/// staging directory of the user's cache.
fn r_build_dir(name: &str, install_dir: &Path, plan: bool) -> Result<PathBuf, Box<dyn Error>> {
    if plan {
        return store::staging_dir(Backend::R, name);
    }
    if let Some(parent) = install_dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    Ok(store::temp_sibling(install_dir, "new"))
}

/// Install the R package tool of `request`. `command`: the command that the
/// package must have, with `--from`. With an admin `plan`, the tool is only
/// built, and added to the plan. Returns whether anything changed.
#[allow(clippy::too_many_arguments)]
fn install_r(
    tool: Option<&ToolSpec>,
    command: Option<&str>,
    opts: &ROptions,
    force: bool,
    reinstall: bool,
    args: &ArgMatches,
    plan: Option<&mut AdminPlan>,
) -> Result<bool, Box<dyn Error>> {
    // The installed tool, under the name as given, or the name in --from.
    let lookup = match (&opts.from, tool) {
        (Some(from), _) if rpkg::is_repo_reference(from) => Some(ToolSpec::parse(from)?.name),
        (Some(_), _) => None,
        (None, Some(ts)) => Some(ts.name.clone()),
        (None, None) => None,
    };
    let mut installed = match &lookup {
        Some(name) => store::read_installed(Backend::R, name)?,
        None => None,
    };
    let request = r_request(tool, opts, installed.as_ref(), true)?;
    let spec = &request.spec;
    if installed.is_none() || lookup.as_deref() != Some(spec.pkg.as_str()) {
        installed = store::read_installed(Backend::R, &spec.pkg)?;
    }

    // The R version: --r-version, else the installed tool's, unless
    // --reinstall, else the default R version.
    let pin = match (&opts.r_version, &installed) {
        (Some(rv), _) => rpkg::resolve_r(Some(rv))?,
        (None, Some(rc)) if !reinstall => {
            match rpkg::find_pin(&rc.tool.r_version, &rc.tool.r_arch)? {
                Some(pin) => pin,
                None => rpkg::resolve_r(None)?,
            }
        }
        _ => rpkg::resolve_r(None)?,
    };

    if let Some(rc) = &installed {
        let t = &rc.tool;
        let same = request.req != VersionReq::Latest
            && request.req.matches_str(&t.version)
            && t.source.reference.as_deref().unwrap_or("") == spec.from.as_deref().unwrap_or("")
            && t.with == spec.with
            && t.exclude_newer == spec.exclude_newer.clone().unwrap_or_default()
            && t.startup_files == spec.startup_files
            && t.r_version == pin.version
            && t.r_arch == pin.arch;
        if same && !reinstall {
            if let Some(command) = command {
                if !t.entrypoints.iter().any(|e| e.name == command) {
                    let names: Vec<String> = t.entrypoints.iter().map(|e| e.name.clone()).collect();
                    return Err(no_command_error(&t.name, command, &names));
                }
            }
            OUTPUT.info(&format!(
                "{} {} is already installed (R {})",
                t.name, t.version, t.r_version
            ));
            return Ok(false);
        }
    }

    let install_dir = store::tool_install_dir(Backend::R, &spec.pkg)?;
    // Start from the installed tool's lock file, so only what has to change
    // does, unless the newest versions are wanted.
    let lock = match &installed {
        Some(_) if request.req != VersionReq::Latest => {
            let old_dir =
                store::tool_install_dir(Backend::R, &installed.as_ref().unwrap().tool.name)?;
            std::fs::read(old_dir.join(crate::rvenv::RPROJ_LOCK_FILE)).ok()
        }
        _ => None,
    };
    let tmp = r_build_dir(&spec.pkg, &install_dir, plan.is_some())?;
    OUTPUT.status(&format!(
        "Installing {} for R {}",
        spec.from.as_deref().unwrap_or(&spec.pkg),
        pin.version
    ));
    let build_opts = rpkg::BuildOptions {
        lock,
        upgrade: false,
        stop_if_unchanged: false,
        args,
    };
    let result = (|| -> Result<Staged, Box<dyn Error>> {
        let built = rpkg::build_env(&tmp, &install_dir, spec, &pin, &build_opts)?
            .ok_or("Internal error: no environment")?;
        if let Some(command) = command {
            if !built.commands.iter().any(|c| c.name == command) {
                let names: Vec<String> = built.commands.iter().map(|c| c.name.clone()).collect();
                return Err(no_command_error(&built.receipt.tool.name, command, &names));
            }
        }
        let mut receipt = built.receipt;
        let remove = check_links(&mut receipt.tool.entrypoints, &install_dir, force)?;
        receipt.write(&tmp.join(store::RECEIPT_FILE))?;
        Ok((receipt, remove))
    })();
    let (receipt, remove) = match result {
        Ok(x) => x,
        Err(err) => {
            remove_failed(&tmp);
            return Err(err);
        }
    };
    if let Some(plan) = plan {
        plan.items.push(PlanItem::R {
            staged_dir: tmp,
            force,
            upgrade_from: None,
        });
        return Ok(true);
    }
    swap_in_r(&tmp, &receipt, installed, &remove)?;
    report_r(&receipt, None);
    Ok(true)
}

fn sc_tool_install(args: &ArgMatches) -> Result<i32, Box<dyn Error>> {
    crate::utils::set_skip_path_setup(args.get_flag("without-path"));
    crate::utils::ignore_proj_library_root();
    if apply_admin_plan()? {
        return Ok(0);
    }
    let mut plan = needs_admin_plan()?.then(AdminPlan::default);
    let tools = strings(args, "tools");
    let force = args.get_flag("force");
    let reinstall = args.get_flag("reinstall");
    let opts = ROptions::from_args(args)?;
    if opts.from.is_some() && tools.len() != 1 {
        bail!("Give exactly one command with `--from`");
    }
    let registry = Registry::load()?;
    let platform = store::current_platform();
    let mut changed = false;

    // With --from, the argument is a command of the tool.
    let targets: Vec<(Target, Option<&str>)> = match &opts.from {
        Some(from) if from.starts_with(spec::BIN_PREFIX) => {
            let spec = ToolSpec::parse(from)?;
            vec![(Target { spec, group: None }, Some(tools[0].as_str()))]
        }
        Some(_) => {
            changed |= install_r(
                None,
                Some(&tools[0]),
                &opts,
                force,
                reinstall,
                args,
                plan.as_mut(),
            )?;
            vec![]
        }
        None => expand_args(&tools, &registry)?
            .into_iter()
            .map(|t| (t, None))
            .collect(),
    };

    for (Target { spec, group }, command) in targets {
        if spec.backend == Backend::R {
            changed |= install_r(
                Some(&spec),
                None,
                &opts,
                force,
                reinstall,
                args,
                plan.as_mut(),
            )?;
            continue;
        }
        opts.check_bin(&spec.id())?;
        // A group installs the tools that run here, and skips the others.
        if let Some(group) = &group {
            if let Err(err) = registry
                .get(&spec.name)?
                .check_platform(&spec.name, &platform)
            {
                OUTPUT.warn(&format!(
                    "Skipping {} of {}{}: {}",
                    spec.id(),
                    GROUP_PREFIX,
                    group,
                    err
                ));
                continue;
            }
        }
        let installed = store::read_installed(spec.backend, &spec.name)?;
        if let Some(rc) = &installed {
            if !reinstall
                && spec.req != VersionReq::Latest
                && spec.req.matches_str(&rc.tool.version)
                && command.is_none_or(|c| rc.tool.entrypoints.iter().any(|e| e.name == c))
            {
                OUTPUT.info(&format!(
                    "{} {} is already installed",
                    spec.id(),
                    rc.tool.version
                ));
                continue;
            }
        }
        let entry = ensure_cached(&registry, &spec.name, &spec.req, &platform)?;
        if let Some(command) = command {
            if !entry
                .receipt
                .tool
                .entrypoints
                .iter()
                .any(|e| e.name == command)
            {
                let names: Vec<&str> = entry
                    .receipt
                    .tool
                    .entrypoints
                    .iter()
                    .map(|e| e.name.as_str())
                    .collect();
                bail!(
                    "{} has no command `{}`. Its commands: {}",
                    spec.id(),
                    command,
                    names.join(", ")
                );
            }
        }
        if let Some(rc) = &installed {
            if !reinstall && rc.tool.version == entry.receipt.tool.version {
                OUTPUT.info(&format!(
                    "{} {} is already installed",
                    spec.id(),
                    rc.tool.version
                ));
                continue;
            }
        }
        match &mut plan {
            Some(plan) => {
                let install_dir = store::tool_install_dir(spec.backend, &spec.name)?;
                let mut entrypoints = entry.receipt.tool.entrypoints.clone();
                check_links(&mut entrypoints, &install_dir, force)?;
                plan.items.push(PlanItem::Bin {
                    cache_dir: entry.dir,
                    requirement: requirement_text(&spec.req),
                    force,
                });
            }
            None => install_entry(
                &entry,
                &requirement_text(&spec.req),
                installed.as_ref(),
                force,
            )?,
        }
        changed = true;
    }

    if let Some(plan) = plan {
        if !plan.items.is_empty() {
            escalate_plan(&plan, "installing tools")?;
        }
        return Ok(0);
    }
    if changed {
        check_path()?;
    }
    Ok(0)
}

fn uninstall_one(backend: Backend, name: &str) -> Result<(), Box<dyn Error>> {
    let id = spec::tool_id(backend, name);
    let Some(receipt) = store::read_installed(backend, name)? else {
        bail!("{} is not installed", id);
    };
    let tool_dir = crate::utils::get_tool_dir()?;
    let install_dir = store::tool_install_dir(backend, &receipt.tool.name)?;
    let bin_dir = binary_dir()?;
    for ep in &receipt.tool.entrypoints {
        let link = links::link_path(&bin_dir, &ep.name);
        if matches!(links::owner(&link, &tool_dir), LinkOwner::Tool { dir, .. } if dir == install_dir)
        {
            links::remove_link(&link)?;
        }
    }
    // Move it aside first, so the tool is gone even if some file cannot be
    // deleted right away.
    let old = store::temp_sibling(&install_dir, "old");
    std::fs::rename(&install_dir, &old)
        .map_err(|err| format!("Cannot remove {}: {}", install_dir.display(), err))?;
    if let Err(err) = std::fs::remove_dir_all(&old) {
        OUTPUT.warn(&format!("Cannot remove {}: {}", old.display(), err));
    }
    OUTPUT.success(&format!(
        "Uninstalled {} {}",
        receipt.tool.id(),
        receipt.tool.version
    ));
    Ok(())
}

fn sc_tool_uninstall(args: &ArgMatches) -> Result<i32, Box<dyn Error>> {
    if crate::utils::get_mode()? == Mode::Admin {
        crate::escalate::escalate("uninstalling tools")?;
    }
    if args.get_flag("all") {
        let tools = store::installed_tools()?;
        if tools.is_empty() {
            OUTPUT.info("No tools installed");
        }
        for (_, rc) in tools {
            if let Some(backend) = rc.tool.backend() {
                uninstall_one(backend, &rc.tool.name)?;
            }
        }
        return Ok(0);
    }
    let registry = Registry::load()?;
    let targets = expand_specs(args, "tools", &registry)?;
    if let Some(t) = targets.iter().find(|t| t.spec.req != VersionReq::Any) {
        bail!("Give the tool without a version: `{}`", t.spec.id());
    }
    let mut done = HashSet::new();
    for Target { spec, group } in &targets {
        if let Some(group) = group {
            if store::read_installed(spec.backend, &spec.name)?.is_none() {
                continue;
            }
            done.insert(group.clone());
        }
        uninstall_one(spec.backend, &spec.name)?;
    }
    report_untouched_groups(&targets, &done, "uninstall");
    Ok(0)
}

/// A built tool, ready to swap in: its receipt and the Rapp launchers to
/// remove first, see [`check_links`].
type Staged = (Receipt, Vec<PathBuf>);

/// Upgrade the R package tool of the receipt `rc`. With an admin `plan`,
/// the new version is only built, and added to the plan. Returns whether it
/// changed.
fn upgrade_r(
    rc: &Receipt,
    args: &ArgMatches,
    plan: Option<&mut AdminPlan>,
) -> Result<bool, Box<dyn Error>> {
    let t = &rc.tool;
    let Some(pin) = rpkg::find_pin(&t.r_version, &t.r_arch)? else {
        bail!(
            "R {} of tool {} is not installed, run `rig tool install --reinstall {}` \
             to use another R version",
            t.r_version,
            t.name,
            t.name
        );
    };
    let tool = ToolSpec {
        backend: Backend::R,
        name: t.name.clone(),
        req: requirement_of(rc)?,
    };
    let opts = ROptions {
        from: t.source.reference.clone().filter(|r| !r.is_empty()),
        with: vec![],
        r_version: None,
        exclude_newer: None,
        startup_files: None,
    };
    let mut request = r_request(Some(&tool), &opts, Some(rc), true)?;
    // Keep the receipt's requirement, also for a `--from` reference.
    request.spec.requirement = t.requirement.clone();
    let spec = &request.spec;

    let install_dir = store::tool_install_dir(Backend::R, &t.name)?;
    let lock = std::fs::read(install_dir.join(crate::rvenv::RPROJ_LOCK_FILE)).ok();
    let tmp = r_build_dir(&t.name, &install_dir, plan.is_some())?;
    OUTPUT.status(&format!("Upgrading {}", t.name));
    let build_opts = rpkg::BuildOptions {
        lock,
        upgrade: true,
        stop_if_unchanged: true,
        args,
    };
    let result = (|| -> Result<Option<Staged>, Box<dyn Error>> {
        let Some(built) = rpkg::build_env(&tmp, &install_dir, spec, &pin, &build_opts)? else {
            return Ok(None);
        };
        let mut receipt = built.receipt;
        let remove = check_links(&mut receipt.tool.entrypoints, &install_dir, false)?;
        receipt.write(&tmp.join(store::RECEIPT_FILE))?;
        Ok(Some((receipt, remove)))
    })();
    let (receipt, remove) = match result {
        Ok(Some(x)) => x,
        Ok(None) => {
            remove_failed(&tmp);
            OUTPUT.info(&format!("{} {} is up to date", t.name, t.version));
            return Ok(false);
        }
        Err(err) => {
            remove_failed(&tmp);
            return Err(err);
        }
    };
    if let Some(plan) = plan {
        plan.items.push(PlanItem::R {
            staged_dir: tmp,
            force: false,
            upgrade_from: Some(t.version.clone()),
        });
        return Ok(true);
    }
    swap_in_r(&tmp, &receipt, Some(rc.clone()), &remove)?;
    report_r(&receipt, Some(&t.version));
    Ok(true)
}

fn sc_tool_upgrade(args: &ArgMatches) -> Result<i32, Box<dyn Error>> {
    crate::utils::set_skip_path_setup(args.get_flag("without-path"));
    crate::utils::ignore_proj_library_root();
    if apply_admin_plan()? {
        return Ok(0);
    }
    let mut plan = needs_admin_plan()?.then(AdminPlan::default);
    let registry = Registry::load()?;
    let platform = store::current_platform();
    let all = args.get_flag("all");
    let todo: Vec<Receipt> = if all {
        store::installed_tools()?
            .into_iter()
            .map(|(_, rc)| rc)
            .collect()
    } else {
        let targets = expand_specs(args, "tools", &registry)?;
        let mut out = Vec::new();
        let mut done = HashSet::new();
        for Target { spec, group } in &targets {
            if spec.req != VersionReq::Any {
                bail!(
                    "`rig tool upgrade` keeps the version requirement of the install. \
                     Use `rig tool install {}` to change it.",
                    spec
                );
            }
            match (store::read_installed(spec.backend, &spec.name)?, group) {
                (Some(rc), group) => {
                    if let Some(group) = group {
                        done.insert(group.clone());
                    }
                    out.push(rc)
                }
                (None, Some(_)) => {}
                (None, None) => bail!("{} is not installed", spec.id()),
            }
        }
        report_untouched_groups(&targets, &done, "upgrade");
        out
    };
    if all && todo.is_empty() {
        OUTPUT.info("No tools installed");
    }

    let mut changed = false;
    for rc in todo {
        if rc.tool.backend() == Some(Backend::R) {
            changed |= upgrade_r(&rc, args, plan.as_mut())?;
            continue;
        }
        let req = requirement_of(&rc)?;
        let entry = ensure_cached(&registry, &rc.tool.name, &req, &platform)?;
        let old = crate::dcf::RPackageVersion::from_str(&rc.tool.version).ok();
        let new = crate::dcf::RPackageVersion::from_str(&entry.receipt.tool.version).ok();
        if new <= old {
            OUTPUT.info(&format!(
                "{} {} is up to date",
                rc.tool.id(),
                rc.tool.version
            ));
            continue;
        }
        match &mut plan {
            Some(plan) => {
                let install_dir = store::tool_install_dir(Backend::Bin, &rc.tool.name)?;
                let mut entrypoints = entry.receipt.tool.entrypoints.clone();
                check_links(&mut entrypoints, &install_dir, false)?;
                plan.items.push(PlanItem::Bin {
                    cache_dir: entry.dir,
                    requirement: rc.tool.requirement.clone(),
                    force: false,
                });
            }
            None => install_entry(&entry, &rc.tool.requirement, Some(&rc), false)?,
        }
        changed = true;
    }
    if let Some(plan) = plan {
        if !plan.items.is_empty() {
            escalate_plan(&plan, "upgrading tools")?;
        }
        return Ok(0);
    }
    if changed {
        check_path()?;
    }
    Ok(0)
}

#[derive(serde::Serialize)]
struct ListEntry {
    name: String,
    backend: String,
    id: String,
    version: String,
    requirement: String,
    path: String,
    entrypoints: Vec<ListEntrypoint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    r_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    with: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    source: Option<String>,
}

#[derive(serde::Serialize)]
struct ListEntrypoint {
    name: String,
    path: String,
    install_path: String,
}

#[derive(serde::Serialize)]
struct AvailableEntry {
    name: String,
    backend: String,
    id: String,
    description: String,
    homepage: String,
    /// The tools of a group, empty for a tool.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<String>,
}

/// The tools of the registry that can run on `platform`, on this system:
/// they have a build for the platform and the system meets their
/// requirements.
fn available_tools(registry: &Registry, platform: &str) -> Vec<AvailableEntry> {
    registry
        .tools
        .iter()
        .filter(|(name, recipe)| recipe.check_platform(name, platform).is_ok())
        .map(|(name, recipe)| AvailableEntry {
            name: name.clone(),
            backend: Backend::Bin.key().to_string(),
            id: format!("{}{}", Backend::Bin.prefix(), name),
            description: recipe.description.clone(),
            homepage: recipe.homepage.clone(),
            tools: Vec::new(),
        })
        .collect()
}

/// The groups of the registry that have at least one tool that can run on
/// `platform`, on this system. Installing a group skips the others.
fn available_groups(registry: &Registry, platform: &str) -> Vec<AvailableEntry> {
    registry
        .groups
        .iter()
        .filter_map(|(name, group)| {
            let tools: Vec<ToolSpec> = registry.group(name).ok()?;
            let runs = tools.iter().any(|t| {
                registry
                    .tools
                    .get(&t.name)
                    .is_some_and(|r| r.check_platform(&t.name, platform).is_ok())
            });
            runs.then(|| AvailableEntry {
                name: name.clone(),
                backend: "group".to_string(),
                id: format!("{}{}", GROUP_PREFIX, name),
                description: group.description.clone(),
                homepage: String::new(),
                tools: tools.iter().map(|t| t.id()).collect(),
            })
        })
        .collect()
}

/// Print a table, with a line under the header.
fn print_table(tab: tabular::Table) {
    let rendered = tab.to_string();
    let mut lines = rendered.lines().map(str::trim_end);
    let width = rendered
        .lines()
        .map(|l| l.trim_end().chars().count())
        .max()
        .unwrap_or(0);
    if let Some(header) = lines.next() {
        println!("{}", header);
        println!("{}", "-".repeat(width));
    }
    for line in lines {
        println!("{}", line);
    }
}

fn sc_tool_list_available(args: &ArgMatches) -> Result<i32, Box<dyn Error>> {
    let registry = Registry::load()?;
    let platform = store::current_platform();
    let entries = available_tools(&registry, &platform);
    let groups = available_groups(&registry, &platform);

    if args.get_flag("json") {
        let all: Vec<&AvailableEntry> = entries.iter().chain(groups.iter()).collect();
        println!("{}", serde_json::to_string_pretty(&all)?);
        return Ok(0);
    }
    if entries.is_empty() {
        OUTPUT.info(&format!("No tools are available for {}", platform));
        return Ok(0);
    }
    let mut tab = tabular::Table::new("{:<}  {:<}  {:<}");
    tab.add_row(tabular::row!("tool", "description", "homepage"));
    for e in &entries {
        tab.add_row(tabular::row!(&e.id, &e.description, &e.homepage));
    }
    print_table(tab);
    if !groups.is_empty() {
        println!();
        let mut tab = tabular::Table::new("{:<}  {:<}  {:<}");
        tab.add_row(tabular::row!("group", "description", "tools"));
        for g in &groups {
            tab.add_row(tabular::row!(&g.id, &g.description, g.tools.join(" ")));
        }
        print_table(tab);
    }
    Ok(0)
}

#[derive(serde::Serialize)]
struct VersionEntry {
    version: String,
    installed: bool,
    cached: bool,
}

fn sc_tool_list_available_versions(args: &ArgMatches, tool: &str) -> Result<i32, Box<dyn Error>> {
    let spec = ToolSpec::parse(tool)?;
    // R package tools have no version list: the repository metadata does
    // not say which versions of a package have commands.
    if spec.backend != Backend::Bin {
        return Err(format!(
            "`--available-versions` only works for `bin:` tools, not for the R package `{}`",
            spec.name
        )
        .into());
    }
    let platform = store::current_platform();
    let registry = Registry::load()?;
    let recipe = registry.get(&spec.name)?;
    recipe.check_platform(&spec.name, &platform)?;
    let versions = bin::released_versions(recipe, &spec.name, &spec.req, &platform)?;
    let installed = store::read_installed(spec.backend, &spec.name)
        .ok()
        .flatten()
        .map(|rc| rc.tool.version);
    let cached: Vec<String> = store::cached_versions(spec.backend, &spec.name, &platform)
        .unwrap_or_default()
        .into_iter()
        .map(|e| e.receipt.tool.version)
        .collect();
    let entries: Vec<VersionEntry> = versions
        .into_iter()
        .map(|v| VersionEntry {
            installed: installed.as_deref() == Some(v.as_str()),
            cached: cached.contains(&v),
            version: v,
        })
        .collect();

    if args.get_flag("json") {
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(0);
    }
    if entries.is_empty() {
        OUTPUT.info(&format!("No versions of {} match `{}`", spec.id(), tool));
        return Ok(0);
    }
    let width = entries.iter().map(|e| e.version.len()).max().unwrap_or(0);
    for e in entries {
        let note = match (e.installed, e.cached) {
            (true, _) => "installed",
            (false, true) => "cached",
            _ => "",
        };
        let line = format!("{:width$}  {}", e.version, note);
        println!("{}", line.trim_end());
    }
    Ok(0)
}

/// The installed tools, one row per tool.
fn installed_table(entries: &[ListEntry]) -> tabular::Table {
    let mut tab = tabular::Table::new("{:<}  {:<}  {:<}  {:<}  {:<}  {:<}");
    tab.add_row(tabular::row!(
        "tool",
        "version",
        "requirement",
        "R",
        "source",
        "commands"
    ));
    for e in entries {
        let commands: Vec<&str> = e.entrypoints.iter().map(|ep| ep.name.as_str()).collect();
        tab.add_row(tabular::row!(
            &e.id,
            &e.version,
            &e.requirement,
            e.r_version.as_deref().unwrap_or(""),
            e.source.as_deref().unwrap_or(""),
            commands.join(", ")
        ));
    }
    tab
}

/// The installed tools with their paths, one row per command. The cells of
/// the tool are only filled in for its first command.
fn installed_paths_table(entries: &[ListEntry]) -> tabular::Table {
    let mut tab = tabular::Table::new("{:<}  {:<}  {:<}  {:<}  {:<}  {:<}");
    tab.add_row(tabular::row!(
        "tool",
        "version",
        "R",
        "command",
        "link",
        "directory"
    ));
    for e in entries {
        let first = e.entrypoints.first();
        tab.add_row(tabular::row!(
            &e.id,
            &e.version,
            e.r_version.as_deref().unwrap_or(""),
            first.map_or("", |ep| ep.name.as_str()),
            first.map_or("", |ep| ep.install_path.as_str()),
            &e.path
        ));
        for ep in e.entrypoints.iter().skip(1) {
            tab.add_row(tabular::row!("", "", "", &ep.name, &ep.install_path, ""));
        }
    }
    tab
}

fn sc_tool_list(args: &ArgMatches) -> Result<i32, Box<dyn Error>> {
    if let Some(tool) = args.get_one::<String>("available-versions") {
        return sc_tool_list_available_versions(args, tool);
    }
    if args.get_flag("available") {
        return sc_tool_list_available(args);
    }
    let tools = store::installed_tools()?;
    let entries: Vec<ListEntry> = tools
        .iter()
        .map(|(dir, rc)| ListEntry {
            name: rc.tool.name.clone(),
            backend: rc.tool.backend.clone(),
            id: rc.tool.id(),
            version: rc.tool.version.clone(),
            requirement: rc.tool.requirement.clone(),
            path: dir.to_string_lossy().to_string(),
            r_version: (rc.tool.backend() == Some(Backend::R)).then(|| rc.tool.r_version.clone()),
            with: (rc.tool.backend() == Some(Backend::R)).then(|| rc.tool.with.clone()),
            source: (rc.tool.backend() == Some(Backend::R))
                .then(|| rc.tool.source.reference.clone().unwrap_or_default()),
            entrypoints: rc
                .tool
                .entrypoints
                .iter()
                .map(|ep| ListEntrypoint {
                    name: ep.name.clone(),
                    path: dir.join(&ep.path).to_string_lossy().to_string(),
                    install_path: ep.install_path.clone(),
                })
                .collect(),
        })
        .collect();

    if args.get_flag("json") {
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(0);
    }
    if entries.is_empty() {
        OUTPUT.info("No tools installed");
        return Ok(0);
    }
    print_table(if args.get_flag("show-paths") {
        installed_paths_table(&entries)
    } else {
        installed_table(&entries)
    });
    Ok(0)
}

fn sc_tool_run(args: &ArgMatches) -> Result<i32, Box<dyn Error>> {
    let first: String = args
        .get_one::<String>("command")
        .cloned()
        .ok_or("No tool to run")?;
    let rest = strings(args, "args");
    let opts = ROptions::from_args(args)?;
    let is_bin = match &opts.from {
        Some(from) => from.starts_with(spec::BIN_PREFIX),
        None => first.starts_with(spec::BIN_PREFIX),
    };
    if !is_bin {
        return run_r(&first, &rest, &opts, args);
    }
    opts.check_bin(opts.from.as_deref().unwrap_or(&first))?;
    let (spec, command) = match &opts.from {
        Some(from) => (ToolSpec::parse(from)?, first),
        None => {
            let spec = ToolSpec::parse(&first)?;
            let name = spec.name.clone();
            (spec, name)
        }
    };
    let isolated = args.get_flag("isolated");

    let installed = if isolated {
        None
    } else {
        store::read_installed(spec.backend, &spec.name)?
    };
    let (root, receipt) = match installed {
        Some(rc) if spec.req != VersionReq::Latest && spec.req.matches_str(&rc.tool.version) => {
            (store::tool_install_dir(spec.backend, &spec.name)?, rc)
        }
        _ => {
            let registry = Registry::load()?;
            let platform = store::current_platform();
            let entry = ensure_cached(&registry, &spec.name, &spec.req, &platform)?;
            (entry.dir, entry.receipt)
        }
    };

    let Some(exe) = receipt.tool.entrypoint_path(&root, &command) else {
        let names: Vec<&str> = receipt
            .tool
            .entrypoints
            .iter()
            .map(|e| e.name.as_str())
            .collect();
        bail!(
            "{} has no command `{}`. Its commands: {}",
            receipt.tool.id(),
            command,
            names.join(", ")
        );
    };
    run::run_command(&exe, &rest, &receipt.tool.env)
}

/// The installed R package tool that `rig tool run` can use, with its
/// directory: the version matches, and so does everything else that was
/// given on the command line. Never touches the network. `tool` is the
/// package, if `--from` is not a reference to a package outside the
/// repositories.
fn installed_for_run(
    tool: Option<&ToolSpec>,
    opts: &ROptions,
) -> Result<Option<(PathBuf, Receipt)>, Box<dyn Error>> {
    let rc = match (tool, &opts.from) {
        (Some(ts), _) => match store::read_installed(Backend::R, &ts.name)? {
            Some(rc) if ts.req != VersionReq::Latest && ts.req.matches_str(&rc.tool.version) => rc,
            _ => return Ok(None),
        },
        (None, Some(from)) => {
            let found = store::installed_tools()?.into_iter().find(|(_, rc)| {
                rc.tool.backend() == Some(Backend::R)
                    && rc.tool.source.reference.as_deref() == Some(from.as_str())
            });
            match found {
                Some((_, rc)) => rc,
                None => return Ok(None),
            }
        }
        (None, None) => return Ok(None),
    };
    let t = &rc.tool;
    if (!opts.with.is_empty() && t.with != opts.with)
        || (opts.exclude_newer.is_some()
            && Some(t.exclude_newer.as_str()) != opts.exclude_newer.as_deref())
    {
        return Ok(None);
    }
    if let Some(rv) = &opts.r_version {
        let pin = rpkg::resolve_r(Some(rv))?;
        if pin.version != t.r_version || pin.arch != t.r_arch {
            return Ok(None);
        }
    }
    Ok(Some((store::tool_install_dir(Backend::R, &t.name)?, rc)))
}

/// The cache environment of `rig tool run`, built if needed. `reference`
/// is the package as given, `tool` the parsed package, if it is not a
/// `--from` reference to a package outside the repositories.
fn cache_env_for_run(
    reference: &str,
    tool: Option<&ToolSpec>,
    opts: &ROptions,
    args: &ArgMatches,
) -> Result<(PathBuf, Receipt), Box<dyn Error>> {
    let pin = rpkg::resolve_r(opts.r_version.as_deref())?;
    let key = rpkg::cache_key(reference, &opts.with, &pin, opts.exclude_newer.as_deref());
    let dir = rpkg::cache_env_dir(&key)?;
    let latest = tool.is_some_and(|ts| ts.req == VersionReq::Latest);
    let existing = rpkg::read_cache_env(&dir)
        .filter(|_| matches!(crate::rvenv::rvenv_sync_needed(&dir), Ok(None)));
    // `@latest` locks again, to pick up new versions. Otherwise the
    // environment is used as it is, without touching the network.
    if let Some(receipt) = &existing {
        if !latest {
            return Ok((dir, receipt.clone()));
        }
    }
    let request = r_request(tool, opts, None, false)?;
    if let Some(parent) = dir.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock = existing
        .as_ref()
        .and_then(|_| std::fs::read(dir.join(crate::rvenv::RPROJ_LOCK_FILE)).ok());
    let tmp = store::temp_sibling(&dir, "new");
    let build_opts = rpkg::BuildOptions {
        upgrade: lock.is_some(),
        stop_if_unchanged: lock.is_some(),
        lock,
        args,
    };
    match rpkg::build_env(&tmp, &dir, &request.spec, &pin, &build_opts) {
        Ok(Some(built)) => {
            store::replace_dir(&tmp, &dir)?;
            Ok((dir, built.receipt))
        }
        Ok(None) => {
            remove_failed(&tmp);
            Ok((dir, existing.ok_or("Internal error: no environment")?))
        }
        Err(err) => {
            remove_failed(&tmp);
            Err(err)
        }
    }
}

/// `rig tool run` for an R package tool.
fn run_r(
    first: &str,
    rest: &[String],
    opts: &ROptions,
    args: &ArgMatches,
) -> Result<i32, Box<dyn Error>> {
    crate::utils::ignore_proj_library_root();
    let (reference, tool) = match &opts.from {
        Some(from) if rpkg::is_repo_reference(from) => (from.clone(), Some(ToolSpec::parse(from)?)),
        Some(from) => (from.clone(), None),
        None => (first.to_string(), Some(ToolSpec::parse(first)?)),
    };
    if let Some(ts) = &tool {
        if ts.backend != Backend::R {
            bail!("Invalid R package `{}`", reference);
        }
    }
    let installed = if args.get_flag("isolated") {
        None
    } else {
        installed_for_run(tool.as_ref(), opts)?
    };
    // --startup-files, else the installed tool's setting. Cache
    // environments are shared, they do not keep it.
    let (root, receipt, startup_files) = match installed {
        Some((root, receipt)) => {
            let startup_files = opts.startup_files.unwrap_or(receipt.tool.startup_files);
            (root, receipt, startup_files)
        }
        None => {
            // Installing packages must not write to stdout, which belongs to
            // the command.
            let _guard = crate::stdout_redirect::StdoutToStderr::new();
            let (root, receipt) = cache_env_for_run(&reference, tool.as_ref(), opts, args)?;
            (root, receipt, opts.startup_files.unwrap_or(false))
        }
    };
    // `rig tool run foo` runs the command `foo` of the package `foo`.
    let command = match &opts.from {
        Some(_) => first.to_string(),
        None => receipt.tool.name.clone(),
    };
    let Some(line) = rpkg::tool_command_line(&root, &receipt, &command, startup_files)? else {
        let names: Vec<String> = receipt
            .tool
            .entrypoints
            .iter()
            .map(|e| e.name.clone())
            .collect();
        return Err(no_command_error(&receipt.tool.name, &command, &names));
    };
    let mut all_args = line.args.clone();
    all_args.extend(rest.iter().cloned());
    run::run_command(&line.rscript, &all_args, &line.full_env())
}

/// The R package tools that use the R installation `name`, for `rig rm`.
fn tools_using_r(name: &str) -> Vec<String> {
    let Ok(tools) = store::installed_tools() else {
        return vec![];
    };
    let Ok(version) = crate::common::get_r_version_data_version(name) else {
        return vec![];
    };
    let arch = crate::proj::rvenv_r_arch(name);
    tools
        .into_iter()
        .filter(|(_, rc)| {
            rc.tool.backend() == Some(Backend::R)
                && rc.tool.r_version == version
                && rc.tool.r_arch == arch
        })
        .map(|(_, rc)| rc.tool.name)
        .collect()
}

/// Warn if R package tools use the R installation `name`, which `rig rm` is
/// about to remove.
pub fn warn_tools_using_r(name: &str) {
    let tools = tools_using_r(name);
    if !tools.is_empty() {
        OUTPUT.warn(&format!(
            "These tools use R {}: {}. Reinstall them for another R version with \
             `rig tool install --reinstall <tool>`.",
            name,
            tools.join(", ")
        ));
    }
}

fn sc_tool_dir(args: &ArgMatches) -> Result<i32, Box<dyn Error>> {
    let dir = if args.get_flag("bin") {
        binary_dir()?
    } else {
        crate::utils::get_tool_dir()?
    };
    println!("{}", dir.display());
    Ok(0)
}

fn sc_tool_update_shell() -> Result<i32, Box<dyn Error>> {
    if crate::utils::get_mode()? == Mode::Admin {
        OUTPUT.info(&format!(
            "Admin mode: the tools are linked into {}, next to R's quick links, \
             nothing to do",
            binary_dir()?.display()
        ));
        return Ok(0);
    }
    #[cfg(unix)]
    crate::utils::add_local_bin_to_path()?;
    #[cfg(windows)]
    crate::windows::add_user_bin_to_path()?;
    OUTPUT.success(&format!(
        "{} is on the PATH in new shell sessions",
        binary_dir()?.display()
    ));
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list_entries() -> Vec<ListEntry> {
        let entrypoint = |name: &str| ListEntrypoint {
            name: name.to_string(),
            path: format!("/t/{}", name),
            install_path: format!("/b/{}", name),
        };
        vec![
            ListEntry {
                name: "air".to_string(),
                backend: "bin".to_string(),
                id: "bin:air".to_string(),
                version: "0.13.0".to_string(),
                requirement: String::new(),
                path: "/t/bin/air".to_string(),
                entrypoints: vec![entrypoint("air")],
                r_version: None,
                with: None,
                source: None,
            },
            ListEntry {
                name: "btw".to_string(),
                backend: "r".to_string(),
                id: "btw".to_string(),
                version: "1.5.1".to_string(),
                requirement: "~1.5".to_string(),
                path: "/t/r/btw".to_string(),
                entrypoints: vec![entrypoint("btw"), entrypoint("btw2")],
                r_version: Some("4.6.1".to_string()),
                with: Some(vec![]),
                source: Some("posit-dev/btw".to_string()),
            },
        ]
    }

    fn table_lines(tab: tabular::Table) -> Vec<String> {
        tab.to_string()
            .lines()
            .map(|l| l.trim_end().to_string())
            .collect()
    }

    #[test]
    fn installed_table_has_one_row_per_tool() {
        assert_eq!(
            table_lines(installed_table(&list_entries())),
            [
                "tool     version  requirement  R      source         commands",
                "bin:air  0.13.0                                      air",
                "btw      1.5.1    ~1.5         4.6.1  posit-dev/btw  btw, btw2",
            ]
        );
    }

    #[test]
    fn installed_paths_table_has_one_row_per_command() {
        let mut entries = list_entries();
        entries[0].entrypoints.clear();
        assert_eq!(
            table_lines(installed_paths_table(&entries)),
            [
                "tool     version  R      command  link     directory",
                "bin:air  0.13.0                            /t/bin/air",
                "btw      1.5.1    4.6.1  btw      /b/btw   /t/r/btw",
                "                         btw2     /b/btw2",
            ]
        );
    }

    #[test]
    fn admin_plans_round_trip() {
        let plan = AdminPlan {
            items: vec![
                PlanItem::Bin {
                    cache_dir: PathBuf::from("/c/tools/bin/air/0.8-macos-aarch64"),
                    requirement: "~0.8".to_string(),
                    force: false,
                },
                PlanItem::R {
                    staged_dir: PathBuf::from("/c/tools/staging/r-todo-1a2b"),
                    force: true,
                    upgrade_from: None,
                },
                PlanItem::R {
                    staged_dir: PathBuf::from("/c/tools/staging/r-todo-3c4d"),
                    force: false,
                    upgrade_from: Some("1.0.0".to_string()),
                },
            ],
        };
        let text = serde_json::to_string(&plan).unwrap();
        assert!(text.contains("\"kind\":\"bin\""), "{}", text);
        assert!(text.contains("\"kind\":\"r\""), "{}", text);
        let back: AdminPlan = serde_json::from_str(&text).unwrap();
        assert_eq!(back.items, plan.items);
    }

    #[test]
    fn available_tools_are_the_ones_built_for_the_platform() {
        let registry = Registry::parse(
            r#"{
              "format": 1,
              "tools": {
                "one": {
                  "description": "First tool",
                  "homepage": "https://example.com/one",
                  "source": { "type": "github-release", "repo": "o/one", "tag": "v{version}" },
                  "platforms": { "linux-x86_64": "one.tar.gz", "macos-aarch64": "one.tar.gz" },
                  "entrypoints": [ { "name": "one", "paths": ["one"] } ]
                },
                "two": {
                  "description": "Second tool",
                  "source": { "type": "github-release", "repo": "o/two", "tag": "v{version}" },
                  "platforms": { "linux-x86_64": "two.tar.gz" },
                  "entrypoints": [ { "name": "two", "paths": ["two"] } ]
                }
              }
            }"#,
        )
        .unwrap();

        let ids = |platform: &str| -> Vec<String> {
            available_tools(&registry, platform)
                .into_iter()
                .map(|e| e.id)
                .collect()
        };
        assert_eq!(ids("linux-x86_64"), vec!["bin:one", "bin:two"]);
        assert_eq!(ids("macos-aarch64"), vec!["bin:one"]);
        assert!(ids("windows-x86_64").is_empty());

        let one = &available_tools(&registry, "linux-x86_64")[0];
        assert_eq!(one.name, "one");
        assert_eq!(one.backend, "bin");
        assert_eq!(one.description, "First tool");
        assert_eq!(one.homepage, "https://example.com/one");
        assert_eq!(available_tools(&registry, "linux-x86_64")[1].homepage, "");
    }

    fn group_registry() -> Registry {
        let tool = |name: &str, platforms: &str| {
            format!(
                r#""{name}": {{
                  "source": {{ "type": "github-release", "repo": "o/{name}", "tag": "v{{version}}" }},
                  "platforms": {platforms},
                  "entrypoints": [ {{ "name": "{name}", "paths": ["{name}"] }} ]
                }}"#
            )
        };
        Registry::parse(&format!(
            r#"{{
              "format": 1,
              "tools": {{ {}, {}, {} }},
              "groups": {{
                "g": {{ "description": "A group", "tools": ["bin:one", "bin:two"] }},
                "h": {{ "tools": ["bin:three"] }}
              }}
            }}"#,
            tool("one", r#"{ "linux-x86_64": "x" }"#),
            tool("two", r#"{ "linux-x86_64": "x", "macos-aarch64": "x" }"#),
            tool("three", r#"{ "linux-x86_64": "x" }"#),
        ))
        .unwrap()
    }

    #[test]
    fn groups_expand_to_their_tools() {
        let registry = group_registry();
        let expand = |args: &[&str]| -> Vec<(String, Option<String>)> {
            let args: Vec<String> = args.iter().map(|s| s.to_string()).collect();
            expand_args(&args, &registry)
                .unwrap()
                .into_iter()
                .map(|t| (t.spec.to_string(), t.group))
                .collect()
        };
        let g = Some("g".to_string());
        assert_eq!(
            expand(&["@g"]),
            vec![
                ("bin:one".to_string(), g.clone()),
                ("bin:two".to_string(), g.clone())
            ]
        );
        // A tool named on its own wins, in the place of the group's.
        assert_eq!(
            expand(&["@g", "bin:two@1.0", "bin:three"]),
            vec![
                ("bin:one".to_string(), g.clone()),
                ("bin:two@1.0".to_string(), None),
                ("bin:three".to_string(), None),
            ]
        );
        assert_eq!(
            expand(&["bin:one", "@G", "@g"]),
            vec![("bin:one".to_string(), None), ("bin:two".to_string(), g)]
        );
        let args = vec!["@nope".to_string()];
        assert!(expand_args(&args, &registry).is_err());
    }

    #[test]
    fn available_groups_have_a_tool_for_the_platform() {
        let registry = group_registry();
        let ids = |platform: &str| -> Vec<String> {
            available_groups(&registry, platform)
                .into_iter()
                .map(|e| e.id)
                .collect()
        };
        assert_eq!(ids("linux-x86_64"), vec!["@g", "@h"]);
        assert_eq!(ids("macos-aarch64"), vec!["@g"]);
        assert!(ids("windows-x86_64").is_empty());
        let g = &available_groups(&registry, "macos-aarch64")[0];
        assert_eq!(g.backend, "group");
        assert_eq!(g.description, "A group");
        assert_eq!(g.tools, vec!["bin:one", "bin:two"]);
    }

    #[test]
    fn embedded_registry_has_tools_for_every_platform() {
        let registry = Registry::load().unwrap();
        for platform in [
            "macos-aarch64",
            "macos-x86_64",
            "linux-aarch64",
            "linux-x86_64",
            "windows-aarch64",
            "windows-x86_64",
        ] {
            assert!(
                !available_tools(&registry, platform).is_empty(),
                "{}",
                platform
            );
        }
    }
}
