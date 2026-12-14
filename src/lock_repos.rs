//! Install a lock file from other servers than the ones it was solved with:
//! `--with-repos <name>=<URL>` of `rig pkg sync` and `rig proj sync
//! --frozen`.
//!
//! Every package of a lock file has full download URLs, see
//! [`crate::rproj::RprojLockPackage::sources`]. For a repository `<name>` of
//! the lock file, [`override_lock_repositories`] finds the packages that are
//! downloaded from it, by the prefix of their URLs, and points their URLs at
//! the new server, e.g. an internal Package Manager that serves the same
//! files. The original URLs are dropped, so nothing is downloaded from the
//! old server, which an air-gapped machine may not reach.
//!
//! * A Package Manager repository serves the paths of Package Manager,
//!   including dated snapshots, transactions and the `__linux__` binaries,
//!   so the path of the URL after the repository is kept.
//! * Another server, e.g. a CRAN or Bioconductor mirror, has no snapshots.
//!   A source package is at `src/contrib/<file>`, or in
//!   `src/contrib/Archive/<package>/` once it is not current. macOS and
//!   Windows binaries keep their `bin/` path. There are no Linux binaries,
//!   so a lock file with Linux binaries of the repository is an error.

use std::error::Error;

use crate::repos::detect::{describe, is_fixed_snapshot, DetectedRepo, RepoType};
use crate::repos::interpret_repos_args::{PkgReposArgs, ReposSetupArgs};
use crate::rproj::{LockRepository, RprojLock, RprojLockPackage, RprojLockTarget};

/// What a repository serves, for checking that `--with-repos <name>=<URL>`
/// replaces a repository with one of the same kind, see [`check_override`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RepoKind {
    /// CRAN: the built-in `cran`, a CRAN mirror, a CRAN or curated CRAN
    /// repository of Package Manager.
    Cran,
    /// Bioconductor: the built-in `bioc`, a Bioconductor mirror, a
    /// Bioconductor or curated Bioconductor repository of Package Manager.
    Bioc,
    /// A mixed repository of Package Manager, with CRAN and Git or local
    /// sources.
    Mixed,
    /// Anything else, only replaced by the same type.
    Other(RepoType),
}

impl RepoKind {
    /// The kind of a repository of type `rtype`. `flavor` is the
    /// `extended_flavor` of an `extended` repository.
    pub(crate) fn of_type(rtype: RepoType, flavor: Option<&str>) -> RepoKind {
        match rtype {
            RepoType::Cran
            | RepoType::PpmCran
            | RepoType::PpmCranExtendedOffline
            | RepoType::PpmCuratedCranExternal
            | RepoType::PpmCuratedCranExtendedOffline => RepoKind::Cran,
            RepoType::Bioc
            | RepoType::PpmBioc
            | RepoType::PpmBiocExtendedOffline
            | RepoType::PpmCuratedBiocExternal
            | RepoType::PpmCuratedBiocExtendedOffline => RepoKind::Bioc,
            RepoType::PpmMixedCranExternal | RepoType::PpmMixedCranExtendedOffline => {
                RepoKind::Mixed
            }
            RepoType::Extended if flavor == Some("cran") => RepoKind::Cran,
            RepoType::Extended if flavor == Some("bioc") => RepoKind::Bioc,
            t => RepoKind::Other(t),
        }
    }

    /// The kind of a built-in entry without a URL, `cran` or `bioc`.
    pub(crate) fn of_builtin(name: &str) -> Option<RepoKind> {
        if name.eq_ignore_ascii_case(crate::rproj::CRAN_REPOSITORY_NAME) {
            Some(RepoKind::Cran)
        } else if name.eq_ignore_ascii_case(crate::rproj::BIOC_REPOSITORY_NAME) {
            Some(RepoKind::Bioc)
        } else {
            None
        }
    }

