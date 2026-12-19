//! `rig add`, for one or more R versions.
//!
//! Each platform module splits adding an R version into steps:
//!
//! - `add_prepare()` resolves the requested version and checks whether it
//!   is installed already. It changes nothing, so it runs in parallel.
//! - `add_download()` downloads the installer, in parallel.
//! - `add_unpack()` installs R, without touching the default version or
//!   the links. It runs in parallel if `add_unpack_parallel()` says so
//!   (user mode), otherwise one version at a time (e.g. because `apt`,
//!   `dnf` or the macOS `installer` cannot run several times at once).
//! - `add_finish()` sets up the new version (default, links, aliases,
//!   repositories, pak). It changes shared state, so it runs one version at
//!   a time.

use std::error::Error;

use clap::ArgMatches;

use crate::alias::add_alias;
use crate::common::{report_already_installed, AddPlan, AddResult, AlreadyInstalled};
use crate::output::OUTPUT;
use crate::resolve::validate_version_arg;

#[cfg(target_os = "linux")]
use crate::linux::{
    add_begin, add_check_pinned, add_download, add_finish, add_prepare, add_unpack,
    add_unpack_parallel, PendingAdd,
};
#[cfg(target_os = "macos")]
use crate::macos::{
    add_begin, add_check_pinned, add_download, add_finish, add_prepare, add_unpack,
    add_unpack_parallel, PendingAdd,
};
#[cfg(target_os = "windows")]
use crate::windows::{
    add_begin, add_check_pinned, add_download, add_finish, add_prepare, add_unpack,
    add_unpack_parallel, PendingAdd,
};

/// Add one R version, `spec` is the version as requested, e.g. `release`.
pub fn add_one(args: &ArgMatches, spec: &str) -> Result<Option<AddResult>, Box<dyn Error>> {
    // Checked before escalating, so a bad value fails once, without
    // prompting for a password first.
    validate_version_arg(spec)?;
    if let Some(inst) = add_check_pinned(args, spec)? {
        return report_already_installed(&inst.name, inst.alias);
    }
    add_begin()?;
    match add_prepare(args, spec)? {
        AddPlan::Installed(inst) => report_already_installed(&inst.name, inst.alias),
        AddPlan::Install(mut p) => {
            add_download(&p)?;
            let dirname = add_unpack(args, &mut p)?;
            Ok(Some(add_finish(args, &p, &dirname)?))
        }
    }
}

/// One R version to add, after resolving the requests. Several requests
/// may resolve to the same R version, e.g. `4.6` and `release`.
enum Item {
    Installed { name: String, aliases: Vec<String> },
    Install(Box<PendingAdd>),
}

