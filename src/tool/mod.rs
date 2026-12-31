//! `rig tool`: install and run command line tools, like `uv tool`.
//!
//! For now only external tools (`bin:` prefix, see [`bin`]).
//! The registry also defines groups of tools (`@` prefix, e.g. `@check`),
//! for installing, upgrading and uninstalling several tools at once.
//! One version of a tool is installed in the tool directory and linked into
//! the binary directory. Every version rig downloads stays in the cache,
//! unpacked, so switching versions and `rig tool run tool@version` are fast
//! and work offline.
//!
//! In admin mode the tools are installed system-wide, see
//! `crate::utils::get_tool_dir()`, and the links go next to R's quick
//! links. rig downloads them as the user, into the user's cache, then
//! re-runs itself with `sudo` (or gsudo) to copy them into place, see
//! [`AdminPlan`].

use std::collections::HashSet;
use std::error::Error;
use std::path::PathBuf;

use clap::ArgMatches;

use crate::output::OUTPUT;

mod bin;
mod links;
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

#[derive(serde::Serialize, serde::Deserialize)]
struct PlanItem {
    /// The unpacked tool in the cache.
    cache_dir: PathBuf,
    requirement: String,
    force: bool,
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
        let receipt = Receipt::read(&store::cache_receipt_path(&item.cache_dir))?;
        let entry = CacheEntry {
            dir: item.cache_dir.clone(),
            receipt,
        };
        let backend = entry
            .receipt
            .tool
            .backend()
            .ok_or_else(|| format!("Unknown tool backend `{}`", entry.receipt.tool.backend))?;
        let installed = store::read_installed(backend, &entry.receipt.tool.name)?;
        install_entry(&entry, &item.requirement, installed.as_ref(), item.force)?;
    }
    Ok(true)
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

/// Check that the links of the commands of `tool` can be made, and return
/// its entry points with the links filled in. Changes nothing.
fn check_links(tool: &store::ReceiptTool, force: bool) -> Result<Vec<Entrypoint>, Box<dyn Error>> {
    let backend = tool
        .backend()
        .ok_or_else(|| format!("Unknown tool backend `{}`", tool.backend))?;
    let tool_dir = crate::utils::get_tool_dir()?;
    let install_dir = store::tool_install_dir(backend, &tool.name)?;
    let bin_dir = binary_dir()?;
    let mut entrypoints = tool.entrypoints.clone();
    for ep in &mut entrypoints {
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
                    bail!(
                        "{} already exists, and rig did not install it. Use `--force` to replace it.",
                        link.display()
                    );
                }
            }
        }
        ep.install_path = link.to_string_lossy().to_string();
    }
    Ok(entrypoints)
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
    let tool_dir = crate::utils::get_tool_dir()?;
    let install_dir = store::tool_install_dir(backend, &tool.name)?;
    let bin_dir = binary_dir()?;

    // Check the links first, so nothing changes if one is in the way.
    let entrypoints = check_links(tool, force)?;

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

    // Remove the links of commands the new version does not have.
    if let Some(old) = installed {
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
    for ep in &entrypoints {
        let link = links::link_path(&bin_dir, &ep.name);
        links::create_link(&link, &install_dir.join(&ep.path))?;
    }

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

fn sc_tool_install(args: &ArgMatches) -> Result<i32, Box<dyn Error>> {
    crate::utils::set_skip_path_setup(args.get_flag("without-path"));
    if apply_admin_plan()? {
        return Ok(0);
    }
    let mut plan = needs_admin_plan()?.then(AdminPlan::default);
    let force = args.get_flag("force");
    let reinstall = args.get_flag("reinstall");
    let registry = Registry::load()?;
    let targets = expand_specs(args, "tools", &registry)?;
    let platform = store::current_platform();
    let mut changed = false;

    for Target { spec, group } in targets {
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
                check_links(&entry.receipt.tool, force)?;
                plan.items.push(PlanItem {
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
    let install_dir = store::tool_install_dir(backend, name)?;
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
    OUTPUT.success(&format!("Uninstalled {} {}", id, receipt.tool.version));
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

fn sc_tool_upgrade(args: &ArgMatches) -> Result<i32, Box<dyn Error>> {
    crate::utils::set_skip_path_setup(args.get_flag("without-path"));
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
                check_links(&entry.receipt.tool, false)?;
                plan.items.push(PlanItem {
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
    let registry = Registry::load()?;
    let recipe = registry.get(&spec.name)?;
    let platform = store::current_platform();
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
    let show_paths = args.get_flag("show-paths");
    for e in entries {
        if show_paths {
            println!("{} v{} ({})", e.id, e.version, e.path);
        } else {
            println!("{} v{}", e.id, e.version);
        }
        for ep in e.entrypoints {
            if show_paths {
                println!("- {} ({})", ep.name, ep.install_path);
            } else {
                println!("- {}", ep.name);
            }
        }
    }
    Ok(0)
}

fn sc_tool_run(args: &ArgMatches) -> Result<i32, Box<dyn Error>> {
    let first: String = args
        .get_one::<String>("command")
        .cloned()
        .ok_or("No tool to run")?;
    let rest = strings(args, "args");
    let (spec, command) = match args.get_one::<String>("from") {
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