    fn describe(&self) -> String {
        match self {
            RepoKind::Cran => "a CRAN repository".to_string(),
            RepoKind::Bioc => "a Bioconductor repository".to_string(),
            RepoKind::Mixed => "a mixed Package Manager repository".to_string(),
            RepoKind::Other(t) => format!("a repository of type `{}`", t.as_str()),
        }
    }
}

/// Check that `--with-repos <name>=<url>`, detected as `new`, can replace
/// repository `name` of kind `old`: both must serve the same kind of
/// packages, see [`RepoKind`]. E.g. CRAN can be replaced by a CRAN mirror
/// or by a CRAN repository of Package Manager, but not by a Bioconductor
/// or an r-universe repository. `old` is `None` if its kind is not known,
/// then anything goes, with a warning.
pub(crate) fn check_override(
    name: &str,
    old: Option<RepoKind>,
    url: &str,
    new: &DetectedRepo,
) -> Result<(), Box<dyn Error>> {
    if new.repo_type == RepoType::Ppm || new.repo_type == RepoType::PpmSnapshot {
        bail!(
            "{} is a Package Manager server, give the URL of one of its repositories \
             for --with-repos {}=",
            url,
            name
        );
    }
    let Some(old) = old else {
        crate::output::OUTPUT.warn(&format!(
            "Cannot tell what kind of repository `{}` is, so rig cannot check that \
             {} serves the same kind of packages",
            name, url
        ));
        return Ok(());
    };
    let kind = RepoKind::of_type(new.repo_type, new.extended_flavor.as_deref());
    if kind == old {
        return Ok(());
    }
    let unreachable = new.repo_type == RepoType::CranLike && !new.notes.is_empty();
    if unreachable {
        bail!(
            "Cannot use {} for repository `{}`, it did not respond, so rig cannot \
             check that it is {}",
            url,
            name,
            old.describe()
        );
    }
    bail!(
        "Cannot use {} for repository `{}`: `{}` is {}, but {} is {}",
        url,
        name,
        name,
        old.describe(),
        url,
        kind.describe()
    );
}

/// Where a repository of the lock file is moved to.
#[derive(Debug, Clone, PartialEq)]
enum NewServer {
    /// A Package Manager repository, `<base>/<repo>`, and its snapshot, for
    /// a URL that had none.
    Ppm { url: String, snapshot: String },
    /// Any other server, at `url`.
    Plain { url: String },
}

/// Whether `d` is a repository of Package Manager, with a name, so it serves
/// Package Manager's paths below `<ppm_base>/<ppm_repo>`.
fn ppm_repo_url(d: &DetectedRepo) -> Option<String> {
    if !d.repo_type.as_str().starts_with("ppm") {
        return None;
    }
    let (base, repo) = (d.ppm_base.as_deref()?, d.ppm_repo.as_deref()?);
    Some(format!("{}/{}", base.trim_end_matches('/'), repo))
}

/// The URL prefixes, with a trailing `/`, of the download URLs of the lock
/// file repository `repo`. The built-in `cran` and `bioc` entries without
/// a URL download from P3M, or from CRAN and the Bioconductor mirror with
/// `extend = false`.
fn old_prefixes(repo: &LockRepository) -> Vec<String> {
    let p3m = crate::repos::feed::P3M_DOWNLOAD_URL;
    let mut out = match repo.url.as_deref() {
        None if repo.is_cran() => vec![
            format!("{}/cran", p3m),
            "https://cloud.r-project.org".to_string(),
        ],
        None if repo.is_bioc() => {
            vec![format!("{}/bioconductor", p3m), crate::repos::bioc_mirror()]
        }
        None => vec![],
        Some(url) => {
            let url = url.trim_end_matches('/');
            let ppm = repo.repo_type.and_then(|t| ppm_repo_url(&describe(url, t)));
            vec![ppm.unwrap_or_else(|| url.to_string())]
        }
    };
    for p in out.iter_mut() {
        *p = format!("{}/", p.trim_end_matches('/'));
    }
    out
}

