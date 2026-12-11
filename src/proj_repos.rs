//! The package repositories of a `rig proj` project.
//!
//! A project solves from the repositories of its `rproj.toml`, never from the
//! repositories of an R installation or of the rig configuration: the
//! built-in CRAN (P3M's metadata) and Bioconductor repositories, and the
//! repositories of its `[[repository]]` entries, see
//! [`crate::rproj::Repository`]. The `--with-repos` and `--without-repos`
//! arguments change them for one command.
//!
//! How rig reads a repository with a URL depends on its type, see
//! [`crate::repos::protocol`]. The type is declared with `type`, or it is
//! detected, see [`ProjRepos::resolve_types`].

use std::collections::BTreeMap;
use std::error::Error;

use crate::lock_repos::{check_override, RepoKind};
use crate::repos::detect::{describe, DetectedRepo, RepoType};
use crate::repos::feed::{BiocSetting, CranlikeRepo, MetadataFeed, PkgRepo, RepoFilter, RepoId};
use crate::repos::interpret_repos_args::{PkgReposArgs, ReposSetupArgs};
use crate::repos::protocol::repos_for;
use crate::repos::repo_types::resolve_repo;
use crate::rproj::{LockRepository, Repository, Rproj, BIOC_REPOSITORY_NAME, CRAN_REPOSITORY_NAME};

/// The repositories of a solve, and the dependencies pinned to them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ProjRepos {
    /// Every repository, in order of precedence, including the ones that are
    /// turned off. The built-in repositories are always here: the ones the
    /// manifest does not list come last, Bioconductor first, so it wins a
    /// tie with CRAN.
    entries: Vec<Repository>,
    /// Package name to the name of the repository it is pinned to.
    pins: BTreeMap<String, String>,
    /// The repositories with a URL, by lowercase name, with their type, see
    /// [`ProjRepos::resolve_types`].
    types: BTreeMap<String, DetectedRepo>,
}

/// CRAN, for the built-in `cran` entry with `extend = false`.
const CRAN_URL: &str = "https://cloud.r-project.org";

/// A Bioconductor version for [`ProjRepos::locked_repository_fits`], which
/// does not know the version of the target. Only the names and kinds of the
/// repositories matter there, not their URLs.
const ANY_BIOC_VERSION: &str = "0.0";

impl Default for ProjRepos {
    fn default() -> Self {
        ProjRepos::new(&[], BTreeMap::new())
    }
}

/// Whether `rtype` is a curated PPM CRAN repository.
fn is_curated_cran(rtype: RepoType) -> bool {
    matches!(
        rtype,
        RepoType::PpmCuratedCranExternal | RepoType::PpmCuratedCranExtendedOffline
    )
}

/// Whether `rtype` is a curated PPM Bioconductor repository.
fn is_curated_bioc(rtype: RepoType) -> bool {
    matches!(
        rtype,
        RepoType::PpmCuratedBiocExternal | RepoType::PpmCuratedBiocExtendedOffline
    )
}

/// Whether `rtype` is a curated PPM CRAN or Bioconductor repository.
fn is_curated(rtype: RepoType) -> bool {
    is_curated_cran(rtype) || is_curated_bioc(rtype)
}

/// The newest transaction of the curated repository `d`, to lock it at:
/// its last transaction for CRAN, see [`crate::repos::curated::transaction`],
/// the newest one of all of its releases for Bioconductor, see
/// [`crate::repos::curated::bioc_lock_transaction`].
fn latest_curated_transaction(d: &DetectedRepo) -> Result<i64, Box<dyn Error>> {
    let (Some(base), Some(name)) = (&d.ppm_base, &d.ppm_repo) else {
        bail!("Not a PPM repository: {}", d.url);
    };
    if is_curated_bioc(d.repo_type) {
        return crate::repos::curated::bioc_lock_transaction(base.trim_end_matches('/'), name);
    }
    let Some(mut curated) = crate::repos::protocol::curated_repo(d, None) else {
        bail!("Not a PPM repository: {}", d.url);
    };
    curated.snapshot = None;
    crate::repos::curated::latest_transaction(&curated)
}

/// Whether a PPM repository is at `latest`.
fn at_latest(d: &DetectedRepo) -> bool {
    d.snapshot.as_deref().is_none_or(|s| s == "latest")
}

/// The transaction of the curated PPM repository `repo`, detected as `d`,
/// and its URL at that transaction, for the lock file. `None` for other
/// repositories, and if the transaction cannot be found out.
///
/// A repository at `latest` in the manifest, at the transaction of the lock
/// file (see [`ProjRepos::resolve_types`]), keeps that transaction. Other
/// repositories at `latest` are locked at their newest transaction, see
/// [`latest_curated_transaction`]. A curated CRAN repository at a fixed
/// snapshot is at the transaction of its snapshot, see
/// [`crate::repos::curated::transaction`]. A curated Bioconductor
/// repository at a fixed transaction id is at that id, each of its releases
/// at its last transaction up to it; at a pinned snapshot it has no single
/// transaction.
fn curated_snapshot(repo: &Repository, d: &DetectedRepo) -> Option<(i64, String)> {
    if !is_curated(d.repo_type) {
        return None;
    }
    let configured = describe(repo.url.as_deref()?, d.repo_type);
    let fixed = d.snapshot.as_deref().and_then(|s| s.parse::<i64>().ok());
    let found = match fixed {
        // At the transaction of the lock file.
        Some(t) if at_latest(&configured) => Ok(t),
        Some(t) if is_curated_bioc(d.repo_type) => Ok(t),
        None if at_latest(d) => latest_curated_transaction(d),
        _ if is_curated_bioc(d.repo_type) => return None,
        _ => crate::repos::curated::transaction(&crate::repos::protocol::curated_repo(d, None)?),
    };
    let tran = match found {
        Ok(t) => t,
        Err(e) => {
            log::debug!("Cannot find the transaction of {}: {}", d.url, e);
            return None;
        }
    };
    Some((tran, snapshot_url(d, tran)?))
}

/// The URL of the PPM repository `d` at transaction `tran`.
fn snapshot_url(d: &DetectedRepo, tran: i64) -> Option<String> {
    let (Some(base), Some(name)) = (&d.ppm_base, &d.ppm_repo) else {
        return None;
    };
    let distro = d
        .distro
        .as_ref()
        .map(|x| format!("/__linux__/{}", x))
        .unwrap_or_default();
    Some(format!(
        "{}/{}{}/{}",
        base.trim_end_matches('/'),
        name,
        distro,
        tran
    ))
}

/// The type to resolve a repository with, for its type `locked` in the lock
/// file. An offline type in the lock file is the online type, so that rig
/// checks again whether the extended metadata can be reached, after the
/// detected type expires from the cache, see
/// [`crate::repos::repo_types::OFFLINE_CACHE_TTL`]. A declared offline type
/// in `rproj.toml` is kept.
fn recheck_offline(locked: RepoType) -> RepoType {
    match locked {
        RepoType::PpmCranExtendedOffline => RepoType::PpmCran,
        RepoType::PpmBiocExtendedOffline => RepoType::PpmBioc,
        RepoType::PpmCuratedCranExtendedOffline => RepoType::PpmCuratedCranExternal,
        RepoType::PpmCuratedBiocExtendedOffline => RepoType::PpmCuratedBiocExternal,
        RepoType::PpmMixedCranExtendedOffline => RepoType::PpmMixedCranExternal,
        t => t,
    }
}