/// Add the R versions in `specs`. Returns the added (or already installed)
/// versions in the order of `specs`, one per R version. If some versions
/// fail, the others are still added, and then this fails.
pub fn add_many(args: &ArgMatches, specs: &[String]) -> Result<Vec<AddResult>, Box<dyn Error>> {
    // The same string twice only needs to be resolved once. Different
    // strings can still mean the same R version, e.g. `4.4` and `4.4.3`,
    // these are merged after resolving them.
    let mut uniq: Vec<String> = vec![];
    for spec in specs {
        if !uniq.contains(spec) {
            uniq.push(spec.clone());
        }
    }
    if uniq.len() == 1 {
        return Ok(add_one(args, &uniq[0])?.into_iter().collect());
    }

    for spec in &uniq {
        validate_version_arg(spec)?;
    }

    // If all requests are pinned versions that are installed already, there
    // is no need to resolve anything or to escalate privileges.
    let mut pinned: Vec<AlreadyInstalled> = vec![];
    for spec in &uniq {
        match add_check_pinned(args, spec)? {
            Some(inst) => pinned.push(inst),
            None => break,
        }
    }
    if pinned.len() == uniq.len() {
        let mut items: Vec<Item> = vec![];
        for inst in pinned {
            push_installed(&mut items, inst);
        }
        let mut results = vec![];
        for item in items {
            if let Item::Installed { name, aliases } = item {
                results.push(report_installed(&name, &aliases)?);
            }
        }
        return Ok(results);
    }

    add_begin()?;

    let mut failed: Vec<String> = vec![];

    // Resolve all requests, then merge the ones that mean the same R version.
    let mut specs = uniq.clone();
    let plans = par_map(&mut specs, |spec: &mut String| {
        add_prepare(args, spec).map_err(|e| e.to_string())
    });
    let mut items: Vec<Item> = vec![];
    for (spec, plan) in uniq.iter().zip(plans) {
        match plan {
            Err(err) => report_failure(&mut failed, spec, &err),
            Ok(AddPlan::Installed(inst)) => push_installed(&mut items, inst),
            Ok(AddPlan::Install(p)) => push_install(&mut items, p),
        }
    }

    // One slot per R version, in the order of the requests. Stays `None`
    // for a version that failed.
    let mut slots: Vec<Option<AddResult>> = vec![];
    // The versions to install, with their slots.
    let mut pending: Vec<(usize, PendingAdd)> = vec![];
    for item in items {
        match item {
            Item::Installed { name, aliases } => match report_installed(&name, &aliases) {
                Ok(res) => slots.push(Some(res)),
                Err(err) => {
                    report_failure(&mut failed, &name, &err.to_string());
                    slots.push(None);
                }
            },
            Item::Install(p) => {
                pending.push((slots.len(), *p));
                slots.push(None);
            }
        }
    }

    let downloads = par_map(&mut pending, |(_, p)| {
        add_download(p).map_err(|e| e.to_string())
    });
    let mut downloaded: Vec<(usize, PendingAdd)> = vec![];
    for ((idx, p), res) in pending.into_iter().zip(downloads) {
        match res {
            Ok(()) => downloaded.push((idx, p)),
            Err(err) => report_failure(&mut failed, &p.spec, &err),
        }
    }

    let unpack = |(_, p): &mut (usize, PendingAdd)| add_unpack(args, p).map_err(|e| e.to_string());
    let unpacked = if add_unpack_parallel()? {
        par_map(&mut downloaded, unpack)
    } else {
        downloaded.iter_mut().map(unpack).collect()
    };

    for ((idx, p), res) in downloaded.iter().zip(unpacked) {
        let res = res.and_then(|dirname| add_finish(args, p, &dirname).map_err(|e| e.to_string()));
        match res {
            Ok(res) => slots[*idx] = Some(res),
            Err(err) => report_failure(&mut failed, &p.spec, &err),
        }
    }

    if !failed.is_empty() {
        bail!("Failed to add R version(s): {}", failed.join(", "));
    }

    Ok(slots.into_iter().flatten().collect())
}

fn report_failure(failed: &mut Vec<String>, spec: &str, err: &str) {
    OUTPUT.error(&format!("Failed to add R {}: {}", spec, err));
    failed.push(spec.to_string());
}

fn push_installed(items: &mut Vec<Item>, inst: AlreadyInstalled) {
    for item in items.iter_mut() {
        if let Item::Installed { name, aliases } = item {
            if *name == inst.name {
                add_unique(aliases, inst.alias);
                return;
            }
        }
    }
    let mut aliases = vec![];
    add_unique(&mut aliases, inst.alias);
    items.push(Item::Installed {
        name: inst.name,
        aliases,
    });
}

fn push_install(items: &mut Vec<Item>, p: PendingAdd) {
    for item in items.iter_mut() {
        if let Item::Install(q) = item {
            if q.url == p.url {
                for alias in p.aliases {
                    add_unique(&mut q.aliases, Some(alias));
                }
                return;
            }
        }
    }
    items.push(Item::Install(Box::new(p)));
}

fn add_unique(aliases: &mut Vec<String>, alias: Option<String>) {
    if let Some(alias) = alias {
        if !aliases.contains(&alias) {
            aliases.push(alias);
        }
    }
}

fn report_installed(name: &str, aliases: &[String]) -> Result<AddResult, Box<dyn Error>> {
    for alias in aliases {
        add_alias(name, alias)?;
    }
    OUTPUT.success(&format!("R version {} is already installed", name));
    Ok(AddResult {
        name: name.to_string(),
        new_install: false,
    })
}

/// Call `f` on each element of `items`, each in its own thread.
fn par_map<T, R, F>(items: &mut [T], f: F) -> Vec<R>
where
    T: Send,
    R: Send,
    F: Fn(&mut T) -> R + Sync,
{
    let f = &f;
    std::thread::scope(|s| {
        let handles: Vec<_> = items.iter_mut().map(|it| s.spawn(move || f(it))).collect();
        handles
            .into_iter()
            .map(|h| match h.join() {
                Ok(r) => r,
                Err(panic) => std::panic::resume_unwind(panic),
            })
            .collect()
    })
}