/// The new server at `url`, of type `d`.
fn new_server(url: &str, d: &DetectedRepo) -> NewServer {
    match ppm_repo_url(d) {
        Some(repo) => NewServer::Ppm {
            url: repo,
            snapshot: d.snapshot.clone().unwrap_or_else(|| "latest".to_string()),
        },
        None => NewServer::Plain {
            url: url.trim_end_matches('/').to_string(),
        },
    }
}

/// Whether `s` is a snapshot segment of a Package Manager URL.
fn is_snapshot(s: &str) -> bool {
    s == "latest" || is_fixed_snapshot(s)
}

/// The URLs of `tail`, the path of a download URL of `pkg` below the
/// repository it was locked from, on the server `to`.
fn rewrite_tail(
    pkg: &RprojLockPackage,
    tail: &str,
    to: &NewServer,
) -> Result<Vec<String>, Box<dyn Error>> {
    let (path, query) = match tail.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (tail, None),
    };
    let segs: Vec<&str> = path.split('/').collect();
    let linux = segs.first() == Some(&"__linux__");
    let pos = if linux { 2 } else { 0 };
    let has_snapshot = segs.len() > pos + 1 && is_snapshot(segs[pos]);

    match to {
        NewServer::Ppm { url, snapshot } => {
            // A URL of a Package Manager repository keeps its path. One of
            // another server, e.g. `src/contrib/<file>`, gets the snapshot.
            let path = if has_snapshot || linux {
                path.to_string()
            } else {
                format!("{}/{}", snapshot, path)
            };
            let query = query.map(|q| format!("?{}", q)).unwrap_or_default();
            Ok(vec![format!("{}/{}{}", url, path, query)])
        }
        NewServer::Plain { url } => {
            let rest = if has_snapshot {
                segs[pos + 1..].join("/")
            } else {
                segs[pos..].join("/")
            };
            let mac_or_win = rest.starts_with("bin/macosx/") || rest.starts_with("bin/windows/");
            if linux || rest.starts_with("bin/linux/") || (pkg.binary && !mac_or_win) {
                bail!(
                    "{} {} is a Linux binary, {} has no Linux binaries. Use the URL \
                     of a Package Manager repository, or a lock file without Linux \
                     binaries.",
                    pkg.package,
                    pkg.version,
                    url
                );
            }
            if mac_or_win {
                return Ok(vec![format!("{}/{}", url, rest)]);
            }
            let Some((dir, file)) = rest.split_once("src/contrib/") else {
                return Ok(vec![format!("{}/{}", url, rest)]);
            };
            let file = file.rsplit('/').next().unwrap_or(file);
            Ok(vec![
                format!("{}/{}src/contrib/{}", url, dir, file),
                format!(
                    "{}/{}src/contrib/Archive/{}/{}",
                    url, dir, pkg.package, file
                ),
            ])
        }
    }
}

/// The new download URLs of `pkg`, if any of its URLs is below one of
/// `prefixes`. Its other sources that are not HTTP URLs, e.g. the git
/// source of an r-universe package, are kept, after the new URLs.
fn rewrite_package(
    pkg: &RprojLockPackage,
    prefixes: &[String],
    to: &NewServer,
) -> Result<Option<Vec<String>>, Box<dyn Error>> {
    let mut urls: Vec<String> = vec![];
    for s in &pkg.sources {
        let Some(tail) = prefixes.iter().find_map(|p| s.strip_prefix(p.as_str())) else {
            continue;
        };
        for u in rewrite_tail(pkg, tail, to)? {
            if !urls.contains(&u) {
                urls.push(u);
            }
        }
    }
    if urls.is_empty() {
        return Ok(None);
    }
    let http = |s: &str| s.starts_with("http://") || s.starts_with("https://");
    urls.extend(pkg.sources.iter().filter(|s| !http(s)).cloned());
    Ok(Some(urls))
}