impl ProjRepos {
    /// The repositories `repos`, in this order, with the built-in ones
    /// added if they are not listed, and the dependency pins `pins`.
    pub fn new(repos: &[Repository], pins: BTreeMap<String, String>) -> ProjRepos {
        let mut entries = repos.to_vec();
        for name in [BIOC_REPOSITORY_NAME, CRAN_REPOSITORY_NAME] {
            if !entries.iter().any(|r| r.name.eq_ignore_ascii_case(name)) {
                entries.push(Repository::builtin(name));
            }
        }
        ProjRepos {
            entries,
            pins,
            types: BTreeMap::new(),
        }
    }

    /// The repositories `repos` and the pins `pins`, with the repositories
    /// of a private Package Manager instance `instance`, see
    /// [`crate::repos::instance::project_repositories`]. The built-in `cran`
    /// and `bioc` entries are the instance's, also if `repos` lists them,
    /// e.g. to turn one off, unless `repos` gives them a `url`. The
    /// instance's repositories that `repos` does not list come after the
    /// ones of `repos`, in the order of `instance`.
    pub fn with_instance(
        repos: &[Repository],
        pins: BTreeMap<String, String>,
        instance: &[Repository],
    ) -> ProjRepos {
        let mut entries = repos.to_vec();
        for entry in entries
            .iter_mut()
            .filter(|e| e.is_builtin() && e.url.is_none())
        {
            if let Some(i) = instance
                .iter()
                .find(|i| i.name.eq_ignore_ascii_case(&entry.name))
            {
                entry.url = i.url.clone();
                entry.repo_type = i.repo_type;
            }
        }
        for i in instance {
            if !entries.iter().any(|e| e.name.eq_ignore_ascii_case(&i.name)) {
                entries.push(i.clone());
            }
        }
        ProjRepos::new(&entries, pins)
    }

    /// [`ProjRepos::with_instance`] with the configured private Package
    /// Manager instance, if any, [`ProjRepos::new`] otherwise.
    fn configured(
        repos: &[Repository],
        pins: BTreeMap<String, String>,
    ) -> Result<ProjRepos, Box<dyn Error>> {
        Ok(
            match crate::repos::instance::configured_project_repositories()? {
                Some(instance) => ProjRepos::with_instance(repos, pins, &instance),
                None => ProjRepos::new(repos, pins),
            },
        )
    }

    /// The repositories and pins of a single manifest.
    pub fn from_manifest(manifest: &Rproj) -> Result<ProjRepos, Box<dyn Error>> {
        ProjRepos::configured(&manifest.repository, manifest.repository_pins()?)
    }

    /// The repositories of the project in `root`, after the `--with-repos`
    /// and `--without-repos` arguments in `args`, if any.
    pub fn for_args(
        manifest: &Rproj,
        args: &clap::ArgMatches,
    ) -> Result<ProjRepos, Box<dyn Error>> {
        let mut repos = ProjRepos::from_manifest(manifest)?;
        if let Some(over) = crate::repos::interpret_repos_args::interpret_pkg_repos_args(args)? {
            repos.apply_args(&over)?;
        }
        repos.check()?;
        repos.resolve_types(&[]);
        Ok(repos)
    }

    /// Find out the type of every repository with a URL that is on: the
    /// declared `type`, or the one in the lock file's repositories `locked`
    /// for the same name and URL, or detect it. Without this, a repository
    /// without a declared type is a plain CRAN-like repository.
    pub fn resolve_types(&mut self, locked: &[crate::rproj::LockRepository]) {
        let mut types = BTreeMap::new();
        for repo in self.enabled() {
            let Some(url) = repo.url.as_deref() else {
                continue;
            };
            let url = url.trim_end_matches('/');
            let lock_entry = locked.iter().find(|l| {
                l.name.eq_ignore_ascii_case(&repo.name)
                    && l.url.as_deref().map(|u| u.trim_end_matches('/')) == Some(url)
            });
            let from_lock = lock_entry.and_then(|l| l.repo_type).map(recheck_offline);
            let mut detected = resolve_repo(url, repo.repo_type.or(from_lock));
            // A curated repository at `latest` is at the transaction of the
            // lock file, or else at its newest transaction, so that the whole
            // solve, and the lock file, is at the same transaction.
            if is_curated(detected.repo_type) && at_latest(&detected) {
                let tran = match lock_entry.and_then(|l| l.transaction) {
                    Some(t) => Some(t),
                    None => latest_curated_transaction(&detected)
                        .map_err(|e| log::debug!("Cannot find the transaction of {}: {}", url, e))
                        .ok(),
                };
                if let Some(tran) = tran {
                    detected.snapshot = Some(tran.to_string());
                    if let Some(u) = snapshot_url(&detected, tran) {
                        detected.url = u;
                    }
                }
            }
            if detected.curated_mode.is_none() {
                detected.curated_mode = lock_entry.and_then(|l| l.curated_mode);
            }
            types.insert(repo.name.to_lowercase(), detected);
        }
        self.types = types;
    }

    /// The curated PPM repositories at `latest` in the manifest that
    /// [`ProjRepos::resolve_types`] kept at the transaction of the lock
    /// file, while PPM has a newer one: `(name, locked, latest)`.
    pub fn newer_curated_snapshots(&self) -> Vec<(String, i64, i64)> {
        let mut newer = vec![];
        for repo in self.enabled() {
            let Some(d) = self.types.get(&repo.name.to_lowercase()) else {
                continue;
            };
            let Some(url) = repo.url.as_deref() else {
                continue;
            };
            if !is_curated(d.repo_type) || at_latest(d) {
                continue;
            }
            if !at_latest(&describe(url, d.repo_type)) {
                continue;
            }
            let Some(locked) = d.snapshot.as_deref().and_then(|s| s.parse::<i64>().ok()) else {
                continue;
            };
            if let Ok(latest) = latest_curated_transaction(d) {
                if latest > locked {
                    newer.push((repo.name.clone(), locked, latest));
                }
            }
        }
        newer
    }

    /// Set the type of repository `name`, instead of
    /// [`ProjRepos::resolve_types`].
    #[cfg(test)]
    pub fn set_type(&mut self, name: &str, repo: DetectedRepo) {
        self.types.insert(name.to_lowercase(), repo);
    }

    /// The repository with a URL `repo`, with its type.
    fn detected(&self, repo: &Repository) -> DetectedRepo {
        if let Some(d) = self.types.get(&repo.name.to_lowercase()) {
            return d.clone();
        }
        let url = repo.url.as_deref().unwrap_or_default();
        describe(url, repo.repo_type.unwrap_or(RepoType::CranLike))
    }