/// Check the repository arguments of a frozen sync: only `<name>=<URL>`
/// items of `--with-repos`. The new URLs, by name.
fn frozen_overrides(over: &PkgReposArgs) -> Result<&[(String, String)], Box<dyn Error>> {
    let ok = match &over.setup {
        ReposSetupArgs::Default {
            whitelist,
            blacklist,
        } => whitelist.is_empty() && blacklist.is_empty(),
        ReposSetupArgs::Empty { .. } => false,
    };
    if !ok {
        bail!(
            "When installing from a lock file as it is, --with-repos only takes \
             <name>=<URL> items, for repositories of the lock file, and \
             --without-repos does not work"
        );
    }
    Ok(&over.urls)
}

/// A package of a lock file target that the new server of its repository
/// does not have, e.g. a Linux binary on a CRAN mirror. Only an error if it
/// is installed, see [`Unavailable::check`]: a lock file has the targets of
/// other platforms, too.
#[derive(Debug, Clone, PartialEq)]
pub struct Unavailable {
    pub r_version: String,
    pub platform: String,
    pub package: String,
    pub message: String,
}

impl Unavailable {
    /// Fail if one of the packages `packages` of `target` is in
    /// `unavailable`.
    pub fn check(
        unavailable: &[Unavailable],
        target: &RprojLockTarget,
        packages: &[RprojLockPackage],
    ) -> Result<(), Box<dyn Error>> {
        let found = unavailable.iter().find(|u| {
            u.r_version == target.r_version
                && u.platform == target.platform
                && packages.iter().any(|p| p.package == u.package)
        });
        match found {
            Some(u) => bail!("{}", u.message),
            None => Ok(()),
        }
    }
}

/// Download the packages of the repositories of `lock` named in `over`
/// from their new URLs, see the module documentation. The repositories of
/// the lock file get the new URLs too, so the project environment installs
/// from them as well. The packages that the new servers do not have lose
/// their URLs, and are returned.
pub fn override_lock_repositories(
    lock: &mut RprojLock,
    over: &PkgReposArgs,
) -> Result<Vec<Unavailable>, Box<dyn Error>> {
    let mut unavailable = vec![];
    for (name, url) in frozen_overrides(over)? {
        let d = crate::repos::repo_types::resolve_repo(url, None);
        unavailable.extend(override_lock_repository(lock, name, url, &d)?);
    }
    Ok(unavailable)
}