    /// The repositories of a solve for the entry `repo`, with Bioconductor
    /// release `bioc_version`.
    ///
    /// A solve has one feed of extended metadata for CRAN and one for each
    /// Bioconductor release. If another repository that is on has the same
    /// feed, but downloads its files from another repository, e.g. a curated
    /// Bioconductor repository of a private Package Manager next to its full
    /// Bioconductor repository, then only one of them uses the feed: the
    /// built-in `cran` or `bioc` entry, or else the first one. The others are
    /// read from their `PACKAGES` files, see [`ProjRepos::without_feed`].
    fn repos_of(&self, repo: &Repository, bioc_version: Option<&str>) -> Vec<PkgRepo> {
        let own = self.own_repos_of(repo, bioc_version);
        let shared = own.iter().any(|r| match r {
            PkgRepo::Extended(feed) => !self.owns_feed(repo, feed, bioc_version),
            PkgRepo::Cranlike(_) => false,
        });
        if shared {
            self.without_feed(repo, bioc_version)
        } else {
            own
        }
    }

    /// Whether `repo` uses `feed`, one of its feeds, see
    /// [`ProjRepos::repos_of`].
    fn owns_feed(
        &self,
        repo: &Repository,
        feed: &MetadataFeed,
        bioc_version: Option<&str>,
    ) -> bool {
        let users: Vec<&Repository> = self
            .enabled()
            .filter(|r| {
                self.own_repos_of(r, bioc_version).iter().any(|o| {
                    matches!(o, PkgRepo::Extended(f) if f.repo == feed.repo && f.files != feed.files)
                })
            })
            .collect();
        if users.is_empty() {
            return true;
        }
        let mut candidates: Vec<&Repository> = users.clone();
        candidates.push(repo);
        let owner = candidates
            .iter()
            .filter(|r| r.is_builtin())
            .min_by_key(|r| self.position(r))
            .or_else(|| candidates.iter().min_by_key(|r| self.position(r)));
        owner.is_some_and(|o| o.name.eq_ignore_ascii_case(&repo.name))
    }

    /// The position of `repo` in the precedence order.
    fn position(&self, repo: &Repository) -> usize {
        self.entries
            .iter()
            .position(|r| r.name.eq_ignore_ascii_case(&repo.name))
            .unwrap_or(usize::MAX)
    }

    /// The repositories of `repo` from its `PACKAGES` files, without
    /// extended metadata. The repositories below it, e.g. the `BioCsoft`
    /// repository of a Bioconductor repository, are prefixed with its name,
    /// e.g. `curated-bioc-BioCsoft`.
    fn without_feed(&self, repo: &Repository, bioc_version: Option<&str>) -> Vec<PkgRepo> {
        let Some(_) = repo.url else {
            return vec![];
        };
        repos_for(&repo.name, &self.detected(repo), false, bioc_version)
            .into_iter()
            .map(|r| match r {
                PkgRepo::Cranlike(c) if c.name != repo.name => PkgRepo::Cranlike(CranlikeRepo {
                    protocol: c.protocol,
                    ppm: c.ppm.clone(),
                    vulns: c.vulns.clone(),
                    blocks: c.blocks.clone(),
                    ..CranlikeRepo::new(&format!("{}-{}", repo.name, c.name), &c.url)
                }),
                r => r,
            })
            .collect()
    }

    /// The repositories of a solve for the entry `repo`, on its own, see
    /// [`ProjRepos::repos_of`].
    fn own_repos_of(&self, repo: &Repository, bioc_version: Option<&str>) -> Vec<PkgRepo> {
        let extend = repo.is_extended();
        // A built-in entry with a URL, from `rproj.toml`, `--with-repos` or
        // a private Package Manager instance (see `with_instance`), is read
        // like any other repository with a URL.
        if repo.url.is_some() {
            repos_for(&repo.name, &self.detected(repo), extend, bioc_version)
        } else if repo.is_cran() {
            if extend {
                vec![PkgRepo::Extended(MetadataFeed::cran())]
            } else {
                vec![PkgRepo::Cranlike(CranlikeRepo::new(
                    CRAN_REPOSITORY_NAME,
                    CRAN_URL,
                ))]
            }
        } else if repo.is_bioc() {
            let mirror = DetectedRepo::new(&crate::repos::bioc_mirror(), RepoType::Bioc);
            repos_for(BIOC_REPOSITORY_NAME, &mirror, extend, bioc_version)
        } else {
            // A repository without a URL is built-in, see `check_repositories`.
            vec![]
        }
    }

    /// Replace the dependency pins, e.g. with the pins of every workspace
    /// member.
    pub fn set_pins(&mut self, pins: BTreeMap<String, String>) {
        self.pins = pins;
    }

    fn find(&self, name: &str) -> Option<&Repository> {
        self.entries
            .iter()
            .find(|r| r.name.eq_ignore_ascii_case(name))
    }

    fn find_mut(&mut self, name: &str) -> Option<&mut Repository> {
        self.entries
            .iter_mut()
            .find(|r| r.name.eq_ignore_ascii_case(name))
    }

    /// The names of all repositories, for error messages.
    fn names(&self) -> String {
        self.entries
            .iter()
            .map(|r| r.name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }

    /// Apply `--with-repos` and `--without-repos`. A repository name turns a
    /// repository on or off, a bare `--without-repos` turns every repository
    /// off that `--with-repos` does not name. A new repository given by URL
    /// comes first, before the project's own. `name=URL` for a repository of
    /// the project, also `cran` or `bioc`, gives it this URL instead, and
    /// turns it on.
    ///
    /// The new URL of a repository must serve the same kind of packages, see
    /// [`crate::lock_repos::check_override`], e.g. `cran` can be a CRAN
    /// mirror or a CRAN repository of Package Manager.
    pub fn apply_args(&mut self, over: &PkgReposArgs) -> Result<(), Box<dyn Error>> {
        self.apply_args_with(over, crate::repos::repo_types::resolve_repo)
    }

    /// [`ProjRepos::apply_args`], with `detect` to find out the type of a
    /// repository at a URL.
    fn apply_args_with(
        &mut self,
        over: &PkgReposArgs,
        detect: impl Fn(&str, Option<RepoType>) -> DetectedRepo,
    ) -> Result<(), Box<dyn Error>> {
        let (whitelist, blacklist): (&[String], &[String]) = match &over.setup {
            ReposSetupArgs::Default {
                whitelist,
                blacklist,
            } => (whitelist, blacklist),
            ReposSetupArgs::Empty { whitelist } => (whitelist, &[]),
        };
        if let Some((name, _)) = over
            .urls
            .iter()
            .find(|(n, _)| blacklist.iter().any(|b| b.eq_ignore_ascii_case(n)))
        {
            bail!(
                "Repository `{}` is both in --with-repos and --without-repos",
                name
            );
        }
        for name in whitelist.iter().chain(blacklist.iter()) {
            if self.find(name).is_none() {
                bail!(
                    "Unknown repository `{}`, the repositories of the project are: {}",
                    name,
                    self.names()
                );
            }
        }
        if over.is_empty_base() {
            for repo in self.entries.iter_mut() {
                repo.enabled = Some(false);
            }
        }
        for name in blacklist {
            if let Some(repo) = self.find_mut(name) {
                repo.enabled = Some(false);
            }
        }
        for name in whitelist {
            if let Some(repo) = self.find_mut(name) {
                repo.enabled = Some(true);
            }
        }

        // A repository that the project already has, e.g. `cran`, keeps its
        // name, place and settings, and gets the new URL, so its pins and
        // `--without-repos` still refer to it. Its type is detected again,
        // see `resolve_types`, the old one belongs to the old URL.
        let mut first: Vec<Repository> = vec![];
        for (name, url) in &over.urls {
            let url = url.trim_end_matches('/');
            if let Some(repo) = self.find_mut(name) {
                let same_url = repo
                    .url
                    .as_deref()
                    .is_some_and(|u| u.trim_end_matches('/') == url);
                if !same_url {
                    let old = match repo.url.as_deref() {
                        None => RepoKind::of_builtin(&repo.name),
                        // Unknown if the old URL does not respond.
                        Some(u) => {
                            let d = detect(u, repo.repo_type);
                            let unreachable =
                                d.repo_type == RepoType::CranLike && !d.notes.is_empty();
                            (!unreachable).then(|| {
                                RepoKind::of_type(d.repo_type, d.extended_flavor.as_deref())
                            })
                        }
                    };
                    check_override(name, old, url, &detect(url, None))?;
                    repo.url = Some(url.to_string());
                    repo.repo_type = None;
                }
                repo.enabled = Some(true);
                continue;
            }
            first.push(Repository::at_url(name, url));
        }
        first.append(&mut self.entries);
        self.entries = first;
        Ok(())
    }

    /// Check that at least one repository is on, and that every pin names a
    /// repository that is on.
    pub fn check(&self) -> Result<(), Box<dyn Error>> {
        if !self.entries.iter().any(|r| r.is_enabled()) {
            bail!("All repositories are turned off, there is nothing to solve from");
        }
        for (pkg, name) in &self.pins {
            match self.find(name) {
                None => bail!(
                    "Dependency `{}` is pinned to repository `{}`, which is not a \
                     repository of the project, those are: {}",
                    pkg,
                    name,
                    self.names()
                ),
                Some(repo) if !repo.is_enabled() => bail!(
                    "Dependency `{}` is pinned to repository `{}`, which is turned off",
                    pkg,
                    name
                ),
                Some(_) => {}
            }
        }
        Ok(())
    }

    /// The repositories that are on, in order of precedence.
    pub fn enabled(&self) -> impl Iterator<Item = &Repository> {
        self.entries.iter().filter(|r| r.is_enabled())
    }

    /// Whether and which Bioconductor release to use. `RIG_BIOCONDUCTOR`
    /// turns Bioconductor off for every project. With the built-in `bioc`
    /// entry off, a solve still has a Bioconductor release if another
    /// repository that is on needs one, e.g. a curated Bioconductor
    /// repository of Package Manager, see [`ProjRepos::needs_bioc_version`].
    pub fn bioc_setting(&self) -> BiocSetting {
        let mut setting = BiocSetting::default();
        if let Some(repo) = self.find(BIOC_REPOSITORY_NAME) {
            let others = self
                .enabled()
                .any(|r| r.url.is_some() && self.needs_bioc_version(r));
            setting.enabled = setting.enabled && (repo.is_enabled() || others);
            setting.version = repo.version.clone();
        }
        setting
    }

    /// Whether the repository `repo`, with a URL, is a Bioconductor
    /// repository without a release in its URL, so it needs the release of
    /// the solve.
    fn needs_bioc_version(&self, repo: &Repository) -> bool {
        let d = self.detected(repo);
        let bioc = matches!(
            d.repo_type,
            RepoType::Bioc
                | RepoType::PpmBioc
                | RepoType::PpmBiocExtendedOffline
                | RepoType::PpmCuratedBiocExternal
                | RepoType::PpmCuratedBiocExtendedOffline
        );
        bioc && d.bioc_version.is_none() && d.bioc_subrepo.is_none()
    }

    /// The repository ids of `repo` in a solve with Bioconductor release
    /// `bioc_version`. None for Bioconductor without a release.
    fn repo_ids(&self, repo: &Repository, bioc_version: Option<&str>) -> Vec<RepoId> {
        self.repos_of(repo, bioc_version)
            .iter()
            .map(|r| r.repo_id())
            .collect()
    }

    /// The repositories of a solve with Bioconductor release
    /// `bioc_version`, see [`ProjRepos::bioc_setting`], in order. If two
    /// entries give the same repository, e.g. a CRAN mirror and the built-in
    /// CRAN, the first one wins. A CRAN feed other than P3M's, e.g. the own
    /// metadata of a PPM CRAN repository, always replaces the built-in one,
    /// see [`PkgRepo::one_cran_feed`].
    pub fn pkg_repos(&self, bioc_version: Option<&str>) -> Vec<PkgRepo> {
        let mut out: Vec<PkgRepo> = vec![];
        for repo in self.enabled().flat_map(|r| self.repos_of(r, bioc_version)) {
            if !out.iter().any(|o| o.repo_id() == repo.repo_id()) {
                out.push(repo);
            }
        }
        PkgRepo::one_cran_feed(out)
    }

    /// The pins and the explicit repositories of a solve with Bioconductor
    /// release `bioc_version`.
    pub fn repo_filter(&self, bioc_version: Option<&str>) -> RepoFilter {
        let mut filter = RepoFilter::default();
        for (pkg, name) in &self.pins {
            let ids = self
                .find(name)
                .map(|repo| self.repo_ids(repo, bioc_version))
                .unwrap_or_default();
            filter.pins.insert(pkg.clone(), ids);
        }
        for repo in self.enabled().filter(|r| r.is_explicit()) {
            filter.explicit.extend(self.repo_ids(repo, bioc_version));
        }
        filter
    }

    /// The repositories to record in the lock file, the ones that are on, in
    /// order of precedence, see
    /// [`crate::rproj::RprojLockOptions::repositories`]. The built-in ones
    /// have the URL of their extended metadata, unless it is turned off. The
    /// others have their type, if it is known.
    pub fn lock_repositories(&self) -> Vec<LockRepository> {
        self.enabled()
            .map(|repo| {
                let extended = repo.is_extended();
                let builtin = repo.url.is_none();
                let (name, metadata, repo_type) = if builtin && repo.is_cran() {
                    (
                        CRAN_REPOSITORY_NAME.to_string(),
                        extended.then(MetadataFeed::cran_metadata_url),
                        None,
                    )
                } else if builtin && repo.is_bioc() {
                    (
                        BIOC_REPOSITORY_NAME.to_string(),
                        extended.then(MetadataFeed::bioc_metadata_url),
                        None,
                    )
                } else {
                    let repo_type = self
                        .types
                        .get(&repo.name.to_lowercase())
                        .map(|d| d.repo_type)
                        .or(repo.repo_type);
                    (repo.name.clone(), None, repo_type)
                };
                let detected = repo
                    .url
                    .as_ref()
                    .and_then(|_| self.types.get(&repo.name.to_lowercase()));
                let curated = detected.and_then(|d| curated_snapshot(repo, d));
                LockRepository {
                    name,
                    url: repo.url.clone(),
                    metadata,
                    repo_type,
                    extend: repo.extend,
                    explicit: repo.is_explicit(),
                    curated_mode: detected.and_then(|d| d.curated_mode),
                    transaction: curated.as_ref().map(|c| c.0),
                    snapshot_url: curated.map(|c| c.1),
                }
            })
            .collect()
    }

    /// Whether the package of a lock file entry with repository `locked`
    /// (see [`crate::rproj::RprojLockPackage::repository`]) is where the pins
    /// say, if `package` is pinned, or not in an explicit repository, if it
    /// is not.
    pub fn locked_repository_fits(&self, package: &str, locked: Option<&str>) -> bool {
        let is = |repo: &Repository| -> bool {
            self.repos_of(repo, Some(ANY_BIOC_VERSION))
                .iter()
                .any(|r| match r.repo_id() {
                    // A CRAN feed of a configured repository also has the
                    // versions that do not come from CRAN, recorded under
                    // the name of the repository, see
                    // `RPackageRegistry::lock_repository`.
                    RepoId::Cran => {
                        let name = match r {
                            PkgRepo::Extended(feed) => feed.name.as_deref(),
                            PkgRepo::Cranlike(_) => None,
                        };
                        locked.is_none() || (name.is_some() && locked == name)
                    }
                    RepoId::Bioc(_) => locked.is_some_and(|l| l.starts_with("bioc/")),
                    RepoId::Cranlike { name, .. } => locked == Some(name.as_str()),
                })
        };
        match self.pins.get(package) {
            Some(name) => self.find(name).is_some_and(is),
            None => !self.enabled().filter(|r| r.is_explicit()).any(is),
        }
    }
}

/// For tests: use the public Package Manager, whatever
/// `PACKAGEMANAGER_ADDRESS` or the `ppm-address` config key of the machine
/// say, so the default repositories of a project are the built-in ones, see
/// [`ProjRepos::from_manifest`]. Setting the variable to the public instance,
/// instead of removing it, also overrides the config key.
#[cfg(test)]
pub(crate) fn use_public_ppm() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| std::env::set_var("PACKAGEMANAGER_ADDRESS", "https://p3m.dev"));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repos::feed::CranlikeProtocol;

    #[test]
    fn locked_offline_types_are_checked_again() {
        assert_eq!(
            recheck_offline(RepoType::PpmCranExtendedOffline),
            RepoType::PpmCran
        );
        assert_eq!(
            recheck_offline(RepoType::PpmBiocExtendedOffline),
            RepoType::PpmBioc
        );
        assert_eq!(
            recheck_offline(RepoType::PpmCuratedCranExtendedOffline),
            RepoType::PpmCuratedCranExternal
        );
        assert_eq!(
            recheck_offline(RepoType::PpmCuratedBiocExtendedOffline),
            RepoType::PpmCuratedBiocExternal
        );
        assert_eq!(
            recheck_offline(RepoType::PpmMixedCranExtendedOffline),
            RepoType::PpmMixedCranExternal
        );
        assert_eq!(recheck_offline(RepoType::PpmOther), RepoType::PpmOther);
    }

    fn args(with: &[&str], without: &[&str]) -> PkgReposArgs {
        let mut argv: Vec<String> = vec!["test".to_string()];
        for w in with {
            argv.push(format!("--with-repos={}", w));
        }
        for w in without {
            if w.is_empty() {
                argv.push("--without-repos".to_string());
            } else {
                argv.push(format!("--without-repos={}", w));
            }
        }
        let cmd = clap::Command::new("test").args(crate::args::proj_repos_args());
        let m = cmd.try_get_matches_from(argv).unwrap();
        crate::repos::interpret_repos_args::interpret_pkg_repos_args(&m)
            .unwrap()
            .unwrap()
    }

    fn names(repos: &ProjRepos) -> Vec<String> {
        repos.enabled().map(|r| r.name.clone()).collect()
    }

    fn acme() -> Repository {
        Repository::at_url("acme", "https://cran.acme.com/")
    }

    fn typed(name: &str, url: &str, rtype: RepoType) -> Repository {
        Repository {
            repo_type: Some(rtype),
            ..Repository::at_url(name, url)
        }
    }

    fn feed_mirror(repo: &PkgRepo) -> Option<String> {
        match repo {
            PkgRepo::Extended(f) => f.mirror.clone(),
            PkgRepo::Cranlike(_) => panic!("not a feed: {:?}", repo),
        }
    }

    #[test]
    fn a_cran_mirror_is_the_cran_feed() {
        let mirror = typed("acme", "https://cran.acme.com/", RepoType::Cran);
        let repos = ProjRepos::new(&[mirror], BTreeMap::new());
        let pkg = repos.pkg_repos(None);
        // The mirror and the built-in CRAN are the same feed, the first wins.
        assert_eq!(pkg, vec![PkgRepo::Extended(MetadataFeed::cran())]);
        assert_eq!(
            feed_mirror(&pkg[0]).as_deref(),
            Some("https://cran.acme.com")
        );

        // A package of the CRAN feed, `repository` is not set in the lock
        // file, is in the mirror.
        let mut pins = BTreeMap::new();
        pins.insert("cli".to_string(), "acme".to_string());
        let mut repos = repos;
        repos.set_pins(pins);
        assert!(repos.locked_repository_fits("cli", None));
        assert!(!repos.locked_repository_fits("cli", Some("acme")));
        assert_eq!(repos.repo_filter(None).pins["cli"], vec![RepoId::Cran]);

        let lock = repos.lock_repositories();
        assert_eq!(lock[0].repo_type, Some(RepoType::Cran));
        assert_eq!(lock[2].name, "cran");
        assert_eq!(lock[2].repo_type, None);
    }

    #[test]
    fn extend_false_gives_cranlike_repos() {
        let mut mirror = typed("acme", "https://cran.acme.com", RepoType::Cran);
        mirror.extend = Some(false);
        let mut cran = Repository::builtin("cran");
        cran.extend = Some(false);
        let mut bioc = Repository::builtin("bioc");
        bioc.extend = Some(false);
        let repos = ProjRepos::new(&[mirror, bioc, cran], BTreeMap::new());
        let ids: Vec<String> = repos
            .pkg_repos(Some("3.22"))
            .iter()
            .map(|r| r.repo_id().to_string())
            .collect();
        assert_eq!(
            ids,
            vec![
                "acme",
                "BioCsoft",
                "BioCann",
                "BioCexp",
                "BioCworkflows",
                "BioCbooks",
                "cran"
            ]
        );
        let lock = repos.lock_repositories();
        assert_eq!(lock[0].extend, Some(false));
        assert_eq!(lock[1].metadata, None);
        assert_eq!(lock[2].metadata, None);

        // A package pinned to Bioconductor may come from any of its
        // repositories.
        let mut pins = BTreeMap::new();
        pins.insert("limma".to_string(), "bioc".to_string());
        let mut repos = repos;
        repos.set_pins(pins);
        assert_eq!(repos.repo_filter(Some("3.22")).pins["limma"].len(), 5);
        assert!(repos.locked_repository_fits("limma", Some("BioCann")));
        assert!(!repos.locked_repository_fits("limma", Some("acme")));
    }

    #[test]
    fn detected_types_are_used() {
        let mut repos = ProjRepos::new(
            &[Repository::at_url("rlib", "https://r-lib.r-universe.dev")],
            BTreeMap::new(),
        );
        // Without a type, a plain CRAN-like repository.
        match &repos.pkg_repos(None)[0] {
            PkgRepo::Cranlike(r) => assert_eq!(r.protocol, CranlikeProtocol::Cran),
            other => panic!("{:?}", other),
        }
        repos.set_type(
            "rlib",
            DetectedRepo::new("https://r-lib.r-universe.dev", RepoType::RUniverse),
        );
        match &repos.pkg_repos(None)[0] {
            PkgRepo::Cranlike(r) => assert_eq!(r.protocol, CranlikeProtocol::RUniverse),
            other => panic!("{:?}", other),
        }
        assert_eq!(
            repos.lock_repositories()[0].repo_type,
            Some(RepoType::RUniverse)
        );
    }

    #[test]
    fn a_curated_repository_keeps_the_transaction_of_the_lock() {
        use crate::repos::detect::CuratedMode;
        // A declared offline type needs no detection.
        let url = "http://127.0.0.1:1/cc/latest";
        let entry = Repository {
            repo_type: Some(RepoType::PpmCuratedCranExtendedOffline),
            ..Repository::at_url("cc", url)
        };
        let mut repos = ProjRepos::new(std::slice::from_ref(&entry), BTreeMap::new());
        let locked = vec![LockRepository {
            name: "cc".to_string(),
            url: Some(url.to_string()),
            repo_type: Some(RepoType::PpmCuratedCranExtendedOffline),
            curated_mode: Some(CuratedMode::Strict),
            transaction: Some(63),
            snapshot_url: Some("http://127.0.0.1:1/cc/63".to_string()),
            ..Default::default()
        }];
        repos.resolve_types(&locked);
        let d = repos.detected(&entry);
        assert_eq!(d.snapshot.as_deref(), Some("63"));
        assert_eq!(d.url, "http://127.0.0.1:1/cc/63");
        assert_eq!(d.curated_mode, Some(CuratedMode::Strict));
        let lock = &repos.lock_repositories()[0];
        assert_eq!(lock.url.as_deref(), Some(url));
        assert_eq!(lock.transaction, Some(63));
        assert_eq!(
            lock.snapshot_url.as_deref(),
            Some("http://127.0.0.1:1/cc/63")
        );
        assert_eq!(lock.curated_mode, Some(CuratedMode::Strict));

        // Another URL does not keep it.
        let other = Repository {
            url: Some("http://127.0.0.1:1/cc2/latest".to_string()),
            ..entry.clone()
        };
        let mut repos = ProjRepos::new(std::slice::from_ref(&other), BTreeMap::new());
        repos.resolve_types(&locked);
        assert_eq!(repos.detected(&other).snapshot.as_deref(), Some("latest"));
    }

    #[test]
    fn a_curated_repository_at_a_fixed_transaction_is_not_overridden() {
        let url = "http://127.0.0.1:1/cc/__linux__/jammy/60";
        let entry = Repository {
            repo_type: Some(RepoType::PpmCuratedCranExtendedOffline),
            ..Repository::at_url("cc", url)
        };
        let mut repos = ProjRepos::new(std::slice::from_ref(&entry), BTreeMap::new());
        let locked = vec![LockRepository {
            name: "cc".to_string(),
            url: Some(url.to_string()),
            transaction: Some(63),
            ..Default::default()
        }];
        repos.resolve_types(&locked);
        let d = repos.detected(&entry);
        assert_eq!(d.snapshot.as_deref(), Some("60"));
        assert_eq!(d.distro.as_deref(), Some("jammy"));
        assert_eq!(
            snapshot_url(&d, 60).as_deref(),
            Some("http://127.0.0.1:1/cc/__linux__/jammy/60")
        );
    }

    #[test]
    fn a_mixed_ppm_repository_locks_its_non_cran_packages() {
        let url = "http://localhost:4242/all/latest";
        let mut repos = ProjRepos::new(&[Repository::at_url("ppm", url)], BTreeMap::new());
        let mut d = describe(url, RepoType::PpmCran);
        d.metadata = Some("http://localhost:4242/all".to_string());
        repos.set_type("ppm", d);
        let mut pins = BTreeMap::new();
        pins.insert("cli".to_string(), "ppm".to_string());
        repos.set_pins(pins);

        // The feed of the repository replaces CRAN's, and has its name.
        let pkg = repos.pkg_repos(None);
        let PkgRepo::Extended(feed) = &pkg[0] else {
            panic!("not a feed: {:?}", pkg[0]);
        };
        assert_eq!(feed.repo, RepoId::Cran);
        assert_eq!(feed.name.as_deref(), Some("ppm"));

        // A CRAN package of it has no repository in the lock file, a GitHub
        // package has the name of the repository.
        assert!(repos.locked_repository_fits("cli", None));
        assert!(repos.locked_repository_fits("cli", Some("ppm")));
        assert!(!repos.locked_repository_fits("cli", Some("acme")));
    }

    #[test]
    fn locked_types_are_reused_for_the_same_url() {
        let mut repos = ProjRepos::new(
            &[Repository::at_url("acme", "https://cran.acme.com/")],
            BTreeMap::new(),
        );
        let locked = vec![LockRepository {
            name: "ACME".to_string(),
            url: Some("https://cran.acme.com".to_string()),
            repo_type: Some(RepoType::Cran),
            ..Default::default()
        }];
        // A type from the lock file needs no detection.
        repos.resolve_types(&locked);
        assert!(matches!(repos.pkg_repos(None)[0], PkgRepo::Extended(_)));
    }

    #[test]
    fn builtin_repositories_are_added_last() {
        let repos = ProjRepos::new(&[acme()], BTreeMap::new());
        assert_eq!(names(&repos), vec!["acme", "bioc", "cran"]);
        let mut cran_first = Repository::builtin("CRAN");
        cran_first.enabled = Some(true);
        let repos = ProjRepos::new(&[cran_first, acme()], BTreeMap::new());
        assert_eq!(names(&repos), vec!["CRAN", "acme", "bioc"]);
    }

    /// A private Package Manager with a mixed CRAN + git repository `all`,
    /// a `cran` repository, a Bioconductor repository and a curated
    /// Bioconductor repository.
    fn instance() -> Vec<Repository> {
        vec![
            typed(
                "ppm-cran",
                "https://ppm.acme.com/cran/latest",
                RepoType::PpmCran,
            ),
            typed(
                "curated-bioc",
                "https://ppm.acme.com/curated-bioc/latest",
                RepoType::PpmBioc,
            ),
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
        ]
    }

    #[test]
    fn a_private_instance_replaces_the_builtin_repositories() {
        let repos = ProjRepos::with_instance(&[acme()], BTreeMap::new(), &instance());
        assert_eq!(
            names(&repos),
            vec!["acme", "ppm-cran", "curated-bioc", "bioc", "cran"]
        );

        let mut repos = repos;
        repos.set_type(
            "acme",
            describe("https://cran.acme.com", RepoType::CranLike),
        );
        let pkg = repos.pkg_repos(Some("3.22"));
        let cranlike = |name: &str, url: &str| RepoId::Cranlike {
            name: name.to_string(),
            url: url.to_string(),
        };
        let curated = |sub: &str, path: &str| {
            cranlike(
                &format!("curated-bioc-{}", sub),
                &format!(
                    "https://ppm.acme.com/curated-bioc/latest/packages/3.22/{}",
                    path
                ),
            )
        };
        assert_eq!(
            pkg.iter().map(|r| r.repo_id()).collect::<Vec<_>>(),
            vec![
                cranlike("acme", "https://cran.acme.com"),
                RepoId::Cran,
                // The curated repository is not dropped, the built-in `bioc`
                // has the Bioconductor feed, so it is read from its PACKAGES
                // files.
                curated("BioCsoft", "bioc"),
                curated("BioCann", "data/annotation"),
                curated("BioCexp", "data/experiment"),
                curated("BioCworkflows", "workflows"),
                curated("BioCbooks", "books"),
                RepoId::Bioc("3.22".to_string()),
                cranlike("cran", "https://ppm.acme.com/all/latest"),
            ]
        );
        // The CRAN and Bioconductor feeds download from the instance.
        let files = |r: &PkgRepo| match r {
            PkgRepo::Extended(f) => f.files.clone(),
            PkgRepo::Cranlike(_) => None,
        };
        assert_eq!(files(&pkg[1]).as_deref(), Some("https://ppm.acme.com/cran"));
        assert_eq!(
            files(&pkg[7]).as_deref(),
            Some("https://ppm.acme.com/bioconductor")
        );

        // The lock file has their URLs and types.
        let lock = repos.lock_repositories();
        let bioc = lock.iter().find(|r| r.name == "bioc").unwrap();
        assert_eq!(
            bioc.url.as_deref(),
            Some("https://ppm.acme.com/bioconductor/latest")
        );
        assert_eq!(bioc.repo_type, Some(RepoType::PpmBioc));
        assert_eq!(bioc.metadata, None);
    }

    #[test]
    fn a_private_instance_keeps_the_settings_of_the_builtin_entries() {
        let off = Repository::disabled("bioc");
        let repos = ProjRepos::with_instance(&[off], BTreeMap::new(), &instance());
        assert_eq!(names(&repos), vec!["ppm-cran", "curated-bioc", "cran"]);
        let bioc = repos.find("bioc").unwrap();
        assert_eq!(
            bioc.url.as_deref(),
            Some("https://ppm.acme.com/bioconductor/latest")
        );
        // Without `bioc`, the curated repository has the feed.
        let pkg = repos.pkg_repos(Some("3.22"));
        assert!(pkg
            .iter()
            .any(|r| r.repo_id() == RepoId::Bioc("3.22".to_string())));
    }

    #[test]
    fn all_repositories_are_recorded() {
        let lock = ProjRepos::default().lock_repositories();
        let names: Vec<&str> = lock.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["bioc", "cran"]);
        assert_eq!(lock[0].url, None);
        assert_eq!(
            lock[0].metadata.as_deref(),
            Some(MetadataFeed::bioc_metadata_url().as_str())
        );
        assert_eq!(
            lock[1].metadata.as_deref(),
            Some(MetadataFeed::cran_metadata_url().as_str())
        );

        let mut cran = Repository::builtin("CRAN");
        cran.enabled = Some(true);
        let repos = ProjRepos::new(&[cran, acme()], BTreeMap::new());
        let lock = repos.lock_repositories();
        let names: Vec<&str> = lock.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["cran", "acme", "bioc"]);
        assert_eq!(lock[1].url.as_deref(), Some("https://cran.acme.com/"));
        assert_eq!(lock[1].metadata, None);

        let mut off = Repository::builtin("bioc");
        off.enabled = Some(false);
        let lock = ProjRepos::new(&[off], BTreeMap::new()).lock_repositories();
        let names: Vec<&str> = lock.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, vec!["cran"]);
    }

    #[test]
    fn a_bioc_repository_keeps_bioconductor_on_without_the_builtin_entry() {
        let bioc_off = Repository {
            enabled: Some(false),
            version: Some("3.23".to_string()),
            ..Repository::builtin(BIOC_REPOSITORY_NAME)
        };
        let curated = |url: &str| Repository {
            repo_type: Some(RepoType::PpmCuratedBiocExtendedOffline),
            ..Repository::at_url("cb", url)
        };
        let on = |repos: &[Repository]| {
            let mut r = ProjRepos::new(repos, BTreeMap::new());
            r.resolve_types(&[]);
            r.bioc_setting()
        };

        // Off without another Bioconductor repository.
        let s = on(std::slice::from_ref(&bioc_off));
        assert!(!s.enabled);
        // On with a curated Bioconductor repository, with the version of
        // the `bioc` entry.
        let s = on(&[curated("http://127.0.0.1:1/cb/latest"), bioc_off.clone()]);
        assert_eq!(s.enabled, BiocSetting::default().enabled);
        assert_eq!(s.version.as_deref(), Some("3.23"));
        // Not if its URL has the release already.
        let s = on(&[
            curated("http://127.0.0.1:1/cb/latest/packages/3.23"),
            bioc_off.clone(),
        ]);
        assert!(!s.enabled);
        // Not for another repository.
        let plain = Repository {
            repo_type: Some(RepoType::CranLike),
            ..acme()
        };
        let s = on(&[plain, bioc_off]);
        assert!(!s.enabled);
    }

    #[test]
    fn turning_repositories_off_and_on() {
        let mut repos = ProjRepos::new(&[acme()], BTreeMap::new());
        repos.apply_args(&args(&[], &["cran,bioc"])).unwrap();
        assert_eq!(names(&repos), vec!["acme"]);
        repos.apply_args(&args(&["cran"], &[])).unwrap();
        assert_eq!(names(&repos), vec!["acme", "cran"]);

        let mut repos = ProjRepos::new(&[acme()], BTreeMap::new());
        repos
            .apply_args(&args(
                &["bioc", "rlib=https://r-lib.r-universe.dev/"],
                &[""],
            ))
            .unwrap();
        assert_eq!(names(&repos), vec!["rlib", "bioc"]);
        assert_eq!(
            repos.pkg_repos(Some("3.22")),
            vec![
                PkgRepo::Cranlike(CranlikeRepo::new("rlib", "https://r-lib.r-universe.dev")),
                PkgRepo::Extended(MetadataFeed::bioc("3.22")),
            ]
        );

        let mut repos = ProjRepos::default();
        repos.apply_args(&args(&[], &[""])).unwrap();
        assert!(repos.check().is_err());

        let mut repos = ProjRepos::default();
        let err = repos.apply_args(&args(&["nope"], &[])).unwrap_err();
        assert!(err.to_string().contains("Unknown repository `nope`"));

        // The same URL again keeps it in its place.
        let mut repos = ProjRepos::new(&[Repository::builtin("cran"), acme()], BTreeMap::new());
        repos
            .apply_args(&args(&["acme=https://cran.acme.com"], &[]))
            .unwrap();
        assert_eq!(names(&repos), vec!["cran", "acme", "bioc"]);
    }

    /// A detection for the tests, without the network: the type from the
    /// URL.
    fn fake_detect(url: &str, declared: Option<RepoType>) -> DetectedRepo {
        let rtype = declared.unwrap_or(if url.contains("/cran/") {
            RepoType::PpmCran
        } else if url.contains("/bioconductor/") {
            RepoType::PpmBioc
        } else if url.contains("bioc.") {
            RepoType::Bioc
        } else if url.contains("r-universe") {
            RepoType::RUniverse
        } else if url.contains("cran") {
            RepoType::Cran
        } else {
            RepoType::CranLike
        });
        describe(url.trim_end_matches('/'), rtype)
    }

    fn apply(repos: &mut ProjRepos, with: &[&str], without: &[&str]) -> Result<(), String> {
        repos
            .apply_args_with(&args(with, without), fake_detect)
            .map_err(|e| e.to_string())
    }

    #[test]
    fn overrides_must_serve_the_same_kind_of_packages() {
        let ok = |name: &str, url: &str| {
            let mut repos = ProjRepos::new(
                &[
                    typed("mirror", "https://cran.acme.com", RepoType::Cran),
                    typed(
                        "cc",
                        "https://ppm.acme.com/cc/latest",
                        RepoType::PpmCuratedCranExternal,
                    ),
                    typed("rlib", "https://r-lib.r-universe.dev", RepoType::RUniverse),
                ],
                BTreeMap::new(),
            );
            apply(&mut repos, &[&format!("{}={}", name, url)], &[])
        };
        // CRAN with a CRAN mirror or a CRAN repository of Package Manager,
        // and the other way around.
        ok("cran", "https://ppm.example.com/cran/latest").unwrap();
        ok("cran", "https://cran.example.com").unwrap();
        ok("mirror", "https://ppm.example.com/cran/latest").unwrap();
        ok("cc", "https://cran.example.com").unwrap();
        ok("bioc", "https://ppm.example.com/bioconductor/latest").unwrap();
        ok("bioc", "https://bioc.example.com").unwrap();
        ok("rlib", "https://other.r-universe.dev").unwrap();

        let err = ok("cran", "https://ppm.example.com/bioconductor/latest").unwrap_err();
        assert!(err.contains("`cran` is a CRAN repository"), "{}", err);
        assert!(err.contains("a Bioconductor repository"), "{}", err);
        assert!(ok("bioc", "https://cran.example.com").is_err());
        assert!(ok("cran", "https://r-lib.r-universe.dev").is_err());
        assert!(ok("rlib", "https://cran.example.com").is_err());
        assert!(ok("cran", "https://example.com/repo").is_err());

        // A new repository is not checked.
        ok("new", "https://r-lib.r-universe.dev").unwrap();
    }

    #[test]
    fn overriding_the_url_of_a_repository() {
        // Another URL replaces the URL, the place and the settings stay,
        // the type is detected again.
        let mut explicit = typed("acme", "https://cran.acme.com", RepoType::Cran);
        explicit.explicit = Some(true);
        let mut repos = ProjRepos::new(&[Repository::builtin("cran"), explicit], BTreeMap::new());
        apply(&mut repos, &["ACME=https://cran.other.com/"], &[]).unwrap();
        assert_eq!(names(&repos), vec!["cran", "acme", "bioc"]);
        let acme = repos.find("acme").unwrap();
        assert_eq!(acme.url.as_deref(), Some("https://cran.other.com"));
        assert_eq!(acme.repo_type, None);
        assert!(acme.is_explicit());

        // `cran` and `bioc` can have a URL, they keep their names, so pins
        // and `--without-repos` still work.
        let bioc = Repository {
            version: Some("3.22".to_string()),
            ..Repository::disabled("bioc")
        };
        let mut pins = BTreeMap::new();
        pins.insert("cli".to_string(), "cran".to_string());
        let mut repos = ProjRepos::new(&[bioc], pins);
        apply(
            &mut repos,
            &[
                "cran=https://ppm.acme.com/cran/latest",
                "bioc=https://ppm.acme.com/bioconductor/latest",
            ],
            &[],
        )
        .unwrap();
        repos.check().unwrap();
        assert_eq!(names(&repos), vec!["bioc", "cran"]);
        let bioc = repos.find("bioc").unwrap();
        assert_eq!(
            bioc.url.as_deref(),
            Some("https://ppm.acme.com/bioconductor/latest")
        );
        assert_eq!(bioc.version.as_deref(), Some("3.22"));
        assert_eq!(repos.bioc_setting().version.as_deref(), Some("3.22"));

        repos.set_type(
            "cran",
            describe("https://ppm.acme.com/cran/latest", RepoType::PpmCran),
        );
        let ppm_cran = repos.find("cran").unwrap().clone();
        assert_eq!(
            repos.repo_filter(None).pins["cli"],
            repos.repo_ids(&ppm_cran, None)
        );
        let lock = repos.lock_repositories();
        let cran = lock.iter().find(|r| r.name == "cran").unwrap();
        assert_eq!(
            cran.url.as_deref(),
            Some("https://ppm.acme.com/cran/latest")
        );
        assert_eq!(cran.repo_type, Some(RepoType::PpmCran));
        assert_eq!(cran.metadata, None);

        let mut repos = ProjRepos::default();
        let err = repos
            .apply_args(&args(&["cran=https://cran.acme.com"], &["CRAN"]))
            .unwrap_err();
        assert!(err.to_string().contains("both"), "{}", err);
    }

    #[test]
    fn a_builtin_url_beats_the_private_instance() {
        let cran = Repository::at_url("cran", "https://cran.example.com");
        let repos = ProjRepos::with_instance(&[cran], BTreeMap::new(), &instance());
        assert_eq!(
            repos.find("cran").unwrap().url.as_deref(),
            Some("https://cran.example.com")
        );
        assert_eq!(
            repos.find("bioc").unwrap().url.as_deref(),
            Some("https://ppm.acme.com/bioconductor/latest")
        );
    }

    #[test]
    fn pins_and_explicit_repositories() {
        let mut explicit = acme();
        explicit.explicit = Some(true);
        let mut pins = BTreeMap::new();
        pins.insert("cli".to_string(), "acme".to_string());
        pins.insert("limma".to_string(), "bioc".to_string());
        let repos = ProjRepos::new(&[explicit], pins);
        repos.check().unwrap();

        let acme_id = CranlikeRepo::new("acme", "https://cran.acme.com").repo_id();
        let filter = repos.repo_filter(Some("3.22"));
        assert_eq!(filter.pins["cli"], vec![acme_id.clone()]);
        assert_eq!(filter.pins["limma"], vec![RepoId::Bioc("3.22".to_string())]);
        assert!(filter.explicit.contains(&acme_id));
        // No Bioconductor release, no versions for limma.
        assert!(repos.repo_filter(None).pins["limma"].is_empty());

        assert!(repos.locked_repository_fits("cli", Some("acme")));
        assert!(!repos.locked_repository_fits("cli", None));
        assert!(repos.locked_repository_fits("limma", Some("bioc/3.22")));
        assert!(repos.locked_repository_fits("pak", None));
        assert!(!repos.locked_repository_fits("pak", Some("acme")));

        let mut pins = BTreeMap::new();
        pins.insert("cli".to_string(), "nope".to_string());
        let err = ProjRepos::new(&[], pins).check().unwrap_err();
        assert!(err.to_string().contains("not a repository of the project"));

        let mut off = Repository::builtin("cran");
        off.enabled = Some(false);
        let mut pins = BTreeMap::new();
        pins.insert("cli".to_string(), "cran".to_string());
        let err = ProjRepos::new(&[off], pins).check().unwrap_err();
        assert!(err.to_string().contains("turned off"));
    }
}