/// [`override_lock_repositories`] for one repository, `name`, with the new
/// URL `url` of type `d`.
fn override_lock_repository(
    lock: &mut RprojLock,
    name: &str,
    url: &str,
    d: &DetectedRepo,
) -> Result<Vec<Unavailable>, Box<dyn Error>> {
    let repos = &mut lock.tool.rig.repositories;
    let Some(repo) = repos.iter_mut().find(|r| r.name.eq_ignore_ascii_case(name)) else {
        let names: Vec<&str> = repos.iter().map(|r| r.name.as_str()).collect();
        bail!(
            "Repository `{}` of --with-repos is not a repository of the lock file, \
             those are: {}",
            name,
            names.join(", ")
        );
    };
    // The type of a repository with a URL is in the lock file, if rig
    // knew it.
    let old_kind = match repo.url {
        None => RepoKind::of_builtin(&repo.name),
        // Not if it is `extended`: the lock file does not say whether that
        // is CRAN or Bioconductor.
        Some(_) => repo
            .repo_type
            .filter(|t| *t != RepoType::Extended)
            .map(|t| RepoKind::of_type(t, None)),
    };
    check_override(name, old_kind, url, d)?;
    let prefixes = old_prefixes(repo);
    let to = new_server(url, d);
    let mut changed = 0;
    let mut unavailable = vec![];
    for target in lock.targets.iter_mut() {
        for pkg in target.packages.iter_mut() {
            match rewrite_package(pkg, &prefixes, &to) {
                Ok(Some(sources)) => pkg.sources = sources,
                Ok(None) => continue,
                Err(e) => {
                    pkg.sources.clear();
                    unavailable.push(Unavailable {
                        r_version: target.r_version.clone(),
                        platform: target.platform.clone(),
                        package: pkg.package.clone(),
                        message: e.to_string(),
                    });
                }
            }
            changed += 1;
        }
    }
    if changed == 0 {
        crate::output::OUTPUT.warn(&format!(
            "No package of the lock file comes from repository `{}`",
            name
        ));
    }
    let repo = lock
        .tool
        .rig
        .repositories
        .iter_mut()
        .find(|r| r.name.eq_ignore_ascii_case(name))
        .expect("found above");
    *repo = LockRepository {
        name: repo.name.clone(),
        url: Some(url.trim_end_matches('/').to_string()),
        repo_type: Some(d.repo_type),
        extend: repo.extend,
        explicit: repo.explicit,
        ..Default::default()
    };
    Ok(unavailable)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rproj::{RprojLockOptions, RprojLockTool};
    use std::collections::HashMap;

    fn pkg(name: &str, binary: bool, sources: &[&str]) -> RprojLockPackage {
        RprojLockPackage {
            package: name.to_string(),
            version: "1.0.0".to_string(),
            binary,
            platform: if binary { "x" } else { "source" }.to_string(),
            dependencies: vec![],
            metadata: HashMap::new(),
            sources: sources.iter().map(|s| s.to_string()).collect(),
            target: "t".to_string(),
            groups: vec!["main".to_string()],
            extra_groups: vec![],
            is_project: false,
            repository: None,
            system_requirements: None,
            os_type: None,
        }
    }

    fn lock(repos: Vec<LockRepository>, packages: Vec<RprojLockPackage>) -> RprojLock {
        RprojLock {
            version: 1,
            tool: RprojLockTool {
                rig: RprojLockOptions {
                    repositories: repos,
                    ..Default::default()
                },
            },
            targets: vec![RprojLockTarget {
                r_version: "4.5.2".to_string(),
                platform: "x".to_string(),
                direct_dependencies: vec![],
                bioc_version: None,
                packages,
            }],
        }
    }

    fn builtin(name: &str) -> LockRepository {
        LockRepository {
            name: name.to_string(),
            ..Default::default()
        }
    }

    fn sources(lock: &RprojLock, i: usize) -> Vec<&str> {
        lock.targets[0].packages[i]
            .sources
            .iter()
            .map(|s| s.as_str())
            .collect()
    }

    const PPM: &str = "https://ppm.acme.com/cran/latest";

    fn ppm() -> DetectedRepo {
        describe(PPM, RepoType::PpmCran)
    }

    fn mirror() -> DetectedRepo {
        describe("https://cran.acme.com/", RepoType::Cran)
    }

    #[test]
    fn p3m_cran_to_ppm() {
        let mut l = lock(
            vec![builtin("bioc"), builtin("cran")],
            vec![
                pkg(
                    "cli",
                    false,
                    &["https://p3m.dev/cran/2026-04-10/src/contrib/cli_1.0.0.tar.gz"],
                ),
                pkg(
                    "pak",
                    true,
                    &["https://p3m.dev/cran/2026-04-10/bin/macosx/big-sur-arm64/contrib/4.5/pak_1.0.0.tgz"],
                ),
                pkg(
                    "fs",
                    true,
                    &["https://p3m.dev/cran/__linux__/jammy/2026-04-10/src/contrib/fs_1.0.0.tar.gz?r_version=4.5&arch=x86_64"],
                ),
                pkg(
                    "limma",
                    false,
                    &["https://p3m.dev/bioconductor/2025-04-17/packages/3.22/bioc/src/contrib/limma_1.0.0.tar.gz"],
                ),
            ],
        );
        override_lock_repository(&mut l, "CRAN", PPM, &ppm()).unwrap();
        assert_eq!(
            sources(&l, 0),
            vec!["https://ppm.acme.com/cran/2026-04-10/src/contrib/cli_1.0.0.tar.gz"]
        );
        assert_eq!(
            sources(&l, 1),
            vec!["https://ppm.acme.com/cran/2026-04-10/bin/macosx/big-sur-arm64/contrib/4.5/pak_1.0.0.tgz"]
        );
        assert_eq!(
            sources(&l, 2),
            vec!["https://ppm.acme.com/cran/__linux__/jammy/2026-04-10/src/contrib/fs_1.0.0.tar.gz?r_version=4.5&arch=x86_64"]
        );
        // Another repository is left alone.
        assert_eq!(
            sources(&l, 3),
            vec!["https://p3m.dev/bioconductor/2025-04-17/packages/3.22/bioc/src/contrib/limma_1.0.0.tar.gz"]
        );
        let cran = &l.tool.rig.repositories[1];
        assert_eq!(cran.name, "cran");
        assert_eq!(cran.url.as_deref(), Some(PPM));
        assert_eq!(cran.repo_type, Some(RepoType::PpmCran));
        assert_eq!(cran.metadata, None);
    }

    #[test]
    fn p3m_cran_to_a_cran_mirror() {
        let mut l = lock(
            vec![builtin("cran")],
            vec![
                pkg(
                    "cli",
                    false,
                    &["https://p3m.dev/cran/2026-04-10/src/contrib/cli_1.0.0.tar.gz"],
                ),
                pkg(
                    "pak",
                    true,
                    &["https://p3m.dev/cran/2026-04-10/bin/windows/contrib/4.5/pak_1.0.0.zip"],
                ),
            ],
        );
        override_lock_repository(&mut l, "cran", "https://cran.acme.com/", &mirror()).unwrap();
        assert_eq!(
            sources(&l, 0),
            vec![
                "https://cran.acme.com/src/contrib/cli_1.0.0.tar.gz",
                "https://cran.acme.com/src/contrib/Archive/cli/cli_1.0.0.tar.gz",
            ]
        );
        assert_eq!(
            sources(&l, 1),
            vec!["https://cran.acme.com/bin/windows/contrib/4.5/pak_1.0.0.zip"]
        );
        assert_eq!(
            l.tool.rig.repositories[0].url.as_deref(),
            Some("https://cran.acme.com")
        );
    }

    #[test]
    fn a_linux_binary_needs_ppm() {
        for url in [
            "https://p3m.dev/cran/__linux__/jammy/2026-04-10/src/contrib/fs_1.0.0.tar.gz?r_version=4.5",
            "https://p3m.dev/cran/2026-04-10/bin/linux/jammy-x86_64/4.5/src/contrib/fs_1.0.0.tar.gz",
        ] {
            let mut l = lock(
                vec![builtin("cran")],
                vec![pkg("fs", true, &[url]), pkg("cli", true, &[])],
            );
            let unavailable =
                override_lock_repository(&mut l, "cran", "https://cran.acme.com", &mirror())
                    .unwrap();
            assert_eq!(unavailable.len(), 1);
            assert!(sources(&l, 0).is_empty());
            // Only an error if the package is installed.
            let target = &l.targets[0];
            let err = Unavailable::check(&unavailable, target, &target.packages).unwrap_err();
            assert!(err.to_string().contains("Linux binary"), "{}", err);
            assert!(Unavailable::check(&unavailable, target, &target.packages[1..]).is_ok());
            let other = RprojLockTarget {
                platform: "other".to_string(),
                ..target.clone()
            };
            assert!(Unavailable::check(&unavailable, &other, &other.packages).is_ok());
        }
    }

    #[test]
    fn p3m_bioc_to_a_bioc_mirror() {
        let mut l = lock(
            vec![builtin("bioc"), builtin("cran")],
            vec![pkg(
                "limma",
                false,
                &["https://p3m.dev/bioconductor/2025-04-17/packages/3.22/bioc/src/contrib/limma_1.0.0.tar.gz"],
            )],
        );
        let d = describe("https://bioc.acme.com", RepoType::Bioc);
        override_lock_repository(&mut l, "bioc", "https://bioc.acme.com", &d).unwrap();
        assert_eq!(
            sources(&l, 0),
            vec![
                "https://bioc.acme.com/packages/3.22/bioc/src/contrib/limma_1.0.0.tar.gz",
                "https://bioc.acme.com/packages/3.22/bioc/src/contrib/Archive/limma/limma_1.0.0.tar.gz",
            ]
        );
    }

    #[test]
    fn ppm_to_ppm_keeps_transactions_and_mirror_urls_are_dropped() {
        let old = LockRepository {
            repo_type: Some(RepoType::PpmCuratedCranExternal),
            transaction: Some(63),
            snapshot_url: Some("https://old.acme.com/cc/63".to_string()),
            ..LockRepository {
                name: "cc".to_string(),
                url: Some("https://old.acme.com/cc/latest".to_string()),
                ..Default::default()
            }
        };
        let mut l = lock(
            vec![old],
            vec![pkg(
                "cli",
                false,
                &[
                    "https://old.acme.com/cc/63/src/contrib/cli_1.0.0.tar.gz",
                    "https://old.acme.com/cc/63/src/contrib/Archive/cli/cli_1.0.0.tar.gz",
                ],
            )],
        );
        let url = "https://new.acme.com/cc/latest";
        let d = describe(url, RepoType::PpmCuratedCranExternal);
        override_lock_repository(&mut l, "cc", url, &d).unwrap();
        assert_eq!(
            sources(&l, 0),
            vec![
                "https://new.acme.com/cc/63/src/contrib/cli_1.0.0.tar.gz",
                "https://new.acme.com/cc/63/src/contrib/Archive/cli/cli_1.0.0.tar.gz",
            ]
        );
        let repo = &l.tool.rig.repositories[0];
        assert_eq!(repo.transaction, None);
        assert_eq!(repo.snapshot_url, None);
    }

    #[test]
    fn a_cran_mirror_to_ppm_gets_a_snapshot() {
        let acme = LockRepository {
            repo_type: Some(RepoType::Cran),
            ..LockRepository {
                name: "acme".to_string(),
                url: Some("https://cran.acme.com/".to_string()),
                ..Default::default()
            }
        };
        let mut l = lock(
            vec![acme],
            vec![pkg(
                "cli",
                false,
                &["https://cran.acme.com/src/contrib/cli_1.0.0.tar.gz"],
            )],
        );
        override_lock_repository(&mut l, "acme", PPM, &ppm()).unwrap();
        assert_eq!(
            sources(&l, 0),
            vec!["https://ppm.acme.com/cran/latest/src/contrib/cli_1.0.0.tar.gz"]
        );
    }

    #[test]
    fn git_fallbacks_are_kept() {
        let ru = LockRepository {
            repo_type: Some(RepoType::RUniverse),
            ..LockRepository {
                name: "rlib".to_string(),
                url: Some("https://r-lib.r-universe.dev".to_string()),
                ..Default::default()
            }
        };
        let git = "git+https://github.com/r-lib/cli#commit=abc";
        let mut l = lock(
            vec![ru],
            vec![pkg(
                "cli",
                false,
                &[
                    "https://r-lib.r-universe.dev/src/contrib/cli_1.0.0.tar.gz",
                    git,
                ],
            )],
        );
        let url = "https://mirror.acme.com/rlib";
        let d = describe(url, RepoType::RUniverse);
        override_lock_repository(&mut l, "rlib", url, &d).unwrap();
        assert_eq!(
            sources(&l, 0),
            vec![
                "https://mirror.acme.com/rlib/src/contrib/cli_1.0.0.tar.gz",
                "https://mirror.acme.com/rlib/src/contrib/Archive/cli/cli_1.0.0.tar.gz",
                git,
            ]
        );
    }

    #[test]
    fn overrides_must_serve_the_same_kind_of_packages() {
        let typed = |name: &str, url: &str, t: RepoType| LockRepository {
            repo_type: Some(t),
            ..LockRepository {
                name: name.to_string(),
                url: Some(url.to_string()),
                ..Default::default()
            }
        };
        let repos = vec![
            builtin("bioc"),
            builtin("cran"),
            typed(
                "cc",
                "https://ppm.acme.com/cc/latest",
                RepoType::PpmCuratedCranExternal,
            ),
            typed("git", "https://ppm.acme.com/git/latest", RepoType::PpmGit),
            typed("odd", "https://odd.acme.com", RepoType::Extended),
            LockRepository {
                name: "unknown".to_string(),
                url: Some("https://x.acme.com".to_string()),
                ..Default::default()
            },
        ];
        let run = |name: &str, url: &str, t: RepoType| {
            let mut l = lock(repos.clone(), vec![]);
            override_lock_repository(&mut l, name, url, &describe(url, t))
                .map(|_| ())
                .map_err(|e| e.to_string())
        };
        run("cran", PPM, RepoType::PpmCran).unwrap();
        run("cran", "https://cran.x.com", RepoType::Cran).unwrap();
        run(
            "cran",
            "https://ppm.x.com/cc/latest",
            RepoType::PpmCuratedCranExtendedOffline,
        )
        .unwrap();
        run("cc", "https://cran.x.com", RepoType::Cran).unwrap();
        run("bioc", "https://bioc.x.com", RepoType::Bioc).unwrap();
        run("git", "https://ppm.x.com/git/latest", RepoType::PpmGit).unwrap();
        // Unknown kinds are not checked.
        run("odd", "https://y.com", RepoType::CranLike).unwrap();
        run("unknown", "https://y.com", RepoType::RUniverse).unwrap();

        let err = run("cran", "https://bioc.x.com", RepoType::Bioc).unwrap_err();
        assert!(err.contains("is a CRAN repository"), "{}", err);
        assert!(run("bioc", PPM, RepoType::PpmCran).is_err());
        assert!(run("cc", "https://y.com", RepoType::CranLike).is_err());
        assert!(run("git", "https://ppm.x.com/local/latest", RepoType::PpmLocal).is_err());
        assert!(run(
            "cran",
            "https://ppm.x.com/mixed/latest",
            RepoType::PpmMixedCranExternal
        )
        .is_err());
        // A URL that does not respond cannot be checked.
        let mut d = describe("https://nope.invalid", RepoType::CranLike);
        d.notes.push("did not respond".to_string());
        let mut l = lock(repos.clone(), vec![]);
        let err = override_lock_repository(&mut l, "cran", "https://nope.invalid", &d)
            .unwrap_err()
            .to_string();
        assert!(err.contains("did not respond"), "{}", err);
    }

    #[test]
    fn bad_arguments() {
        let mut l = lock(vec![builtin("cran")], vec![]);
        let err = override_lock_repository(&mut l, "nope", PPM, &ppm()).unwrap_err();
        assert!(err
            .to_string()
            .contains("not a repository of the lock file"));

        let root = describe("https://ppm.acme.com", RepoType::Ppm);
        let err =
            override_lock_repository(&mut l, "cran", "https://ppm.acme.com", &root).unwrap_err();
        assert!(err.to_string().contains("one of its repositories"));

        let args = |with: &[&str], without: Option<&str>| {
            let mut argv = vec!["test".to_string()];
            argv.extend(with.iter().map(|w| format!("--with-repos={}", w)));
            if let Some(w) = without {
                argv.push(w.to_string());
            }
            let m = clap::Command::new("test")
                .args(crate::args::proj_repos_args())
                .try_get_matches_from(argv)
                .unwrap();
            crate::repos::interpret_repos_args::interpret_pkg_repos_args(&m)
                .unwrap()
                .unwrap()
        };
        assert!(frozen_overrides(&args(&["cran=https://x.com"], None)).is_ok());
        assert!(frozen_overrides(&args(&["cran"], None)).is_err());
        assert!(frozen_overrides(&args(&[], Some("--without-repos=cran"))).is_err());
        assert!(frozen_overrides(&args(&[], Some("--without-repos"))).is_err());
    }
}
