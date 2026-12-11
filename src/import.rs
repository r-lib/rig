//! Generic utilities for converting other kinds of project configurations or
//! lockfiles into a rig project, e.g. `rig proj renv import`.

use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::path::PathBuf;

use clap::ArgMatches;
use log::debug;

use crate::hardcoded::HC_BIOC_VERSION_TO_R_VERSION;
use crate::output::OUTPUT;
use crate::pkgsource::git::{remote_ref_kind, RefKind};
use crate::proj::{
    check_project_conflicts, init_rvenv_files, proj_lock_locked_versions, read_existing_lock,
    GitSourceKey,
};
use crate::proj_repos::ProjRepos;
use crate::repos::cranlike_metadata::minor_r_version;
use crate::repos::detect::{DetectedRepo, RepoType};
use crate::repos::feed::{CranlikeProtocol, PkgRepo};
use crate::repos::protocol::repos_for;
use crate::repos::repo_types::resolve_repo;
use crate::rproj::{
    DepTable, Dependency, Repository, Rproj, BIOC_REPOSITORY_NAME, CRAN_REPOSITORY_NAME,
    RPROJ_MANIFEST_FILE,
};
use crate::solver::is_base_package;

/// Another tool's record of the packages of a project, e.g. `renv.lock`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImportedProject {
    /// The R version the packages were installed for, if known.
    pub r_version: Option<String>,
    /// The Bioconductor release the packages were installed from, if any.
    pub bioc_version: Option<String>,
    /// The repositories that the record lists, in order.
    pub repositories: Vec<ImportedRepo>,
    /// The packages, in any order.
    pub packages: Vec<ImportedPackage>,
}

/// An imported repository.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ImportedRepo {
    pub name: String,
    pub url: String,
    /// Whether it is one of the Bioconductor repositories that the packages
    /// from Bioconductor come from, with no telling which package from which.
    pub bioconductor: bool,
}

/// An imported package and its source.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportedPackage {
    pub name: String,
    pub version: String,
    pub source: ImportedSource,
}

/// Where an imported package was installed from.
#[derive(Debug, Clone, PartialEq)]
pub enum ImportedSource {
    /// A package repository.
    Repository(Option<ImportedRepoRef>),
    /// Bioconductor.
    Bioconductor(Option<ImportedRepoRef>),
    /// A git remote.
    Git(ImportedGit),
    /// Somewhere else, e.g. a URL or a local file.
    Other,
}

/// The repository a package was installed from.
#[derive(Debug, Clone, PartialEq)]
pub enum ImportedRepoRef {
    /// The repository of this name, e.g. one that the record lists.
    Named(String),
    /// The repository at this URL, which the record may not list, with a
    /// name for it if it does not.
    Url { url: String, name: Option<String> },
}

impl ImportedRepoRef {
    /// The repository `reference`, a name or a URL. `name` is a name for it
    /// if it is a URL, unless `name` is a URL too.
    pub fn new(reference: &str, name: Option<&str>) -> ImportedRepoRef {
        if is_url(reference) {
            ImportedRepoRef::Url {
                url: reference.to_string(),
                name: name.filter(|n| !is_url(n)).map(str::to_string),
            }
        } else {
            ImportedRepoRef::Named(reference.to_string())
        }
    }
}

/// The names that R tools record for CRAN, and for Posit Package Manager's
/// CRAN, for packages installed from there.
pub const CRAN_NAMES: [&str; 4] = ["CRAN", "RSPM", "PPM", "P3M"];

/// The name that R tools give Bioconductor's software repository, e.g.
/// `BiocManager::repositories()`.
const BIOC_SOFTWARE_NAME: &str = "BioCsoft";

/// The names that R tools give the Bioconductor repositories that have no
/// software packages, e.g. annotation or experiment data.
const BIOC_OTHER_NAMES: [&str; 4] = ["BioCann", "BioCexp", "BioCworkflows", "BioCbooks"];

/// Whether `name` is a name that R tools take for Bioconductor.
pub fn is_bioc_repository_name(name: &str) -> bool {
    name.eq_ignore_ascii_case("bioc") || name.eq_ignore_ascii_case("bioconductor")
}

/// Where an [`ImportedGit`] remote is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportedGitKind {
    GitHub,
    GitLab,
    Bitbucket,
    /// A git URL, as opposed to a host that the `username` and `repo` are
    /// on.
    Url,
}

impl ImportedGitKind {
    /// The kind that a package recorded with source `name`, in any case, was
    /// installed from, e.g. renv's `Source`. `None` if it is not from git.
    pub fn from_source_name(name: &str) -> Option<ImportedGitKind> {
        match name.trim().to_ascii_lowercase().as_str() {
            "github" => Some(ImportedGitKind::GitHub),
            "gitlab" => Some(ImportedGitKind::GitLab),
            "bitbucket" => Some(ImportedGitKind::Bitbucket),
            "git" | "xgit" | "git2r" => Some(ImportedGitKind::Url),
            _ => None,
        }
    }
}

/// An imported package from a git remote.
#[derive(Debug, Clone, PartialEq)]
pub struct ImportedGit {
    /// How the package was installed.
    pub kind: ImportedGitKind,
    /// `RemoteHost`: the git host, e.g. `github.example.com`, or its web API,
    /// e.g. `https://github.example.com/api/v3`, as `remotes` records it.
    pub host: Option<String>,
    /// `RemoteUsername`.
    pub username: Option<String>,
    /// `RemoteRepo`.
    pub repo: Option<String>,
    /// `RemoteUrl`, the URL of a git remote that is not on a known host.
    pub url: Option<String>,
    /// `RemoteRef`: the branch, tag or commit, `HEAD` for the default
    /// branch.
    pub reference: Option<String>,
    /// `RemoteSha`: the commit that was installed.
    pub sha: Option<String>,
    /// `RemoteSubdir`: the package's directory in the repository.
    pub subdir: Option<String>,
}

impl ImportedGit {
    /// Whether the record says where the remote is, so that it can be cloned.
    pub fn has_location(&self) -> bool {
        self.to_dep_table().is_some()
    }

    /// The `git` dependency for the remote, at its branch or tag, `None` if the
    /// original record does not say where the remote is. `rproj.lock` gets the
    /// commit. The ref is a branch until [`apply_imported`] finds out
    /// otherwise.
    fn to_dep_table(&self) -> Option<DepTable> {
        let host_repo = |default_host: &str, api: &str| -> Option<String> {
            let user = self.username.as_deref()?;
            let repo = self.repo.as_deref()?;
            let repo = repo.strip_suffix(".git").unwrap_or(repo);
            let host = self
                .host
                .as_deref()
                .map(|h| git_host(h, api))
                .unwrap_or_else(|| default_host.to_string());
            Some(format!("{}/{}/{}.git", host, user, repo))
        };
        let git = match self.kind {
            ImportedGitKind::GitHub => host_repo("https://github.com", "api.github.com")?,
            ImportedGitKind::GitLab => host_repo("https://gitlab.com", "")?,
            ImportedGitKind::Bitbucket => host_repo("https://bitbucket.org", "api.bitbucket.org")?,
            ImportedGitKind::Url => {
                let url = self.url.as_deref()?;
                github_https_url(url).unwrap_or_else(|| url.to_string())
            }
        };
        let mut table = DepTable {
            git: Some(git),
            subdir: self.subdir.clone(),
            ..Default::default()
        };
        let git_ref = self
            .reference
            .as_deref()
            .filter(|r| !r.eq_ignore_ascii_case("HEAD"));
        match git_ref {
            Some(r) if is_commit_sha(r) => table.rev = Some(r.to_string()),
            Some(r) => table.branch = Some(r.to_string()),
            None if self.reference.is_none() => table.rev = self.sha.clone(),
            None => {}
        }
        Some(table)
    }
}

/// The base URL of a git host from a `RemoteHost`, which may point to the
/// web API.
fn git_host(host: &str, default_api: &str) -> String {
    let (scheme, rest) = match host.split_once("://") {
        Some((scheme, rest)) => (scheme, rest),
        None => ("https", host),
    };
    let rest = rest.trim_end_matches('/');
    let rest = rest
        .strip_suffix("/api/v3")
        .or_else(|| rest.strip_suffix("/2.0"))
        .unwrap_or(rest);
    let rest = match default_api.strip_prefix("api.") {
        Some(web) if rest.eq_ignore_ascii_case(default_api) => web,
        _ => rest,
    };
    format!("{}://{}", scheme, rest)
}

/// The `https://` URL of a `git://github.com/` URL. GitHub does not serve
/// the git protocol any more. `None` for any other URL.
fn github_https_url(url: &str) -> Option<String> {
    let prefix = "git://github.com/";
    if has_scheme(url, &[prefix]) {
        Some(format!("https://github.com/{}", &url[prefix.len()..]))
    } else {
        None
    }
}

/// Whether a git ref looks like a commit sha rather than a branch or tag.
pub fn is_commit_sha(s: &str) -> bool {
    (7..=40).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

// ------------------------------------------------------------------------
// Repositories

fn is_url(s: &str) -> bool {
    has_scheme(s, &["http://", "https://", "ftp://", "file://"])
}

/// Whether `s` is a URL of a scheme that rig can load a repository from.
pub fn is_http_url(s: &str) -> bool {
    has_scheme(s, &["http://", "https://"])
}

fn has_scheme(s: &str, schemes: &[&str]) -> bool {
    schemes.iter().any(|p| {
        s.get(..p.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(p))
    })
}

/// Strips the Linux binary path from a Posit Package Manager URL, e.g.
/// `https://p3m.dev/cran/__linux__/noble/latest`. `None` for any other URL.
fn strip_binary_path(url: &str) -> Option<String> {
    let (head, tail) = url.split_once("/__linux__/")?;
    let (_, tail) = tail.split_once('/')?;
    Some(format!("{}/{}", head, tail))
}

/// Normalize a repository URL to compare it with others.
pub(crate) fn normalize_repo_url(url: &str) -> String {
    let url = url.trim();
    let url = strip_binary_path(url).unwrap_or_else(|| url.to_string());
    // Parsing lower-cases the scheme and the host, and drops a default port.
    // Credentials keep their case.
    let url = reqwest::Url::parse(&url).map_or(url, |u| u.to_string());
    url.trim_end_matches('/').to_string()
}

/// The hosts of the public repositories that the built-in CRAN and
/// Bioconductor repositories stand for.
const PUBLIC_HOSTS: [&str; 8] = [
    "cloud.r-project.org",
    "cran.r-project.org",
    "cran.rstudio.com",
    "cran.rstudio.org",
    "bioconductor.org",
    "p3m.dev",
    "packagemanager.posit.co",
    "packagemanager.rstudio.com",
];

fn is_public_url(url: &str) -> bool {
    reqwest::Url::parse(url.trim()).is_ok_and(|u| {
        u.host_str()
            .is_some_and(|h| PUBLIC_HOSTS.iter().any(|p| h.eq_ignore_ascii_case(p)))
    })
}

/// How an imported repository is used in the manifest.
#[derive(Debug, PartialEq)]
enum ImportAs {
    /// As this built-in repository.
    Builtin(&'static str),
    /// As a repository of its own, at this URL.
    Url(String),
}

/// How the imported repository `repo` at `url` is imported, from its
/// detected type. `bioc_version` is the imported Bioconductor release.
///
/// A public repository is the built-in one it stands for: a CRAN mirror and
/// Posit Package Manager's CRAN are the built-in CRAN, a Bioconductor
/// repository of the imported release is the built-in Bioconductor, and a
/// PPM snapshot is one of these as well, unless `keep_snapshots`. Private
/// repositories stay, but a snapshot of a private PPM is its repository at
/// `latest`, unless `keep_snapshots`.
fn import_as(
    repo: &DetectedRepo,
    url: &str,
    bioc_version: Option<&str>,
    keep_snapshots: bool,
) -> ImportAs {
    let own = || ImportAs::Url(url.to_string());
    let snapshot = repo.repo_type == RepoType::PpmSnapshot && !keep_snapshots;
    if !is_public_url(url) {
        return match ppm_latest_url(repo) {
            Some(latest) if snapshot => ImportAs::Url(latest),
            _ => own(),
        };
    }
    let bioc = || match (bioc_version, repo.bioc_version.as_deref()) {
        (Some(lock), Some(version)) if lock != version => own(),
        (Some(_), _) => ImportAs::Builtin(BIOC_REPOSITORY_NAME),
        (None, _) => own(),
    };
    match repo.repo_type {
        RepoType::Cran | RepoType::PpmCran | RepoType::PpmCranExtendedOffline => {
            ImportAs::Builtin(CRAN_REPOSITORY_NAME)
        }
        RepoType::Bioc | RepoType::PpmBioc | RepoType::PpmBiocExtendedOffline => bioc(),
        RepoType::PpmSnapshot if snapshot && repo.bioc_version.is_some() => bioc(),
        RepoType::PpmSnapshot if snapshot => ImportAs::Builtin(CRAN_REPOSITORY_NAME),
        _ => own(),
    }
}

/// The URL of the PPM repository `repo` at `latest`, of the same
/// Bioconductor repository if it is one. `None` if it is not on PPM.
fn ppm_latest_url(repo: &DetectedRepo) -> Option<String> {
    let base = repo.ppm_base.as_deref()?;
    let name = repo.ppm_repo.as_deref()?;
    let mut url = format!("{}/{}/latest", base, name);
    if let Some(version) = &repo.bioc_version {
        url.push_str(&format!("/packages/{}", version));
        if let Some(subrepo) = &repo.bioc_subrepo {
            url.push_str(&format!("/{}", subrepo));
        }
    }
    Some(url)
}

/// A repository name for the manifest, based on `base`, that is neither
/// taken according to `is_taken`, nor the name of a built-in repository.
fn unique_repository_name(base: &str, is_taken: impl Fn(&str) -> bool) -> String {
    let is_taken = |name: &str| {
        name.eq_ignore_ascii_case(CRAN_REPOSITORY_NAME)
            || name.eq_ignore_ascii_case(BIOC_REPOSITORY_NAME)
            || is_taken(name)
    };
    if !is_taken(base) {
        return base.to_string();
    }
    let mut candidate = format!("{}-repo", base);
    let mut i = 2;
    while is_taken(&candidate) {
        candidate = format!("{}-repo-{}", base, i);
        i += 1;
    }
    candidate
}

/// Where the manifest takes an imported package from.
#[derive(Debug, PartialEq)]
enum Placement {
    /// From the repository of this name only.
    Pin(String),
    /// From CRAN, which serves every package that is not pinned.
    Cran,
    /// From the repositories that serve every package, e.g. a private
    /// Bioconductor repository.
    Unpin,
    /// From a repository the record does not describe, or that rig cannot
    /// use, so it is an ordinary version requirement.
    Unresolved,
    /// Not from a package repository or git, e.g. a URL or a local file.
    OtherSource,
    /// From a repository the record does not name, so any pin of the
    /// manifest stays.
    Keep,
}

/// The repositories of an [`ImportedProject`], as they are in the manifest.
struct RepositoryPlan<'a> {
    entries: Vec<Repository>,
    /// Finds the type of the repository at a URL.
    detect: &'a dyn Fn(&str) -> DetectedRepo,
    /// The detected repositories, by URL.
    detected: HashMap<String, DetectedRepo>,
    /// Whether PPM snapshots stay as they are, see [`import_as`].
    keep_snapshots: bool,
    /// The repositories of the manifest that is imported into, whose names are
    /// taken.
    existing: Vec<Repository>,
    /// The name each imported repository (lower case) has in the manifest.
    names: HashMap<String, String>,
    /// The name of every repository that is not the built-in CRAN, by its
    /// normalized URL.
    urls: Vec<(String, String)>,
    /// Whether the record lists any repository.
    listed: bool,
    /// Whether the record has a Bioconductor version, so that the built-in
    /// Bioconductor repository stands for the Bioconductor repositories it
    /// lists.
    bioc: bool,
    /// The imported Bioconductor version.
    bioc_version: Option<String>,
    /// The names of the imported Bioconductor repositories that are not the
    /// built-in one, e.g. a private mirror or a dated snapshot, see
    /// [`ImportedRepo::bioconductor`].
    bioc_repos: Vec<String>,
    /// The names of those of [`Self::bioc_repos`] that may have software
    /// packages, as opposed to e.g. annotation data, in order, but the
    /// software repository first.
    bioc_software: Vec<String>,
}

impl<'a> RepositoryPlan<'a> {
    /// The imported repositories `repos`, in order. `bioc_version` is the
    /// imported Bioconductor version, and `detect` finds the type of a
    /// repository.
    fn new(
        repos: &[ImportedRepo],
        bioc_version: Option<&str>,
        existing: &[Repository],
        detect: &'a dyn Fn(&str) -> DetectedRepo,
        keep_snapshots: bool,
    ) -> RepositoryPlan<'a> {
        let mut plan = RepositoryPlan {
            entries: vec![],
            detect,
            detected: HashMap::new(),
            keep_snapshots,
            existing: existing.to_vec(),
            names: HashMap::new(),
            urls: existing
                .iter()
                .filter_map(|r| Some((normalize_repo_url(r.url.as_deref()?), r.name.clone())))
                .collect(),
            listed: !repos.is_empty(),
            bioc: bioc_version.is_some(),
            bioc_version: bioc_version.map(str::to_string),
            bioc_repos: vec![],
            bioc_software: vec![],
        };
        for repo in repos {
            let key = repo.name.to_lowercase();
            if plan.names.contains_key(&key) || !is_http_url(&repo.url) {
                continue;
            }
            let name = plan.add_url(&repo.name, &repo.url);
            if repo.bioconductor && name != BIOC_REPOSITORY_NAME && name != CRAN_REPOSITORY_NAME {
                plan.bioc_repos.push(name.clone());
                // The software packages are in the `bioc` repository of a
                // release, so a mirror whose layout is unknown may have them,
                // unless its name says that it holds other packages.
                let subrepo = plan
                    .detected
                    .get(repo.url.trim())
                    .and_then(|d| d.bioc_subrepo.as_deref());
                let software = match subrepo {
                    Some(s) => s == "bioc",
                    None => !BIOC_OTHER_NAMES
                        .iter()
                        .any(|n| repo.name.eq_ignore_ascii_case(n)),
                };
                if software {
                    if repo.name.eq_ignore_ascii_case(BIOC_SOFTWARE_NAME) {
                        plan.bioc_software.insert(0, name.clone());
                    } else {
                        plan.bioc_software.push(name.clone());
                    }
                }
            }
            plan.names.insert(key, name);
        }
        plan
    }

    /// The manifest name of the repository at `url`, which is added if it is
    /// not there yet, under `name` if it is free.
    fn add_url(&mut self, name: &str, url: &str) -> String {
        let url = url.trim();
        let detect = self.detect;
        let repo = self
            .detected
            .entry(url.to_string())
            .or_insert_with(|| detect(url));
        let url = match import_as(repo, url, self.bioc_version.as_deref(), self.keep_snapshots) {
            ImportAs::Builtin(CRAN_REPOSITORY_NAME) => return self.list_cran(),
            ImportAs::Builtin(builtin) => return builtin.to_string(),
            ImportAs::Url(url) => url,
        };
        let key = normalize_repo_url(&url);
        if let Some((_, existing)) = self.urls.iter().find(|(k, _)| *k == key) {
            return existing.clone();
        }
        let name = unique_repository_name(name, |n| {
            self.existing
                .iter()
                .chain(&self.entries)
                .any(|r| r.name.eq_ignore_ascii_case(n))
        });
        let url = strip_binary_path(&url).unwrap_or(url);
        // A package was installed from the repository the import names for it, and
        // these are pinned, so no other package is taken from here.
        self.entries.push(Repository {
            explicit: Some(true),
            ..Repository::at_url(&name, &url)
        });
        self.urls.push((key, name.clone()));
        name
    }

    /// The name of the built-in CRAN, which is listed if it was not yet.
    fn list_cran(&mut self) -> String {
        if !self.entries.iter().any(|e| e.is_cran()) {
            self.entries.push(Repository::builtin(CRAN_REPOSITORY_NAME));
        }
        CRAN_REPOSITORY_NAME.to_string()
    }

    /// The manifest name of the repository `reference` of a package. `None`
    /// if it is a name the record does not list, or a repository rig cannot
    /// load packages from, see [`is_http_url`].
    ///
    /// A package that says it is from CRAN, or from Posit Package Manager's
    /// CRAN, is from the built-in CRAN, even if the record does not list it,
    /// and so is one from a URL that is not listed.
    fn resolve(&mut self, reference: &ImportedRepoRef) -> Option<String> {
        let name = match reference {
            ImportedRepoRef::Url { url, name } => {
                if !is_http_url(url) {
                    return None;
                }
                let name = name.clone().unwrap_or_else(|| {
                    // A name made from the URL.
                    let url = strip_binary_path(url).unwrap_or_else(|| url.to_string());
                    let url = url.split_once("://").map_or(url.as_str(), |(_, rest)| rest);
                    url.trim_matches('/').replace('/', "-")
                });
                return Some(self.add_url(&name, url));
            }
            ImportedRepoRef::Named(name) => name,
        };
        if let Some(name) = self.names.get(&name.to_lowercase()) {
            return Some(name.clone());
        }
        if CRAN_NAMES.iter().any(|n| name.eq_ignore_ascii_case(n)) {
            return Some(self.list_cran());
        }
        None
    }

    /// Where the manifest takes the package `pkg` from.
    ///
    /// A package installed from a repository other than CRAN is pinned to it.
    fn placement(&mut self, pkg: &ImportedPackage) -> Placement {
        let reference = match &pkg.source {
            ImportedSource::Bioconductor(reference) => {
                return self.bioc_placement(reference.as_ref())
            }
            ImportedSource::Repository(Some(reference)) => reference,
            ImportedSource::Repository(None) => return Placement::Keep,
            ImportedSource::Git(_) | ImportedSource::Other => return Placement::OtherSource,
        };
        match self.resolve(reference) {
            Some(repo) if repo != CRAN_REPOSITORY_NAME => Placement::Pin(repo),
            Some(_) => Placement::Cran,
            None => Placement::Unresolved,
        }
    }

    /// Where the manifest takes a Bioconductor package from, which was
    /// installed from the repository of `reference`, if given.
    ///
    /// A package that names an imported repository is pinned to it, as it was
    /// installed from there. Otherwise, it is pinned to the built-in
    /// Bioconductor repository, unless the record lists other Bioconductor
    /// repositories. There is no telling which of these has the package, so
    /// with an imported Bioconductor version they all serve it. Without one,
    /// it is pinned to the software repository, or else to the first that may
    /// have software packages, or else to the built-in repository.
    fn bioc_placement(&mut self, reference: Option<&ImportedRepoRef>) -> Placement {
        let builtin = || Placement::Pin(BIOC_REPOSITORY_NAME.to_string());
        let fallback = if self.bioc {
            match self.bioc_repos.is_empty() {
                true => builtin(),
                false => Placement::Unpin,
            }
        } else {
            match self.bioc_software.first() {
                Some(repo) => Placement::Pin(repo.clone()),
                None => builtin(),
            }
        };
        let Some(reference) = reference else {
            return fallback;
        };
        let named_bioc =
            matches!(reference, ImportedRepoRef::Named(name) if is_bioc_repository_name(name));
        match self.resolve(reference) {
            Some(repo) if repo != CRAN_REPOSITORY_NAME => Placement::Pin(repo),
            _ if named_bioc => builtin(),
            _ if self.bioc => fallback,
            // Without a Bioconductor version, a package that says it is from
            // CRAN is still from Bioconductor.
            Some(_) => builtin(),
            None => Placement::Unresolved,
        }
    }

    /// The final repository entries. `bioc_used` is whether a package is
    /// pinned to the built-in Bioconductor repository.
    fn finish(mut self, bioc_used: bool) -> Vec<Repository> {
        if self.listed && !self.entries.iter().any(|e| e.is_cran()) {
            self.entries
                .push(Repository::disabled(CRAN_REPOSITORY_NAME));
        }
        if self.entries == [Repository::builtin(CRAN_REPOSITORY_NAME)] {
            self.entries.clear();
        }
        // The packages were installed from the imported repositories only, so
        // the built-in Bioconductor is off too, unless the record uses it.
        if self.listed && !self.bioc && !bioc_used {
            self.entries
                .push(Repository::disabled(BIOC_REPOSITORY_NAME));
        }
        self.entries
    }
}

/// What an [`ImportedProject`] is applied to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ApplyTo {
    /// A new manifest, which gets the imported repositories.
    New,
    /// An existing manifest, which keeps its own repositories: it only gains
    /// the ones it does not have yet, never a change to its built-in ones.
    Existing,
}

/// How an [`ImportedProject`] is applied to a manifest.
struct ApplyOptions<'a> {
    /// What the imported data is called in messages, e.g. the name of the
    /// file it was read from.
    input: &'a str,
    /// Finds the type of the repository at a URL, see [`resolve_repo`].
    detect: &'a dyn Fn(&str) -> DetectedRepo,
    /// Whether PPM snapshots stay as they are, see [`import_as`].
    keep_snapshots: bool,
    /// Finds whether a ref of the git repository at a URL is a branch or a
    /// tag, see [`remote_ref_kind`]. `None` if it cannot tell.
    ref_kind: &'a dyn Fn(&str, &str) -> Option<RefKind>,
}

/// What an import found in [`ImportedProject`]: the versions to lock, and what it
/// could not make full use of.
#[derive(Debug, Default)]
struct ApplyReport {
    /// What the imported data is called in messages, see
    /// [`ApplyOptions::input`].
    input: String,
    /// The exact version requirement of each package imported with a version
    /// requirement, for `rproj.lock`, see [`proj_lock_locked_versions`].
    locked_versions: Vec<(String, String)>,
    /// The locked commit of each git package, for `rproj.lock`, see
    /// [`proj_lock_locked_versions`].
    locked_git_shas: Vec<(GitSourceKey, String)>,
    /// The packages from a repository the record does not describe, in
    /// order. They are imported as plain version requirements.
    unresolved: Vec<String>,
    /// The packages from a source that rig cannot import, e.g. a URL or a
    /// local file, in order. They are imported as plain version requirements.
    other_sources: Vec<String>,
    /// The packages from GitHub, GitLab, Bitbucket or a git URL whose record
    /// does not say where, in order. They are imported as plain
    /// version requirements.
    incomplete_git: Vec<String>,
    /// The packages from a repository that the manifest already takes from
    /// git, a URL or a local path, in order. That source stays, as the
    /// import only has a version for them.
    kept_sources: Vec<String>,
    /// The packages from a `git://github.com/` URL, in order. They are
    /// imported from the `https://` URL instead.
    github_git_urls: Vec<String>,
    /// The packages from a git URL that is not an `http://` or `https://`
    /// URL, e.g. an SSH URL, in order. They are imported with that URL.
    other_git_urls: Vec<String>,
    /// The git packages whose ref is not known to be a branch or a tag, in
    /// order. They are imported as a branch.
    unknown_refs: Vec<String>,
}

impl ApplyReport {
    /// The warnings about the packages of the input that the import
    /// could not make full use of, so that they may need manual adjustment.
    fn warnings(&self) -> Vec<String> {
        let mut warnings = vec![];

        if !self.other_sources.is_empty() {
            warnings.push(format!(
                "{} package(s) in {} come from a source that rig cannot import \
                 (e.g. a URL or a local file) and may need manual adjustment: {}",
                self.other_sources.len(),
                self.input,
                self.other_sources.join(", ")
            ));
        }

        if !self.incomplete_git.is_empty() {
            warnings.push(format!(
                "{} package(s) in {} come from GitHub, GitLab, Bitbucket or git, but \
                 {} does not say where (it needs the user and the repository, \
                 or a git URL); they were imported as ordinary version requirements: {}",
                self.incomplete_git.len(),
                self.input,
                self.input,
                self.incomplete_git.join(", ")
            ));
        }

        if !self.github_git_urls.is_empty() {
            warnings.push(format!(
                "{} package(s) in {} come from a git:// URL of GitHub, which GitHub \
                 does not serve any more; they were imported from the https:// URL: {}",
                self.github_git_urls.len(),
                self.input,
                self.github_git_urls.join(", ")
            ));
        }

        if !self.other_git_urls.is_empty() {
            warnings.push(format!(
                "{} package(s) in {} come from a git URL that is not an http:// or \
                 https:// URL, and may need manual adjustment: {}",
                self.other_git_urls.len(),
                self.input,
                self.other_git_urls.join(", ")
            ));
        }

        if !self.unknown_refs.is_empty() {
            warnings.push(format!(
                "Cannot tell if the git ref of {} package(s) in {} is a branch or a tag \
                 (the repository cannot be reached, or it does not have the ref any \
                 more); they were imported as a branch: {}",
                self.unknown_refs.len(),
                self.input,
                self.unknown_refs.join(", ")
            ));
        }

        if !self.unresolved.is_empty() {
            warnings.push(format!(
                "{} package(s) in {} come from a repository that {} does not list, \
                 or that rig cannot use (it must be at an http:// or https:// URL); \
                 they were imported as ordinary version requirements: {}",
                self.unresolved.len(),
                self.input,
                self.input,
                self.unresolved.join(", ")
            ));
        }

        warnings
    }

    /// The error of a strict import, see [`ProjectImporter::strict`], about
    /// the packages of the input that would only be ordinary version
    /// requirements: ones from a repository that rig cannot use, or that the
    /// import does not describe, and ones from another source. `None` if
    /// there are none.
    pub fn strict_error(&self) -> Option<String> {
        let mut problems = vec![];
        if !self.unresolved.is_empty() {
            problems.push(format!(
                "from a repository that {} has no http:// or https:// URL for: {}",
                self.input,
                self.unresolved.join(", ")
            ));
        }
        if !self.kept_sources.is_empty() {
            problems.push(format!(
                "from a repository, but the existing {} takes them from git, a URL or a \
                 local path: {}",
                RPROJ_MANIFEST_FILE,
                self.kept_sources.join(", ")
            ));
        }
        let other: Vec<&str> = self
            .other_sources
            .iter()
            .chain(&self.incomplete_git)
            .map(String::as_str)
            .collect();
        if !other.is_empty() {
            problems.push(format!(
                "not from a repository or a git remote that rig can use: {}",
                other.join(", ")
            ));
        }
        if problems.is_empty() {
            return None;
        }
        Some(format!(
            "rig cannot install these packages of {} from where they were installed from:\n  {}",
            self.input,
            problems.join("\n  ")
        ))
    }
}

/// The `R` requirement of the manifest for `imported`, if it has an R
/// version, or a Bioconductor release that tells it. A Bioconductor release
/// is built for one R minor version, so imports with one are limited to their
/// R minor version.
fn r_requirement(imported: &ImportedProject) -> Result<Option<String>, Box<dyn Error>> {
    let minor = match (&imported.r_version, &imported.bioc_version) {
        (Some(r_version), _) => minor_r_version(r_version)?,
        (None, Some(bioc_version)) => match HC_BIOC_VERSION_TO_R_VERSION.get(bioc_version) {
            Some(minor) => minor.clone(),
            None => return Ok(None),
        },
        (None, None) => return Ok(None),
    };
    if imported.bioc_version.is_none() {
        return Ok(Some(format!(">= {}", minor)));
    }
    let (major, minor_part) = minor
        .split_once('.')
        .ok_or_else(|| format!("Invalid R version: {}", minor))?;
    let next = minor_part.parse::<u64>()? + 1;
    Ok(Some(format!(">= {}, < {}.{}", minor, major, next)))
}

/// Merge the R version, repositories and packages of `imported` into
/// `manifest`, a new or an existing one, see [`ApplyTo`]. Without an R
/// version, or a Bioconductor release that says which one, the R requirement
/// of `manifest` stays as it is.
///
/// See [`RepositoryPlan::placement`] for the repository each package
/// is taken from. A package installed from a git remote becomes a `git`
/// dependency at its branch or tag instead.
///
/// The report has the locked versions and commits, to lock them in
/// `rproj.lock`.
fn apply_imported(
    manifest: &mut Rproj,
    imported: &ImportedProject,
    to: ApplyTo,
    options: &ApplyOptions,
) -> Result<ApplyReport, Box<dyn Error>> {
    if let Some(requirement) = r_requirement(imported)? {
        manifest.add_dependency("R", &requirement, false);
    }

    let mut repos = RepositoryPlan::new(
        &imported.repositories,
        imported.bioc_version.as_deref(),
        &manifest.repository,
        options.detect,
        options.keep_snapshots,
    );
    let mut report = ApplyReport {
        input: options.input.to_string(),
        ..Default::default()
    };
    let mut bioc_used = false;
    let mut from_cran: Vec<String> = vec![];

    // In order, so that the names of repositories found on the way do not
    // depend on the order of the record.
    let mut packages: Vec<&ImportedPackage> = imported.packages.iter().collect();
    packages.sort_by(|a, b| a.name.cmp(&b.name));
    for pkg in packages {
        let name = &pkg.name;
        let git = match &pkg.source {
            ImportedSource::Git(remote) => remote.to_dep_table().map(|table| (remote, table)),
            _ => None,
        };
        if let Some((remote, mut table)) = git {
            if let (ImportedGitKind::Url, Some(url)) = (remote.kind, remote.url.as_deref()) {
                if github_https_url(url).is_some() {
                    report.github_git_urls.push(name.clone());
                } else if !is_http_url(url) {
                    report.other_git_urls.push(name.clone());
                }
            }
            let url = table.git.clone().unwrap_or_default();
            if let Some(branch) = table.branch.clone() {
                match (options.ref_kind)(&url, &branch) {
                    Some(RefKind::Branch) => {}
                    Some(RefKind::Tag) => table.tag = table.branch.take(),
                    None => report.unknown_refs.push(name.clone()),
                }
            }
            if let (None, Some(sha)) = (&table.rev, &remote.sha) {
                let refspec = table.branch.clone().or_else(|| table.tag.clone());
                let key = (url, refspec, table.subdir.clone());
                report.locked_git_shas.push((key, sha.clone()));
            }
            set_git_source(manifest, name, &table);
            continue;
        }
        if matches!(
            pkg.source,
            ImportedSource::Repository(_) | ImportedSource::Bioconductor(_)
        ) && manifest
            .dependency_tables()
            .iter()
            .any(|(n, table)| *n == name && table.has_other_source())
        {
            report.kept_sources.push(name.clone());
        }
        manifest.add_dependency(name, &format!("^{}", pkg.version), false);
        let placement = repos.placement(pkg);
        if !matches!(placement, Placement::OtherSource) && !is_base_package(name) {
            report
                .locked_versions
                .push((name.clone(), format!("= {}", pkg.version)));
        }
        match placement {
            Placement::Pin(repo) => {
                if set_repository(manifest, name, Some(&repo)) {
                    bioc_used |= repo == BIOC_REPOSITORY_NAME;
                }
            }
            Placement::Cran => {
                if set_repository(manifest, name, None) {
                    from_cran.push(name.clone());
                }
            }
            Placement::Unpin => {
                set_repository(manifest, name, None);
            }
            Placement::Unresolved => report.unresolved.push(name.clone()),
            Placement::OtherSource if matches!(pkg.source, ImportedSource::Git(_)) => {
                report.incomplete_git.push(name.clone())
            }
            Placement::OtherSource => report.other_sources.push(name.clone()),
            Placement::Keep => {}
        }
    }

    // With a Bioconductor version, the imported Bioconductor repositories
    // serve every package, see [`RepositoryPlan::bioc_placement`].
    let serving_bioc = match imported.bioc_version {
        Some(_) => std::mem::take(&mut repos.bioc_repos),
        None => vec![],
    };
    let mut entries = repos.finish(bioc_used);
    if let Some(bioc_version) = &imported.bioc_version {
        entries.insert(
            0,
            Repository {
                version: Some(bioc_version.clone()),
                explicit: Some(true),
                ..Repository::builtin(BIOC_REPOSITORY_NAME)
            },
        );
    }
    // When merging, the built-in Bioconductor entry goes last, so that it does
    // not take precedence over the imported Bioconductor repositories.
    if to == ApplyTo::Existing {
        entries.sort_by_key(|e| e.is_bioc());
    }
    for entry in entries {
        let existing = manifest
            .repository
            .iter()
            .find(|r| r.name.eq_ignore_ascii_case(&entry.name));
        match existing {
            Some(old) if old.url != entry.url => {
                OUTPUT.warn(&format!(
                    "Imported repository {} differs from the one in {}, keeping the latter",
                    entry.name, RPROJ_MANIFEST_FILE
                ));
            }
            Some(_) => {}
            None if to == ApplyTo::New || !entry.is_builtin() => manifest.repository.push(entry),
            // The manifest gets the imported Bioconductor release, but
            // it keeps using Bioconductor for packages that are not pinned.
            None if entry.is_bioc() && entry.version.is_some() => {
                manifest.repository.push(Repository {
                    explicit: None,
                    ..entry
                })
            }
            None => {}
        }
    }

    // A repository that serves the Bioconductor packages cannot be explicit.
    for repo in manifest
        .repository
        .iter_mut()
        .filter(|r| serving_bioc.contains(&r.name))
    {
        repo.explicit = None;
    }

    // The merged manifest must be usable, e.g. a package cannot be pinned to a
    // repository that is turned off, or to two repositories.
    manifest
        .check_repositories()
        .and_then(|_| ProjRepos::from_manifest(manifest))
        .and_then(|repos| repos.check())
        .map_err(|e| {
            format!(
                "Cannot import the packages into {}: {}",
                RPROJ_MANIFEST_FILE, e
            )
        })?;

    // A package from CRAN needs CRAN, or another repository that serves every
    // package, e.g. a CRAN mirror, unless another table of the manifest pins it.
    let pins = manifest.repository_pins()?;
    let serves_cran = |r: &Repository| r.is_enabled() && !r.is_explicit() && !r.is_bioc();
    if let Some(pkg) = from_cran.iter().find(|p| !pins.contains_key(*p)) {
        if manifest.repository.iter().any(|r| r.is_cran())
            && !manifest.repository.iter().any(serves_cran)
        {
            bail!(
                "Package `{}` is from CRAN, which is turned off in {}, and no other \
                 repository serves every package. Turn CRAN on to import it.",
                pkg,
                RPROJ_MANIFEST_FILE
            );
        }
    }
    Ok(report)
}

/// Make `git` the source of the dependency `name`: add it to
/// `[dependencies]`, and replace the entry of every other table that lists
/// it, so that the package has one source. Each entry keeps its `attach`,
/// `enhances` and `vignette-builder` flags, but not its version requirement
/// or repository pin: the git source replaces them, and it may not satisfy
/// them.
fn set_git_source(manifest: &mut Rproj, name: &str, git: &DepTable) {
    let entry = |old: Option<&Dependency>| {
        let table = match old {
            Some(Dependency::Detailed(old)) => DepTable {
                attach: old.attach,
                enhances: old.enhances,
                vignette_builder: old.vignette_builder,
                ..git.clone()
            },
            _ => git.clone(),
        };
        Dependency::Detailed(Box::new(table))
    };
    let new = entry(manifest.dependencies.get(name));
    manifest.dependencies.insert(name.to_string(), new);
    let others = std::iter::once(&mut manifest.linking_dependencies)
        .chain(
            manifest
                .dependency_groups
                .values_mut()
                .map(|g| &mut g.dependencies),
        )
        .chain(manifest.optional_dependencies.values_mut());
    for table in others {
        if let Some(dep) = table.get_mut(name) {
            *dep = entry(Some(dep));
        }
    }
}

/// Pin the dependency `name` to the repository `repo`, or remove its pin if
/// `repo` is `None`, unless it comes from somewhere else than a repository.
/// Returns whether it was changed.
fn set_repository(manifest: &mut Rproj, name: &str, repo: Option<&str>) -> bool {
    let Some(dep) = manifest.dependencies.get_mut(name) else {
        return false;
    };
    let mut table = match dep {
        Dependency::Detailed(table) if table.has_other_source() => return false,
        Dependency::Detailed(table) => (**table).clone(),
        Dependency::Version(version) => DepTable {
            version: Some(version.clone()),
            ..Default::default()
        },
    };
    table.repository = repo.map(str::to_string);
    let plain = DepTable {
        version: table.version.clone(),
        ..Default::default()
    };
    *dep = match table.version.clone() {
        Some(version) if table == plain => Dependency::Version(version),
        _ => Dependency::Detailed(Box::new(table)),
    };
    true
}

/// One line about each repository of `manifest`, after an import: its URL,
/// its type, the protocol rig uses for it, and which packages it serves.
/// `bioc_version` is the imported Bioconductor release, if any, and
/// `detect` finds the type of a repository, see [`resolve_repo`].
fn repository_summary(
    manifest: &Rproj,
    bioc_version: Option<&str>,
    detect: impl Fn(&str, Option<RepoType>) -> DetectedRepo,
) -> Result<Vec<String>, Box<dyn Error>> {
    let pins = manifest.repository_pins()?;
    let mut lines = vec![];
    for repo in &manifest.repository {
        if !repo.is_enabled() {
            lines.push(format!("{}: off", repo.name));
            continue;
        }
        let mut parts = vec![];
        if repo.is_cran() {
            parts.push("built-in CRAN".to_string());
        } else if repo.is_bioc() {
            match repo.version.as_deref().or(bioc_version) {
                Some(v) => parts.push(format!("built-in Bioconductor {}", v)),
                None => parts.push("built-in Bioconductor".to_string()),
            }
        }
        let mut protocols: Vec<&str> = match repo.url.as_deref() {
            Some(url) if !repo.is_builtin() => {
                let detected = detect(url, repo.repo_type);
                parts.push(url.to_string());
                let unreachable =
                    detected.repo_type == RepoType::CranLike && !detected.notes.is_empty();
                parts.push(if unreachable {
                    "type unknown, it did not respond".to_string()
                } else if detected.guessed {
                    format!("type {} (guessed)", detected.repo_type.as_str())
                } else {
                    format!("type {}", detected.repo_type.as_str())
                });
                repos_for(&repo.name, &detected, repo.is_extended(), bioc_version)
                    .iter()
                    .map(|repo| match repo {
                        PkgRepo::Extended(_) => "extended",
                        PkgRepo::Cranlike(r) if r.protocol == CranlikeProtocol::RUniverse => {
                            "r-universe"
                        }
                        PkgRepo::Cranlike(_) => "cran",
                    })
                    .collect()
            }
            _ if repo.is_extended() => vec!["extended"],
            _ => vec!["cran"],
        };
        protocols.dedup();
        if !protocols.is_empty() {
            parts.push(format!("{} protocol", protocols.join(", ")));
        }
        let pinned = pins
            .values()
            .filter(|r| r.eq_ignore_ascii_case(&repo.name))
            .count();
        if repo.is_explicit() {
            parts.push(format!("only for {} pinned package(s)", pinned));
        } else if pinned > 0 {
            parts.push(format!("{} pinned package(s)", pinned));
        }
        lines.push(format!("{}: {}", repo.name, parts.join(", ")));
    }
    Ok(lines)
}

/// Command line arguments for generic project import commands.
#[derive(Debug, Clone, Default)]
pub struct ImportArgs {
    input: String,
    merge_dependencies: bool,
    overwrite: bool,
    lock_versions: bool,
    keep_ppm_snapshots: bool,
    r_version_override: Option<String>,
}

impl ImportArgs {
    /// Read args from the CLI. An importer's command may leave out any of
    /// these arguments, which then have their defaults.
    pub fn from_args(args: &ArgMatches, default_input: &str) -> ImportArgs {
        let flag = |id: &str| {
            args.try_get_one::<bool>(id)
                .ok()
                .flatten()
                .copied()
                .unwrap_or(false)
        };
        let string = |id: &str| args.try_get_one::<String>(id).ok().flatten().cloned();
        ImportArgs {
            input: string("input").unwrap_or_else(|| default_input.to_string()),
            merge_dependencies: flag("dependencies"),
            overwrite: flag("force"),
            lock_versions: !flag("no-lock-versions"),
            keep_ppm_snapshots: flag("keep-ppm-snapshots"),
            r_version_override: string("r-version"),
        }
    }

    /// The file to import.
    pub fn input(&self) -> &str {
        &self.input
    }

    /// `--r-version`: the R version of the project, instead of the imported
    /// one.
    pub fn r_version_override(&self) -> Option<&str> {
        self.r_version_override.as_deref()
    }
}

/// An import of another tool's record of a project's packages, e.g.
/// `renv.lock`, into the project in the current directory.
pub struct ProjectImporter {
    root: PathBuf,
    options: ImportArgs,
    /// Whether every package has to come from where it was installed from,
    /// see [`ProjectImporter::strict`].
    strict: bool,
    /// The `platforms` of `[tool.rig]`, see [`ProjectImporter::platforms`].
    platforms: Vec<String>,
}

impl ProjectImporter {
    /// Check that the import can write the project files before reading
    /// anything.
    pub fn new(options: &ImportArgs) -> Result<ProjectImporter, Box<dyn Error>> {
        let root = std::env::current_dir()?;
        let path = root.join(RPROJ_MANIFEST_FILE);

        if !options.merge_dependencies && path.exists() {
            let msg = format!(
                "{} already exists; import would only overwrite dependencies, not \
                 merge full metadata. Use --dependencies to merge into it, or \
                 remove it first.",
                RPROJ_MANIFEST_FILE
            );
            bail!("{}", msg);
        }

        // A full import also creates the `.rvenv` layout, so check for
        // conflicts before writing anything. `--dependencies` only touches the
        // manifest.
        if !options.merge_dependencies && !options.overwrite {
            check_project_conflicts(&root)?;
        }

        Ok(ProjectImporter {
            root,
            options: options.clone(),
            strict: false,
            platforms: vec![],
        })
    }

    /// Fail, before writing anything, if a package cannot be imported from
    /// where it was installed from, instead of importing it as an ordinary
    /// version requirement with a warning. See [`ApplyReport::strict_error`].
    pub fn strict(self) -> ProjectImporter {
        ProjectImporter {
            strict: true,
            ..self
        }
    }

    /// Make `platforms` the `platforms` of `[tool.rig]`, if there are any, so
    /// that `rproj.lock` is for these platforms only.
    pub fn platforms(self, platforms: Vec<String>) -> ProjectImporter {
        ProjectImporter { platforms, ..self }
    }

    /// Import `imported`, read from the input file, into the project.
    pub fn import(self, imported: &ImportedProject) -> Result<(), Box<dyn Error>> {
        let input = self.options.input.as_str();
        let root = self.root.as_path();
        let path = root.join(RPROJ_MANIFEST_FILE);
        let path = path.as_path();
        let dep_count = imported.packages.len();

        let default_name = || -> String {
            root.file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| "myproject".to_string())
        };

        let path_existed = path.exists();
        let mut manifest = if self.options.merge_dependencies {
            if path_existed {
                toml::from_str::<Rproj>(&fs::read_to_string(path)?)?
            } else {
                OUTPUT.status(&format!(
                    "{} does not exist, creating a new one",
                    RPROJ_MANIFEST_FILE
                ));
                Rproj::minimal(&default_name())
            }
        } else {
            Rproj::minimal(&default_name())
        };

        let detect = |url: &str| resolve_repo(url, None);
        // Asks the repository whether a ref is a branch or a tag.
        let ref_kind = |url: &str, name: &str| match remote_ref_kind(url, name) {
            Ok(kind) => Some(kind),
            Err(e) => {
                // Hidden here: `ApplyReport::warnings` reports the unknown
                // refs together.
                debug!("Cannot tell if {} is a branch or a tag: {}", name, e);
                None
            }
        };
        let options = ApplyOptions {
            input,
            detect: &detect,
            keep_snapshots: self.options.keep_ppm_snapshots,
            ref_kind: &ref_kind,
        };
        let to = if self.options.merge_dependencies && path_existed {
            ApplyTo::Existing
        } else {
            ApplyTo::New
        };
        let report = apply_imported(&mut manifest, imported, to, &options)?;
        let minor = imported
            .r_version
            .as_deref()
            .map(minor_r_version)
            .transpose()?;

        if self.strict {
            if let Some(msg) = report.strict_error() {
                bail!("{}", msg);
            }
        }
        for msg in report.warnings() {
            OUTPUT.warn(&msg);
        }

        // The project is for the imported R version, unless the user asks for
        // another one. `r-versions` keeps `rig proj lock` at that version,
        // instead of solving for the default R, which would drop the imported
        // versions.
        let r_version =
            (self.options.r_version_override.clone()).or_else(|| imported.r_version.clone());
        if let Some(r_version) = &r_version {
            manifest.set_r_versions(std::slice::from_ref(r_version));
        }
        if !self.platforms.is_empty() {
            manifest.set_platforms(&self.platforms);
            manifest.platforms()?;
        }

        fs::write(path, toml::to_string_pretty(&manifest)?)?;

        // Detecting the types needs the network, so not if nobody looks.
        if !OUTPUT.is_quiet() && !manifest.repository.is_empty() {
            let bioc_version = imported.bioc_version.as_deref();
            OUTPUT.info(&format!("Package repositories in {}:", RPROJ_MANIFEST_FILE));
            for line in repository_summary(&manifest, bioc_version, resolve_repo)? {
                OUTPUT.println(&format!("  {}", line));
            }
        }

        let msg = match &minor {
            Some(minor) => format!(
                "Imported R {} and {} dependencies from {} into {}",
                minor, dep_count, input, RPROJ_MANIFEST_FILE
            ),
            None => format!(
                "Imported {} dependencies from {} into {}",
                dep_count, input, RPROJ_MANIFEST_FILE
            ),
        };
        OUTPUT.success(&msg);

        // A full import sets up a whole project, not just its manifest, so it
        // creates the same `.rvenv` layout as `rig proj init`.
        if !self.options.merge_dependencies {
            init_rvenv_files(root, path)?;
        }

        // Without an R version, locking picks one the way `rig proj lock` does.
        let mut locked_r_version = r_version.clone();
        let next = if self.options.lock_versions {
            let git_shas = report.locked_git_shas.into_iter().collect();
            if let Err(e) = proj_lock_locked_versions(
                root,
                r_version.as_deref(),
                report.locked_versions,
                git_shas,
            ) {
                let msg = format!(
                    "Cannot lock the package versions of {}. {} is ready, run \
                     `rig proj lock` to lock compatible versions instead, or import \
                     again with --no-lock-versions.",
                    input, RPROJ_MANIFEST_FILE
                );
                OUTPUT.info(&msg);
                return Err(e);
            }
            if locked_r_version.is_none() {
                locked_r_version = read_existing_lock(root)
                    .and_then(|lock| lock.targets.first().map(|t| t.r_version.clone()));
            }
            "`rig proj sync`"
        } else {
            "`rig proj lock` and `rig proj sync`"
        };
        if !self.options.merge_dependencies {
            let for_r = match &locked_r_version {
                Some(r_version) => format!(" for R {}", r_version),
                None => String::new(),
            };
            OUTPUT.info(&format!("Project set up{}. Next: run {}.", for_r, next));
        }

        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::repos::detect::describe;

    const INTERNAL_URL: &str = "https://pkgs.example.com/prod";
    const PRIVATE_BIOC_URL: &str = "https://ppm.example.com/bioconductor/latest/packages/3.19/bioc";
    const BIOC_SNAPSHOT_URL: &str =
        "https://ppm.example.com/bioconductor/2024-05-01/packages/3.19/bioc";

    /// The type of the repository at `url`, as the detection finds it: CRAN
    /// mirrors, Posit Package Manager, Bioconductor mirrors and r-universe by
    /// their URL, anything else is a CRAN-like repository. `ppm.example.com`
    /// is a private PPM.
    pub(crate) fn test_detect(url: &str) -> DetectedRepo {
        let lower = url.trim().to_ascii_lowercase();
        let rest = lower.split_once("://").map_or(lower.as_str(), |(_, r)| r);
        let host = rest.split('/').next().unwrap_or_default();
        let host = host.rsplit('@').next().unwrap_or_default();
        match host {
            "cloud.r-project.org"
            | "cran.r-project.org"
            | "cran.rstudio.com"
            | "cran.example.com" => describe(url, RepoType::Cran),
            "bioconductor.org" => describe(url, RepoType::Bioc),
            "p3m.dev"
            | "packagemanager.posit.co"
            | "packagemanager.rstudio.com"
            | "ppm.example.com" => {
                let path = describe(url, RepoType::PpmOther);
                let rtype = match (path.snapshot.as_deref(), path.ppm_repo.as_deref()) {
                    (Some(s), _) if s != "latest" => RepoType::PpmSnapshot,
                    (_, Some("bioconductor")) => RepoType::PpmBioc,
                    (_, Some("cran")) => RepoType::PpmCran,
                    _ => RepoType::PpmOther,
                };
                describe(url, rtype)
            }
            _ if host.ends_with(".r-universe.dev") => describe(url, RepoType::RUniverse),
            // Like the detection, a URL that ends in `packages/<version>/bioc`,
            // etc. is a Bioconductor repository.
            _ if describe(url, RepoType::Bioc).bioc_version.is_some() => {
                describe(url, RepoType::Bioc)
            }
            _ => describe(url, RepoType::CranLike),
        }
    }

    /// Whether `name` is a branch or a tag of the git repository at `url`:
    /// names like `v1.2.0` are tags, `missing` is neither, anything else is a
    /// branch.
    fn test_ref_kind(_url: &str, name: &str) -> Option<RefKind> {
        let mut chars = name.chars();
        match (chars.next(), chars.next()) {
            _ if name == "missing" => None,
            (Some('v'), Some(c)) if c.is_ascii_digit() => Some(RefKind::Tag),
            _ => Some(RefKind::Branch),
        }
    }

    const OPTIONS: ApplyOptions<'static> = ApplyOptions {
        input: "project.lock",
        detect: &test_detect,
        keep_snapshots: false,
        ref_kind: &test_ref_kind,
    };

    /// `--keep-ppm-snapshots`.
    const KEEP: ApplyOptions<'static> = ApplyOptions {
        keep_snapshots: true,
        ..OPTIONS
    };

    /// A new manifest with an import applied to it, for the end-to-end tests
    /// of an importer.
    pub(crate) struct Applied {
        pub manifest: Rproj,
        /// The versions to lock, see [`ApplyReport::locked_versions`].
        pub locked_versions: Vec<(String, String)>,
        /// The commits to lock, see [`ApplyReport::locked_git_shas`].
        pub locked_git_shas: Vec<(GitSourceKey, String)>,
        /// See [`ApplyReport::strict_error`].
        pub strict_error: Option<String>,
    }

    /// Apply `imported` to the new manifest `manifest`, which must stay valid,
    /// with the repository and git lookups of these tests.
    pub(crate) fn apply_new(mut manifest: Rproj, imported: &ImportedProject) -> Applied {
        let report = apply_imported(&mut manifest, imported, ApplyTo::New, &OPTIONS).unwrap();
        check_manifest(&manifest);
        Applied {
            manifest,
            strict_error: report.strict_error(),
            locked_versions: report.locked_versions,
            locked_git_shas: report.locked_git_shas,
        }
    }

    /// A repository of the record.
    fn repo(name: &str, url: &str) -> ImportedRepo {
        ImportedRepo {
            name: name.to_string(),
            url: url.to_string(),
            bioconductor: false,
        }
    }

    /// One of the Bioconductor repositories of the record.
    fn bioc_repo(name: &str, url: &str) -> ImportedRepo {
        ImportedRepo {
            bioconductor: true,
            ..repo(name, url)
        }
    }

    fn cran() -> ImportedRepo {
        repo("CRAN", "https://cloud.r-project.org")
    }

    fn package(name: &str, version: &str, source: ImportedSource) -> ImportedPackage {
        ImportedPackage {
            name: name.to_string(),
            version: version.to_string(),
            source,
        }
    }

    /// A package from the repository `repository`, a name or a URL.
    fn pkg(name: &str, version: &str, repository: &str) -> ImportedPackage {
        let reference = ImportedRepoRef::new(repository, None);
        package(name, version, ImportedSource::Repository(Some(reference)))
    }

    /// A package from Bioconductor, which may name a repository.
    fn bioc_pkg(name: &str, version: &str, repository: Option<&str>) -> ImportedPackage {
        let reference = repository.map(|r| ImportedRepoRef::new(r, None));
        package(name, version, ImportedSource::Bioconductor(reference))
    }

    /// A package from somewhere else than a repository or git.
    fn other_pkg(name: &str, version: &str) -> ImportedPackage {
        package(name, version, ImportedSource::Other)
    }

    fn git_pkg(name: &str, remote: ImportedGit) -> ImportedPackage {
        package(name, "0.1.0", ImportedSource::Git(remote))
    }

    /// A git remote of kind `kind` that does not say where it is.
    fn remote(kind: ImportedGitKind) -> ImportedGit {
        ImportedGit {
            kind,
            host: None,
            username: None,
            repo: None,
            url: None,
            reference: None,
            sha: None,
            subdir: None,
        }
    }

    /// The GitHub repository `o/<repo>`.
    fn github(repo: &str) -> ImportedGit {
        ImportedGit {
            username: Some("o".to_string()),
            repo: Some(repo.to_string()),
            ..remote(ImportedGitKind::GitHub)
        }
    }

    fn git_url(url: &str) -> ImportedGit {
        ImportedGit {
            url: Some(url.to_string()),
            ..remote(ImportedGitKind::Url)
        }
    }

    /// A record for R 4.4.1 of these repositories and packages.
    fn imported(repositories: &[ImportedRepo], packages: &[ImportedPackage]) -> ImportedProject {
        ImportedProject {
            r_version: Some("4.4.1".to_string()),
            bioc_version: None,
            repositories: repositories.to_vec(),
            packages: packages.to_vec(),
        }
    }

    /// A record for R 4.4.1 and Bioconductor `version`.
    fn bioc_imported(
        version: &str,
        repositories: &[ImportedRepo],
        packages: &[ImportedPackage],
    ) -> ImportedProject {
        ImportedProject {
            bioc_version: Some(version.to_string()),
            ..imported(repositories, packages)
        }
    }

    /// Import `imported` into a new manifest, which must be valid.
    fn import_report_with(
        imported: &ImportedProject,
        options: &ApplyOptions,
    ) -> (Rproj, ApplyReport) {
        crate::proj_repos::use_public_ppm();
        let mut manifest = Rproj::minimal("proj");
        let report = apply_imported(&mut manifest, imported, ApplyTo::New, options).unwrap();
        check_manifest(&manifest);
        (manifest, report)
    }

    /// Fail unless the repositories of `manifest` are usable.
    fn check_manifest(manifest: &Rproj) {
        manifest.check_repositories().unwrap();
        ProjRepos::from_manifest(manifest).unwrap().check().unwrap();
    }

    fn import_report(imported: ImportedProject) -> (Rproj, ApplyReport) {
        import_report_with(&imported, &OPTIONS)
    }

    fn import(imported: ImportedProject) -> Rproj {
        import_report(imported).0
    }

    /// Import with `--keep-ppm-snapshots`.
    fn import_keep(imported: ImportedProject) -> Rproj {
        import_report_with(&imported, &KEEP).0
    }

    fn try_merge(
        manifest: &mut Rproj,
        imported: &ImportedProject,
    ) -> Result<ApplyReport, Box<dyn Error>> {
        crate::proj_repos::use_public_ppm();
        apply_imported(manifest, imported, ApplyTo::Existing, &OPTIONS)
    }

    /// Merge `imported` into `manifest`, which must stay valid.
    fn merge(manifest: &mut Rproj, imported: ImportedProject) {
        try_merge(manifest, &imported).unwrap();
        manifest.check_repositories().unwrap();
    }

    /// A repository that an import adds: it only serves the packages that
    /// are pinned to it.
    fn imported_repo(name: &str, url: &str) -> Repository {
        Repository {
            explicit: Some(true),
            ..Repository::at_url(name, url)
        }
    }

    fn bioc_off() -> Repository {
        Repository::disabled(BIOC_REPOSITORY_NAME)
    }

    /// The built-in Bioconductor repository of a record with this
    /// Bioconductor version.
    fn bioc_entry(version: &str) -> Repository {
        Repository {
            version: Some(version.to_string()),
            explicit: Some(true),
            ..Repository::builtin(BIOC_REPOSITORY_NAME)
        }
    }

    fn repository_of(m: &Rproj, package: &str) -> Option<String> {
        match m.dependencies.get(package) {
            Some(Dependency::Detailed(t)) => t.repository.clone(),
            _ => None,
        }
    }

    fn repository_names(m: &Rproj) -> Vec<&str> {
        m.repository.iter().map(|r| r.name.as_str()).collect()
    }

    fn dep_table(m: &Rproj, package: &str) -> DepTable {
        match m.dependencies.get(package) {
            Some(Dependency::Detailed(t)) => (**t).clone(),
            other => panic!("unexpected dependency: {:?}", other),
        }
    }

    fn version_req(version: &str) -> Option<Dependency> {
        Some(Dependency::Version(version.to_string()))
    }

    // ------------------------------------------------------------------------
    // The R requirement

    // A Bioconductor release is built for one R minor version.
    #[test]
    fn a_bioconductor_release_limits_r_to_its_minor_version() {
        let with_r = bioc_imported("3.19", &[cran()], &[]);
        let without_r = ImportedProject {
            r_version: None,
            ..with_r.clone()
        };
        for record in [with_r, without_r] {
            let m = import(record);
            assert_eq!(
                m.dependencies.get("R").cloned(),
                version_req(">= 4.4, < 4.5")
            );
        }
    }

    // Neither an R version, nor a Bioconductor release that tells it.
    #[test]
    fn without_an_r_version_the_r_requirement_stays() {
        crate::proj_repos::use_public_ppm();
        for bioc_version in [None, Some("99.9")] {
            let mut manifest = Rproj::minimal("proj");
            manifest.add_dependency("R", ">= 4.2", false);
            let record = ImportedProject {
                r_version: None,
                bioc_version: bioc_version.map(str::to_string),
                ..imported(&[], &[pkg("cli", "3.6.3", "CRAN")])
            };
            apply_imported(&mut manifest, &record, ApplyTo::New, &OPTIONS).unwrap();
            assert_eq!(
                manifest.dependencies.get("R").cloned(),
                version_req(">= 4.2"),
                "{:?}",
                bioc_version
            );
            assert!(manifest.dependencies.contains_key("cli"));
        }
    }

    // ------------------------------------------------------------------------
    // Packages and their locked versions

    #[test]
    fn locked_versions_are_exact_requirements_of_repository_packages() {
        let (m, report) = import_report(imported(
            &[cran(), repo("internal", INTERNAL_URL)],
            &[
                pkg("cli", "3.6.3", "CRAN"),
                pkg("acme", "1.2-0", "internal"),
                other_pkg("zeta", "1.0.0"),
                git_pkg(
                    "ts",
                    ImportedGit {
                        sha: Some("3f2a9c1".to_string()),
                        ..github("ts")
                    },
                ),
            ],
        ));
        assert_eq!(
            report.locked_versions,
            vec![
                ("acme".to_string(), "= 1.2-0".to_string()),
                ("cli".to_string(), "= 3.6.3".to_string()),
            ]
        );
        assert_eq!(m.dependencies.get("cli").cloned(), version_req("^3.6.3"));
    }

    #[test]
    fn locked_git_shas_are_keyed_like_the_lock_solve() {
        let at = |repo: &str, reference: Option<&str>, sha: &str| ImportedGit {
            reference: reference.map(str::to_string),
            sha: Some(sha.to_string()),
            ..github(repo)
        };
        let (m, report) = import_report(imported(
            &[cran()],
            &[
                git_pkg("a", at("a", Some("main"), "aaaaaaa")),
                git_pkg(
                    "b",
                    ImportedGit {
                        subdir: Some("pkg".to_string()),
                        ..at("b", Some("v1.0.0"), "bbbbbbb")
                    },
                ),
                git_pkg("c", at("c", Some("HEAD"), "ccccccc")),
                git_pkg("d", at("d", None, "ddddddd")),
            ],
        ));
        let key = |repo: &str, refspec: Option<&str>, subdir: Option<&str>| {
            (
                format!("https://github.com/o/{}.git", repo),
                refspec.map(str::to_string),
                subdir.map(str::to_string),
            )
        };
        // `d` has no ref, so the manifest pins its commit.
        assert_eq!(
            report.locked_git_shas,
            vec![
                (key("a", Some("main"), None), "aaaaaaa".to_string()),
                (key("b", Some("v1.0.0"), Some("pkg")), "bbbbbbb".to_string()),
                (key("c", None, None), "ccccccc".to_string()),
            ]
        );
        assert!(report.locked_versions.is_empty());
        let dep = |name: &str| dep_table(&m, name);
        assert_eq!(
            (dep("a").branch.as_deref(), dep("a").rev),
            (Some("main"), None)
        );
        assert_eq!(
            (dep("b").tag.as_deref(), dep("b").branch),
            (Some("v1.0.0"), None)
        );
        assert_eq!(
            (dep("c").branch, dep("c").tag, dep("c").rev),
            (None, None, None)
        );
        assert_eq!(dep("d").rev.as_deref(), Some("ddddddd"));
    }

    #[test]
    fn a_ref_that_is_not_found_is_a_branch_with_a_warning() {
        let (m, report) = import_report(imported(
            &[cran()],
            &[git_pkg(
                "a",
                ImportedGit {
                    reference: Some("missing".to_string()),
                    sha: Some("aaaaaaa".to_string()),
                    ..github("a")
                },
            )],
        ));
        assert_eq!(report.unknown_refs, ["a"]);
        assert_eq!(dep_table(&m, "a").branch.as_deref(), Some("missing"));
        let warnings = report.warnings();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("branch or a tag"));
    }

    #[test]
    fn git_packages_replace_version_requirements() {
        let (m, report) = import_report(imported(
            &[cran()],
            &[
                git_pkg(
                    "ts",
                    ImportedGit {
                        sha: Some("3f2a".to_string()),
                        ..github("ts")
                    },
                ),
                other_pkg("loc", "2.0.0"),
                pkg("cli", "3.6.3", "CRAN"),
            ],
        ));
        assert_eq!(report.other_sources, ["loc"]);
        assert_eq!(
            dep_table(&m, "ts"),
            DepTable {
                git: Some("https://github.com/o/ts.git".to_string()),
                rev: Some("3f2a".to_string()),
                ..Default::default()
            }
        );
        assert_eq!(m.dependencies.get("cli").cloned(), version_req("^3.6.3"));
        // The unsupported source still has its version requirement.
        assert_eq!(m.dependencies.get("loc").cloned(), version_req("^2.0.0"));
        let text = toml::to_string_pretty(&m).unwrap();
        assert_eq!(toml::from_str::<Rproj>(&text).unwrap(), m);
    }

    // ------------------------------------------------------------------------
    // Warnings

    #[test]
    fn there_is_no_warning_if_every_package_is_imported() {
        let (_, report) = import_report(imported(&[cran()], &[pkg("cli", "3.6.3", "CRAN")]));
        assert!(report.warnings().is_empty());
    }

    #[test]
    fn packages_from_an_unlisted_repository_are_reported() {
        let (m, report) = import_report(imported(
            &[cran()],
            &[
                pkg("acme", "1.2.0", "nowhere"),
                pkg("beta", "1.0.0", "nowhere"),
            ],
        ));
        assert_eq!(report.unresolved, ["acme", "beta"]);
        assert_eq!(m.dependencies.get("acme").cloned(), version_req("^1.2.0"));
        let warnings = report.warnings();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].starts_with("2 package(s) in project.lock come from a repository"));
        assert!(warnings[0].ends_with(": acme, beta"), "{}", warnings[0]);
    }

    #[test]
    fn repositories_that_rig_cannot_load_are_not_imported() {
        let (m, report) = import_report(imported(
            &[
                cran(),
                repo("old", "ftp://ftp.example.com/cran"),
                repo("local", "file:///srv/cran"),
            ],
            &[
                pkg("a", "1.0.0", "old"),
                pkg("b", "1.0.0", "file:///srv/cran"),
                pkg("c", "1.0.0", "ftp://ftp.example.com/other"),
                pkg("cli", "3.6.3", "CRAN"),
            ],
        ));
        assert_eq!(report.unresolved, ["a", "b", "c"]);
        assert_eq!(m.repository, vec![bioc_off()]);
        for name in ["a", "b", "c"] {
            assert_eq!(repository_of(&m, name), None, "{}", name);
        }
    }

    #[test]
    fn packages_from_other_sources_are_listed_in_order() {
        let (_, report) = import_report(imported(
            &[cran()],
            &[
                pkg("cli", "3.6.3", "CRAN"),
                other_pkg("zeta", "1.0.0"),
                other_pkg("alpha", "1.0.0"),
                git_pkg("beta", github("beta")),
                bioc_pkg("Biobase", "2.64.0", None),
            ],
        ));
        assert_eq!(
            report.warnings(),
            vec![
                "2 package(s) in project.lock come from a source that rig cannot import \
                  (e.g. a URL or a local file) and may need manual adjustment: alpha, zeta"
                    .to_string()
            ]
        );
    }

    #[test]
    fn git_packages_without_a_location_are_reported() {
        let (m, report) = import_report(imported(
            &[cran()],
            &[
                git_pkg(
                    "gh",
                    ImportedGit {
                        repo: None,
                        ..github("gh")
                    },
                ),
                git_pkg("g", remote(ImportedGitKind::Url)),
                other_pkg("loc", "1.0.0"),
            ],
        ));
        assert_eq!(report.incomplete_git, ["g", "gh"]);
        assert_eq!(report.other_sources, ["loc"]);
        assert_eq!(m.dependencies.get("gh").cloned(), version_req("^0.1.0"));
        let warnings = report.warnings();
        assert_eq!(warnings.len(), 2);
        assert!(
            warnings[1].starts_with("2 package(s) in project.lock come from GitHub, GitLab"),
            "{}",
            warnings[1]
        );
        assert!(warnings[1].ends_with(": g, gh"), "{}", warnings[1]);
    }

    #[test]
    fn git_urls_that_are_not_http_urls_are_reported() {
        let at = |url: &str| ImportedGit {
            sha: Some("abc".to_string()),
            ..git_url(url)
        };
        let (m, report) = import_report(imported(
            &[cran()],
            &[
                git_pkg("ssh", at("git@git.example.com:team/ssh.git")),
                git_pkg("gh", at("git://github.com/o/gh.git")),
                git_pkg("web", at("https://git.example.com/web.git")),
            ],
        ));
        assert_eq!(report.github_git_urls, ["gh"]);
        assert_eq!(report.other_git_urls, ["ssh"]);
        // The SSH URL is kept as it is.
        assert_eq!(
            dep_table(&m, "ssh").git.as_deref(),
            Some("git@git.example.com:team/ssh.git")
        );
        assert_eq!(
            dep_table(&m, "gh").git.as_deref(),
            Some("https://github.com/o/gh.git")
        );
        assert_eq!(
            report.warnings(),
            vec![
                "1 package(s) in project.lock come from a git:// URL of GitHub, which GitHub \
                  does not serve any more; they were imported from the https:// URL: gh"
                    .to_string(),
                "1 package(s) in project.lock come from a git URL that is not an http:// or \
                  https:// URL, and may need manual adjustment: ssh"
                    .to_string(),
            ]
        );
    }

    #[test]
    fn a_strict_import_fails_for_packages_it_cannot_take_from_their_source() {
        let (_, report) = import_report(imported(
            &[cran()],
            &[
                pkg("a", "1.0.0", "nowhere"),
                other_pkg("b", "1.0.0"),
                git_pkg("c", remote(ImportedGitKind::Url)),
                pkg("cli", "3.6.3", "CRAN"),
            ],
        ));
        let msg = report.strict_error().unwrap();
        assert!(
            msg.contains("project.lock has no http:// or https:// URL for: a"),
            "{}",
            msg
        );
        assert!(
            msg.contains("not from a repository or a git remote that rig can use: b, c"),
            "{}",
            msg
        );

        // Packages from a repository the record lists, CRAN, Bioconductor or
        // git need no URL of their own.
        let (_, report) = import_report(imported(
            &[cran(), repo("internal", INTERNAL_URL)],
            &[
                pkg("a", "1.0.0", "internal"),
                pkg("cli", "3.6.3", "CRAN"),
                bioc_pkg("Biobase", "2.64.0", Some("Bioconductor")),
                git_pkg(
                    "ts",
                    ImportedGit {
                        sha: Some("3f2a".to_string()),
                        ..github("ts")
                    },
                ),
            ],
        ));
        assert_eq!(report.strict_error(), None);
    }

    // ------------------------------------------------------------------------
    // Repositories

    #[test]
    fn a_record_without_repositories_adds_none() {
        let m = import(imported(&[], &[]));
        assert!(m.repository.is_empty());
    }

    #[test]
    fn a_single_cran_repository_only_turns_bioconductor_off() {
        let m = import(imported(&[cran()], &[pkg("cli", "3.6.3", "CRAN")]));
        assert_eq!(m.repository, vec![bioc_off()]);
        assert_eq!(m.dependencies.get("cli").cloned(), version_req("^3.6.3"));
        assert_eq!(m.dependencies.get("R").cloned(), version_req(">= 4.4"));
    }

    // Bioconductor is turned off with the repositories that the record does
    // not use, but not if it has a Bioconductor version or a package from it.
    #[test]
    fn bioconductor_stays_on_if_the_record_uses_it() {
        let versioned = import(bioc_imported("3.19", &[cran()], &[]));
        assert!(versioned.repository.iter().all(|r| r.is_enabled()));
        let unversioned = import(imported(
            &[cran()],
            &[bioc_pkg("Biobase", "2.64.0", Some("bioc"))],
        ));
        assert!(unversioned.repository.is_empty());
        assert_eq!(
            repository_of(&unversioned, "Biobase").as_deref(),
            Some("bioc")
        );
    }

    // A package was installed from the repository recorded for it, so the
    // repositories that were added do not serve any other package, even if
    // they come first.
    #[test]
    fn other_repositories_are_kept_in_order_and_only_serve_their_packages() {
        let m = import(imported(
            &[repo("internal", INTERNAL_URL), cran()],
            &[
                pkg("cli", "3.6.3", "CRAN"),
                pkg("acme", "1.2.0", "internal"),
            ],
        ));
        assert_eq!(
            m.repository,
            vec![
                imported_repo("internal", INTERNAL_URL),
                Repository::builtin("cran"),
                bioc_off(),
            ]
        );
        assert_eq!(m.dependencies.get("cli").cloned(), version_req("^3.6.3"));
        assert_eq!(
            dep_table(&m, "acme"),
            DepTable {
                version: Some("^1.2.0".to_string()),
                repository: Some("internal".to_string()),
                ..Default::default()
            }
        );
        let text = toml::to_string_pretty(&m).unwrap();
        assert_eq!(toml::from_str::<Rproj>(&text).unwrap(), m);
    }

    #[test]
    fn cran_is_turned_off_if_the_record_does_not_list_it() {
        let m = import(imported(
            &[repo("internal", INTERNAL_URL)],
            &[pkg("cli", "3.6.3", "internal")],
        ));
        assert_eq!(
            m.repository,
            vec![
                imported_repo("internal", INTERNAL_URL),
                Repository::disabled(CRAN_REPOSITORY_NAME),
                bioc_off(),
            ]
        );
    }

    #[test]
    fn a_cran_named_snapshot_does_not_clash_with_the_builtin() {
        let m = import_keep(imported(
            &[repo(
                "CRAN",
                "https://packagemanager.posit.co/cran/2024-05-01",
            )],
            &[pkg("cli", "3.6.3", "CRAN")],
        ));
        assert_eq!(m.repository[0].name, "CRAN-repo");
        assert_eq!(m.repository[1].enabled, Some(false));
        // The package came from the snapshot, which is not the built-in CRAN.
        assert_eq!(repository_of(&m, "cli").as_deref(), Some("CRAN-repo"));
    }

    #[test]
    fn a_ppm_snapshot_is_the_builtin_cran() {
        for url in [
            "https://packagemanager.posit.co/cran/2024-05-01",
            "https://p3m.dev/cran/__linux__/noble/2024-05-01",
        ] {
            let m = import(imported(
                &[repo("CRAN", url)],
                &[pkg("cli", "3.6.3", "CRAN"), pkg("glue", "1.7.0", url)],
            ));
            assert_eq!(m.repository, vec![bioc_off()], "{}", url);
            assert_eq!(repository_of(&m, "cli"), None, "{}", url);
            assert_eq!(repository_of(&m, "glue"), None, "{}", url);
        }
    }

    #[test]
    fn a_ppm_snapshot_of_bioconductor_is_the_builtin_bioconductor() {
        let snapshot = "https://p3m.dev/bioconductor/2024-05-01/packages/3.19/bioc";
        let m = import(bioc_imported(
            "3.19",
            &[cran(), bioc_repo("BioCsoft", snapshot)],
            &[bioc_pkg("Biobase", "2.64.0", None)],
        ));
        assert_eq!(m.repository, vec![bioc_entry("3.19")]);
        assert_eq!(repository_of(&m, "Biobase").as_deref(), Some("bioc"));
    }

    // A private repository may have its own packages or its own policy, e.g.
    // blocked versions, so it is never the built-in CRAN.
    #[test]
    fn a_private_cran_is_kept() {
        for url in [
            "https://ppm.example.com/cran/latest",
            "https://cran.example.com",
        ] {
            let m = import(imported(
                &[repo("CRAN", url)],
                &[pkg("cli", "3.6.3", "CRAN")],
            ));
            assert_eq!(
                repository_names(&m),
                ["CRAN-repo", "cran", "bioc"],
                "{}",
                url
            );
            assert_eq!(repository_of(&m, "cli").as_deref(), Some("CRAN-repo"));
        }
    }

    // A private PPM snapshot is its repository at `latest`, like a public
    // snapshot is the built-in CRAN, which is not a snapshot.
    #[test]
    fn a_private_ppm_snapshot_is_its_repository_at_latest() {
        let snapshot = "https://ppm.example.com/cran/__linux__/jammy/2024-05-01";
        let latest = "https://ppm.example.com/cran/latest";
        let m = import(imported(
            &[repo("CRAN", snapshot)],
            &[pkg("cli", "3.6.3", "CRAN"), pkg("glue", "1.7.0", snapshot)],
        ));
        assert_eq!(m.repository[0], imported_repo("CRAN-repo", latest));
        assert_eq!(repository_of(&m, "cli").as_deref(), Some("CRAN-repo"));
        assert_eq!(repository_of(&m, "glue").as_deref(), Some("CRAN-repo"));

        let m = import_keep(imported(
            &[repo("CRAN", snapshot)],
            &[pkg("cli", "3.6.3", "CRAN")],
        ));
        assert_eq!(
            m.repository[0],
            imported_repo("CRAN-repo", "https://ppm.example.com/cran/2024-05-01")
        );
    }

    #[test]
    fn two_names_for_one_url_are_one_repository() {
        let m = import(imported(
            &[
                cran(),
                repo("one", "https://pkgs.example.com/prod/"),
                repo("two", INTERNAL_URL),
            ],
            &[pkg("acme", "1.2.0", "two")],
        ));
        assert_eq!(repository_names(&m), ["cran", "one", "bioc"]);
        assert_eq!(repository_of(&m, "acme").as_deref(), Some("one"));
    }

    #[test]
    fn urls_that_differ_in_case_or_scheme_are_different_repositories() {
        let m = import(imported(
            &[
                cran(),
                repo("a", "https://Host.example.com/Prod"),
                repo("b", "https://host.example.com/prod"),
                repo("c", "http://host.example.com/prod"),
                repo("d", "HTTPS://HOST.example.com/Prod/"),
            ],
            &[pkg("acme", "1.2.0", "d")],
        ));
        assert_eq!(repository_names(&m), ["cran", "a", "b", "c", "bioc"]);
        // `d` is `a`, with the case of the scheme and host aside.
        assert_eq!(repository_of(&m, "acme").as_deref(), Some("a"));
    }

    #[test]
    fn a_repository_url_that_is_not_listed_is_added() {
        let m = import(imported(
            &[cran()],
            &[
                pkg("cli", "3.6.3", "CRAN"),
                pkg("acme", "1.2.0", "https://pkgs.example.com/prod/"),
                pkg("acme2", "1.0.0", INTERNAL_URL),
            ],
        ));
        assert_eq!(
            m.repository,
            vec![
                Repository::builtin("cran"),
                imported_repo("pkgs.example.com-prod", "https://pkgs.example.com/prod/"),
                bioc_off(),
            ]
        );
        assert_eq!(
            repository_of(&m, "acme").as_deref(),
            Some("pkgs.example.com-prod")
        );
        assert_eq!(
            repository_of(&m, "acme2").as_deref(),
            Some("pkgs.example.com-prod")
        );
        assert_eq!(repository_of(&m, "cli"), None);
    }

    #[test]
    fn a_repository_url_that_is_not_listed_can_have_a_name() {
        let reference = ImportedRepoRef::Url {
            url: INTERNAL_URL.to_string(),
            name: Some("internal".to_string()),
        };
        let m = import(imported(
            &[cran()],
            &[package(
                "acme",
                "1.0.0",
                ImportedSource::Repository(Some(reference)),
            )],
        ));
        assert_eq!(m.repository[1], imported_repo("internal", INTERNAL_URL));
        assert_eq!(repository_of(&m, "acme").as_deref(), Some("internal"));
    }

    #[test]
    fn a_listed_repository_url_is_not_added_twice() {
        let m = import_keep(imported(
            &[
                cran(),
                repo("snap", "https://packagemanager.posit.co/cran/2024-05-01"),
            ],
            &[pkg(
                "cli",
                "3.6.3",
                "https://packagemanager.posit.co/cran/__linux__/jammy/2024-05-01",
            )],
        ));
        assert_eq!(m.repository.len(), 3);
        assert_eq!(repository_of(&m, "cli").as_deref(), Some("snap"));
    }

    #[test]
    fn a_cran_url_that_is_not_listed_is_the_builtin_cran() {
        let m = import(imported(
            &[repo("internal", INTERNAL_URL)],
            &[pkg("cli", "3.6.3", "https://cloud.r-project.org")],
        ));
        assert_eq!(
            m.repository,
            vec![
                imported_repo("internal", INTERNAL_URL),
                Repository::builtin("cran"),
                bioc_off(),
            ]
        );
        assert_eq!(repository_of(&m, "cli"), None);
    }

    // R tools record RSPM for packages from Posit Package Manager, even if the
    // record only lists CRAN, and a package may say it came from CRAN when
    // the record does not list it.
    #[test]
    fn a_package_from_a_cran_alias_is_from_the_builtin_cran() {
        let m = import(imported(&[cran()], &[pkg("renv", "1.1.7", "RSPM")]));
        assert_eq!(m.repository, vec![bioc_off()]);
        assert_eq!(repository_of(&m, "renv"), None);

        for name in ["CRAN", "RSPM"] {
            let m = import(imported(
                &[repo("internal", INTERNAL_URL)],
                &[pkg("cli", "3.6.3", name)],
            ));
            assert_eq!(m.repository.len(), 3);
            assert_eq!(m.repository[1], Repository::builtin("cran"));
            assert_eq!(repository_of(&m, "cli"), None);
        }
    }

    #[test]
    fn a_listed_cran_alias_is_that_repository() {
        let m = import_keep(imported(
            &[
                repo("RSPM", "https://packagemanager.posit.co/cran/2024-05-01"),
                cran(),
            ],
            &[pkg("acme", "1.0.0", "RSPM")],
        ));
        assert_eq!(m.repository[0].name, "RSPM");
        assert_eq!(repository_of(&m, "acme").as_deref(), Some("RSPM"));
    }

    // A Linux binary URL only works on one distribution.
    #[test]
    fn linux_binary_urls_are_imported_as_source_urls() {
        let snapshot = "https://p3m.dev/cran/__linux__/noble/2024-05-01";
        let private = "https://ppm.example.com/cran/__linux__/jammy/latest/";
        let m = import_keep(imported(
            &[repo("CRAN", snapshot)],
            &[pkg("cli", "3.6.3", "CRAN"), pkg("acme", "1.2.0", private)],
        ));
        assert_eq!(
            m.repository,
            vec![
                imported_repo("CRAN-repo", "https://p3m.dev/cran/2024-05-01"),
                imported_repo(
                    "ppm.example.com-cran-latest",
                    "https://ppm.example.com/cran/latest/"
                ),
                Repository::disabled(CRAN_REPOSITORY_NAME),
                bioc_off(),
            ]
        );
    }

    #[test]
    fn a_linux_binary_url_of_a_listed_repository_is_that_repository() {
        let source = "https://p3m.dev/cran/2024-05-01";
        let binary = "https://p3m.dev/cran/__linux__/noble/2024-05-01";
        let m = import_keep(imported(
            &[repo("snap", source)],
            &[pkg("cli", "3.6.3", binary)],
        ));
        assert_eq!(m.repository.len(), 3);
        assert_eq!(repository_of(&m, "cli").as_deref(), Some("snap"));
    }

    #[test]
    fn a_private_linux_binary_bioconductor_is_imported_as_its_source_url() {
        let binary =
            "https://ppm.example.com/bioconductor/__linux__/noble/latest/packages/3.19/bioc";
        let m = import(bioc_imported(
            "3.19",
            &[cran(), bioc_repo("BioCsoft", binary)],
            &[bioc_pkg("Biobase", "2.64.0", None)],
        ));
        let entry = m.repository.iter().find(|r| r.name == "BioCsoft").unwrap();
        assert_eq!(entry.url.as_deref(), Some(PRIVATE_BIOC_URL));
        assert_eq!(entry.explicit, None);
    }

    // ------------------------------------------------------------------------
    // Bioconductor

    #[test]
    fn a_package_from_a_repository_named_bioc_is_from_the_builtin_bioconductor() {
        for repository in ["bioc", "Bioconductor"] {
            let m = import(imported(
                &[cran()],
                &[bioc_pkg("Biobase", "2.64.0", Some(repository))],
            ));
            assert_eq!(
                repository_of(&m, "Biobase").as_deref(),
                Some("bioc"),
                "{}",
                repository
            );
        }
    }

    #[test]
    fn a_bioconductor_package_is_not_taken_from_a_cran_repository_of_that_name() {
        let m = import(bioc_imported(
            "3.19",
            &[cran(), repo("Bioconductor", INTERNAL_URL)],
            &[bioc_pkg("Biobase", "2.64.0", None)],
        ));
        assert_eq!(repository_of(&m, "Biobase").as_deref(), Some("bioc"));
    }

    // The built-in Bioconductor repository includes the listed ones of its
    // release, from Bioconductor itself or from Posit Package Manager.
    #[test]
    fn listed_bioconductor_repositories_are_the_builtin_one() {
        for (cran_url, bioc_url) in [
            (
                "https://cloud.r-project.org",
                "https://bioconductor.org/packages/3.19",
            ),
            (
                "https://packagemanager.posit.co/cran/__linux__/jammy/latest",
                "https://packagemanager.posit.co/bioconductor/__linux__/jammy/latest/packages/3.19",
            ),
        ] {
            let m = import(bioc_imported(
                "3.19",
                &[
                    repo("CRAN", cran_url),
                    bioc_repo("BioCsoft", &format!("{}/bioc", bioc_url)),
                    bioc_repo("BioCann", &format!("{}/data/annotation", bioc_url)),
                ],
                &[
                    pkg("limma", "3.60.0", "BioCsoft"),
                    pkg("markdown", "1.0", "CRAN"),
                ],
            ));
            assert_eq!(m.repository, vec![bioc_entry("3.19")], "{}", bioc_url);
            assert_eq!(repository_of(&m, "limma").as_deref(), Some("bioc"));
            assert_eq!(repository_of(&m, "markdown"), None);
        }
    }

    // The built-in Bioconductor repository is served by the public Posit
    // Package Manager, so a private instance stays a repository of its own:
    // the import must not drop the server the record installs from.
    #[test]
    fn a_private_package_manager_bioconductor_is_kept() {
        for url in [PRIVATE_BIOC_URL, BIOC_SNAPSHOT_URL] {
            let m = import(bioc_imported(
                "3.19",
                &[cran(), bioc_repo("BioCsoft", url)],
                &[],
            ));
            assert_eq!(
                repository_names(&m),
                ["bioc", "cran", "BioCsoft"],
                "{}",
                url
            );
            let entry = m.repository.iter().find(|r| r.name == "BioCsoft").unwrap();
            assert_eq!(entry.url.as_deref(), Some(PRIVATE_BIOC_URL), "{}", url);
        }
    }

    #[test]
    fn a_bioconductor_repository_of_another_release_is_kept() {
        let url = "https://bioconductor.org/packages/3.18/bioc";
        let m = import(bioc_imported(
            "3.19",
            &[cran(), bioc_repo("BioCsoft", url)],
            &[],
        ));
        assert_eq!(repository_names(&m), ["bioc", "cran", "BioCsoft"]);
    }

    // A listed Bioconductor repository that is not the built-in one serves the
    // packages of Bioconductor, instead of the public one.
    #[test]
    fn bioconductor_packages_are_served_by_a_listed_private_bioconductor() {
        for url in [PRIVATE_BIOC_URL, BIOC_SNAPSHOT_URL] {
            let m = import(bioc_imported(
                "3.19",
                &[cran(), bioc_repo("BioCsoft", url)],
                &[bioc_pkg("Biobase", "2.64.0", None)],
            ));
            assert_eq!(repository_of(&m, "Biobase"), None, "{}", url);
            let entry = m.repository.iter().find(|r| r.name == "BioCsoft").unwrap();
            assert_eq!(entry.explicit, None, "{}", url);
        }
    }

    // The packages that name a private repository are pinned to it, so a
    // package that is also on CRAN is not taken from there.
    #[test]
    fn a_bioconductor_package_that_names_a_private_repository_is_pinned_to_it() {
        let m = import(bioc_imported(
            "3.19",
            &[cran(), bioc_repo("BioCsoft", PRIVATE_BIOC_URL)],
            &[
                bioc_pkg("limma", "3.60.0", Some("BioCsoft")),
                bioc_pkg("Biobase", "2.64.0", None),
            ],
        ));
        assert_eq!(repository_of(&m, "limma").as_deref(), Some("BioCsoft"));
        assert_eq!(repository_of(&m, "Biobase"), None);
    }

    // A repository called `Bioconductor` that is not one of the Bioconductor
    // repositories is preferred for the packages that name it.
    #[test]
    fn a_bioconductor_package_that_names_a_listed_alias_is_pinned_to_it() {
        for private_bioc in [false, true] {
            let mut repositories = vec![cran(), repo("Bioconductor", INTERNAL_URL)];
            if private_bioc {
                repositories.push(bioc_repo("BioCsoft", PRIVATE_BIOC_URL));
            }
            let m = import(bioc_imported(
                "3.19",
                &repositories,
                &[
                    bioc_pkg("limma", "3.60.0", Some("Bioconductor")),
                    bioc_pkg("Biobase", "2.64.0", None),
                ],
            ));
            assert_eq!(
                repository_of(&m, "limma").as_deref(),
                Some("Bioconductor"),
                "{}",
                private_bioc
            );
            let biobase = (!private_bioc).then_some("bioc");
            assert_eq!(
                repository_of(&m, "Biobase").as_deref(),
                biobase,
                "{}",
                private_bioc
            );
        }
    }

    // The built-in repository is explicit next to a private one, so a package
    // that names the public repository is pinned to it.
    #[test]
    fn a_bioconductor_package_that_names_the_public_repository_is_pinned_to_it() {
        let m = import(bioc_imported(
            "3.19",
            &[
                cran(),
                bioc_repo("BioCsoft", "https://bioconductor.org/packages/3.19/bioc"),
                bioc_repo(
                    "BioCann",
                    "https://ppm.example.com/bioconductor/latest/packages/3.19/data/annotation",
                ),
            ],
            &[
                bioc_pkg("limma", "3.60.0", Some("BioCsoft")),
                bioc_pkg("Biobase", "2.64.0", None),
            ],
        ));
        assert_eq!(repository_of(&m, "limma").as_deref(), Some("bioc"));
        assert_eq!(repository_of(&m, "Biobase"), None);
    }

    // Without a Bioconductor version these are repositories like any other.
    #[test]
    fn bioconductor_repositories_without_a_version_are_kept_and_explicit() {
        let url = "https://bioconductor.org/packages/3.8/bioc";
        let m = import(imported(
            &[bioc_repo("BioCsoft", url), cran()],
            &[pkg("cli", "3.6.3", "CRAN")],
        ));
        assert_eq!(
            m.repository,
            vec![
                imported_repo("BioCsoft", url),
                Repository::builtin("cran"),
                bioc_off(),
            ]
        );
    }

    // Without a Bioconductor version the built-in repository does not stand
    // for the listed ones, so a Bioconductor package stays in its own.
    #[test]
    fn bioconductor_packages_without_a_version_stay_in_their_repository() {
        let m = import(imported(
            &[
                cran(),
                bioc_repo(
                    "BioCsoft",
                    "https://pkgs.example.com/bioconductor/packages/3.8/bioc",
                ),
            ],
            &[
                bioc_pkg("limma", "3.38.3", Some("BioCsoft")),
                bioc_pkg("Biobase", "2.42.0", None),
            ],
        ));
        assert_eq!(repository_of(&m, "limma").as_deref(), Some("BioCsoft"));
        assert_eq!(repository_of(&m, "Biobase").as_deref(), Some("BioCsoft"));
    }

    const ANNOTATION_URL: &str =
        "https://pkgs.example.com/bioconductor/packages/3.8/data/annotation";

    // The software repository, wherever it is listed.
    #[test]
    fn bioconductor_packages_without_a_version_are_from_the_software_repository() {
        let m = import(imported(
            &[
                cran(),
                bioc_repo("BioCann", ANNOTATION_URL),
                bioc_repo("BioCsoft", PRIVATE_BIOC_URL),
            ],
            &[bioc_pkg("Biobase", "2.42.0", None)],
        ));
        assert_eq!(repository_of(&m, "Biobase").as_deref(), Some("BioCsoft"));
    }

    // Without it, the first that may have software packages, whatever its
    // name, but not one of annotation data.
    #[test]
    fn bioconductor_packages_without_a_version_are_from_a_repository_of_software() {
        let m = import(imported(
            &[
                cran(),
                repo("internal", INTERNAL_URL),
                bioc_repo("BioCann", ANNOTATION_URL),
                bioc_repo("mirror", PRIVATE_BIOC_URL),
            ],
            &[bioc_pkg("Biobase", "2.42.0", None)],
        ));
        assert_eq!(repository_of(&m, "Biobase").as_deref(), Some("mirror"));

        let m = import(imported(
            &[cran(), bioc_repo("BioCann", ANNOTATION_URL)],
            &[bioc_pkg("Biobase", "2.42.0", None)],
        ));
        assert_eq!(repository_of(&m, "Biobase").as_deref(), Some("bioc"));
    }

    // If the layout of a repository is unknown, its name tells whether it has
    // software packages.
    #[test]
    fn bioconductor_packages_without_a_version_are_not_from_a_data_repository() {
        for name in BIOC_OTHER_NAMES {
            let m = import(imported(
                &[cran(), bioc_repo(name, "https://data.example.com/bioc")],
                &[bioc_pkg("Biobase", "2.42.0", None)],
            ));
            assert_eq!(repository_of(&m, "Biobase").as_deref(), Some("bioc"));
        }

        let m = import(imported(
            &[cran(), bioc_repo("mirror", "https://data.example.com/bioc")],
            &[bioc_pkg("Biobase", "2.42.0", None)],
        ));
        assert_eq!(repository_of(&m, "Biobase").as_deref(), Some("mirror"));
    }

    // A repository that the record does not list, or that rig cannot use,
    // is reported, not replaced by another one.
    #[test]
    fn bioconductor_packages_from_unusable_repositories_are_reported() {
        let (m, report) = import_report(imported(
            &[
                cran(),
                bioc_repo(
                    "BioCsoft",
                    "https://pkgs.example.com/bioconductor/packages/3.8/bioc",
                ),
            ],
            &[
                bioc_pkg("a", "1.0.0", Some("private")),
                bioc_pkg("b", "1.0.0", Some("ftp://example.com/bioc")),
            ],
        ));
        assert_eq!(report.unresolved, ["a", "b"]);
        assert_eq!(repository_of(&m, "a"), None);
        assert_eq!(repository_of(&m, "b"), None);
    }

    // ------------------------------------------------------------------------
    // Merging into an existing manifest

    #[test]
    fn merging_does_not_turn_bioconductor_off() {
        let mut manifest = Rproj::minimal("proj");
        merge(
            &mut manifest,
            imported(&[cran()], &[pkg("cli", "3.6.3", "CRAN")]),
        );
        assert!(manifest.repository.is_empty());
    }

    #[test]
    fn merging_keeps_the_existing_repositories() {
        let mut manifest = Rproj::minimal("proj");
        manifest
            .repository
            .push(Repository::at_url("internal", "https://old.example.com"));
        merge(
            &mut manifest,
            imported(
                &[
                    repo("internal", INTERNAL_URL),
                    repo("extra", "https://extra.example.com"),
                ],
                &[pkg("acme", "1.2.0", "internal")],
            ),
        );
        // The built-in CRAN of the manifest is not turned off, and the
        // repository of the same name as one of the manifest, but at another
        // URL, is one of its own that the package is pinned to.
        assert_eq!(
            manifest.repository,
            vec![
                Repository::at_url("internal", "https://old.example.com"),
                imported_repo("internal-repo", INTERNAL_URL),
                imported_repo("extra", "https://extra.example.com"),
            ]
        );
        assert_eq!(
            repository_of(&manifest, "acme").as_deref(),
            Some("internal-repo")
        );
    }

    #[test]
    fn a_repository_of_the_manifest_at_the_same_url_is_reused() {
        let mut manifest = Rproj::minimal("proj");
        manifest
            .repository
            .push(Repository::at_url("mine", "https://pkgs.example.com/prod/"));
        merge(
            &mut manifest,
            imported(
                &[repo("internal", INTERNAL_URL)],
                &[pkg("acme", "1.2.0", "internal")],
            ),
        );
        assert_eq!(manifest.repository.len(), 1);
        assert_eq!(repository_of(&manifest, "acme").as_deref(), Some("mine"));
    }

    // A package that was installed from CRAN is not taken from the repository
    // the manifest pinned it to.
    #[test]
    fn a_package_from_cran_loses_the_pin_of_the_manifest() {
        let mut manifest = Rproj::minimal("proj");
        manifest
            .repository
            .push(Repository::at_url("internal", INTERNAL_URL));
        manifest.dependencies.insert(
            "cli".to_string(),
            Dependency::Detailed(Box::new(DepTable {
                version: Some("^3.0.0".to_string()),
                repository: Some("internal".to_string()),
                ..Default::default()
            })),
        );
        manifest.dependencies.insert(
            "ts".to_string(),
            Dependency::Detailed(Box::new(DepTable {
                git: Some("https://github.com/x/ts".to_string()),
                ..Default::default()
            })),
        );
        merge(
            &mut manifest,
            imported(
                &[cran()],
                &[pkg("cli", "3.6.3", "CRAN"), pkg("ts", "0.1.0", "CRAN")],
            ),
        );
        assert_eq!(
            manifest.dependencies.get("cli").cloned(),
            version_req("^3.6.3")
        );
        // A git source stays as it is.
        assert!(dep_table(&manifest, "ts").git.is_some());
    }

    // A package that the manifest takes from git, a URL or a path keeps that
    // source, but a strict import cannot take it from where it was installed
    // from.
    #[test]
    fn merging_keeps_the_existing_source_of_a_repository_package() {
        let mut manifest = Rproj::minimal("proj");
        manifest.dependencies.insert(
            "a".to_string(),
            Dependency::Detailed(Box::new(DepTable {
                git: Some("https://github.com/acme/a.git".to_string()),
                ..Default::default()
            })),
        );
        let record = imported(
            &[cran()],
            &[pkg("a", "1.0.0", "CRAN"), pkg("b", "1.0.0", "CRAN")],
        );
        let report = try_merge(&mut manifest, &record).unwrap();
        assert_eq!(report.kept_sources, ["a"]);
        assert!(dep_table(&manifest, "a").git.is_some());
        let msg = report.strict_error().unwrap();
        assert!(
            msg.contains("takes them from git, a URL or a local path: a"),
            "{}",
            msg
        );
    }

    // So does one that another table of the manifest takes from elsewhere,
    // as the lock would take it from there, too.
    #[test]
    fn merging_finds_existing_sources_in_every_table() {
        let git = || {
            Dependency::Detailed(Box::new(DepTable {
                git: Some("https://github.com/acme/a.git".to_string()),
                ..Default::default()
            }))
        };
        let mut manifest = Rproj::minimal("proj");
        let mut group = crate::rproj::Group::default();
        group.dependencies.insert("a".to_string(), git());
        manifest.dependency_groups.insert("dev".to_string(), group);
        manifest.linking_dependencies.insert("b".to_string(), git());
        let record = imported(
            &[cran()],
            &[pkg("a", "1.0.0", "CRAN"), pkg("b", "1.0.0", "CRAN")],
        );
        let report = try_merge(&mut manifest, &record).unwrap();
        assert_eq!(report.kept_sources, ["a", "b"]);
    }

    // A pin does not replace a git or other source of the manifest, which
    // could not have a repository too.
    #[test]
    fn pins_do_not_override_other_sources() {
        let mut manifest = Rproj::minimal("proj");
        manifest.dependencies.insert(
            "acme".to_string(),
            Dependency::Detailed(Box::new(DepTable {
                git: Some("https://github.com/x/acme".to_string()),
                ..Default::default()
            })),
        );
        assert!(!set_repository(&mut manifest, "acme", Some("internal")));
        manifest.check_repositories().unwrap();
    }

    // A package that was installed from git is no longer taken from the
    // repository the manifest pinned it to, nor limited to its version
    // requirement, in every table that lists it, so that the manifest has one
    // source for it. Its flags stay.
    #[test]
    fn a_git_package_replaces_its_entries_in_the_manifest() {
        let mut manifest = Rproj::minimal("proj");
        manifest
            .repository
            .push(Repository::at_url("internal", INTERNAL_URL));
        let pinned = DepTable {
            version: Some("^2.0.0".to_string()),
            repository: Some("internal".to_string()),
            ..Default::default()
        };
        manifest.dependencies.insert(
            "ts".to_string(),
            Dependency::Detailed(Box::new(DepTable {
                attach: Some(true),
                ..pinned.clone()
            })),
        );
        manifest
            .dependency_groups
            .entry("dev".to_string())
            .or_default()
            .dependencies
            .insert(
                "ts".to_string(),
                Dependency::Detailed(Box::new(DepTable {
                    vignette_builder: Some(true),
                    ..pinned
                })),
            );
        manifest
            .linking_dependencies
            .insert("ts".to_string(), Dependency::Version("^2.0.0".to_string()));
        merge(
            &mut manifest,
            imported(
                &[cran()],
                &[git_pkg(
                    "ts",
                    ImportedGit {
                        sha: Some("3f2a".to_string()),
                        ..github("ts")
                    },
                )],
            ),
        );
        let git = DepTable {
            git: Some("https://github.com/o/ts.git".to_string()),
            rev: Some("3f2a".to_string()),
            ..Default::default()
        };
        let detailed = |t: DepTable| Some(Dependency::Detailed(Box::new(t)));
        assert_eq!(
            manifest.dependencies.get("ts").cloned(),
            detailed(DepTable {
                attach: Some(true),
                ..git.clone()
            })
        );
        assert_eq!(
            manifest.linking_dependencies.get("ts").cloned(),
            detailed(git.clone())
        );
        assert_eq!(
            manifest.dependency_groups["dev"]
                .dependencies
                .get("ts")
                .cloned(),
            detailed(DepTable {
                vignette_builder: Some(true),
                ..git
            })
        );
        assert!(manifest.repository_pins().unwrap().is_empty());
    }

    // An existing entry for a private Bioconductor serves the Bioconductor
    // packages, so it cannot be explicit.
    #[test]
    fn an_existing_private_bioconductor_is_not_explicit() {
        let mut manifest = Rproj::minimal("proj");
        manifest
            .repository
            .push(imported_repo("mirror", PRIVATE_BIOC_URL));
        merge(
            &mut manifest,
            bioc_imported(
                "3.19",
                &[cran(), bioc_repo("BioCsoft", PRIVATE_BIOC_URL)],
                &[bioc_pkg("Biobase", "2.64.0", None)],
            ),
        );
        assert_eq!(manifest.repository[0].name, "mirror");
        assert_eq!(manifest.repository[0].explicit, None);
        assert_eq!(repository_of(&manifest, "Biobase"), None);
    }

    #[test]
    fn merging_records_the_bioconductor_version() {
        let record = bioc_imported("3.19", &[cran()], &[bioc_pkg("Biobase", "2.64.0", None)]);
        let mut manifest = Rproj::minimal("proj");
        merge(&mut manifest, record.clone());
        // Not explicit: the packages of the manifest that are not pinned keep
        // using Bioconductor.
        assert_eq!(
            manifest.repository,
            vec![Repository {
                version: Some("3.19".to_string()),
                ..Repository::builtin("bioc")
            }]
        );
        assert_eq!(repository_of(&manifest, "Biobase").as_deref(), Some("bioc"));

        // An existing entry is kept as it is.
        let mut manifest = Rproj::minimal("proj");
        manifest.repository.push(Repository {
            version: Some("3.18".to_string()),
            ..Repository::builtin("bioc")
        });
        merge(&mut manifest, record);
        assert_eq!(manifest.repository.len(), 1);
        assert_eq!(manifest.repository[0].version.as_deref(), Some("3.18"));
    }

    #[test]
    fn merging_keeps_private_bioconductor_ahead_of_the_built_in() {
        let mut manifest = Rproj::minimal("proj");
        merge(
            &mut manifest,
            bioc_imported(
                "3.19",
                &[
                    bioc_repo(
                        "BioCsoft",
                        "https://pkgs.example.com/bioconductor/packages/3.19/bioc",
                    ),
                    cran(),
                ],
                &[bioc_pkg("Biobase", "2.64.0", None)],
            ),
        );
        assert_eq!(repository_names(&manifest), ["BioCsoft", "bioc"]);
    }

    // A dependency that comes from git, a URL or a path is not pinned, so the
    // repository it would have been pinned to may be turned off.
    #[test]
    fn merging_does_not_pin_to_a_repository_that_is_turned_off() {
        crate::proj_repos::use_public_ppm();
        let record = bioc_imported("3.19", &[cran()], &[bioc_pkg("Biobase", "2.64.0", None)]);
        let bioc_off_manifest = || {
            let mut manifest = Rproj::minimal("proj");
            manifest.repository.push(bioc_off());
            manifest
        };

        let err = try_merge(&mut bioc_off_manifest(), &record).unwrap_err();
        assert!(err.to_string().contains("turned off"), "{}", err);

        let mut manifest = bioc_off_manifest();
        manifest.dependencies.insert(
            "Biobase".to_string(),
            Dependency::Detailed(Box::new(DepTable {
                git: Some("https://github.com/x/Biobase".to_string()),
                ..Default::default()
            })),
        );
        try_merge(&mut manifest, &record).unwrap();
        assert_eq!(repository_of(&manifest, "Biobase"), None);
    }

    #[test]
    fn merging_does_not_pin_a_package_to_two_repositories() {
        crate::proj_repos::use_public_ppm();
        let mut manifest = Rproj::minimal("proj");
        manifest
            .repository
            .push(Repository::at_url("other", "https://other.example.com"));
        manifest
            .dependency_groups
            .entry("dev".to_string())
            .or_default()
            .dependencies
            .insert(
                "acme".to_string(),
                Dependency::Detailed(Box::new(DepTable {
                    repository: Some("other".to_string()),
                    ..Default::default()
                })),
            );
        let record = imported(
            &[repo("internal", INTERNAL_URL)],
            &[pkg("acme", "1.2.0", "internal")],
        );
        let err = try_merge(&mut manifest, &record).unwrap_err();
        assert!(err.to_string().contains("two repositories"), "{}", err);
    }

    // A package from CRAN can come from another repository that serves every
    // package, e.g. a CRAN mirror, but not from nowhere.
    #[test]
    fn merging_a_cran_package_needs_a_repository_that_serves_it() {
        crate::proj_repos::use_public_ppm();
        let record = imported(&[cran()], &[pkg("cli", "3.6.3", "CRAN")]);
        let mut manifest = Rproj::minimal("proj");
        manifest
            .repository
            .push(Repository::disabled(CRAN_REPOSITORY_NAME));
        let err = try_merge(&mut manifest, &record).unwrap_err();
        assert!(err.to_string().contains("Turn CRAN on"), "{}", err);

        manifest
            .repository
            .push(Repository::at_url("mirror", INTERNAL_URL));
        try_merge(&mut manifest, &record).unwrap();
        assert_eq!(repository_of(&manifest, "cli"), None);
    }

    // A package that another table of the manifest pins comes from there.
    #[test]
    fn merging_a_cran_package_pinned_elsewhere_does_not_need_cran() {
        crate::proj_repos::use_public_ppm();
        let mut manifest = Rproj::minimal("proj");
        manifest.repository.extend([
            Repository::disabled(CRAN_REPOSITORY_NAME),
            imported_repo("internal", INTERNAL_URL),
        ]);
        manifest
            .dependency_groups
            .entry("dev".to_string())
            .or_default()
            .dependencies
            .insert(
                "cli".to_string(),
                Dependency::Detailed(Box::new(DepTable {
                    repository: Some("internal".to_string()),
                    ..Default::default()
                })),
            );
        let record = imported(&[cran()], &[pkg("cli", "3.6.3", "CRAN")]);
        try_merge(&mut manifest, &record).unwrap();
        assert_eq!(repository_of(&manifest, "cli"), None);
    }

    // ------------------------------------------------------------------------
    // Git remotes

    /// The `git` dependency of `remote`.
    fn git_dep(remote: ImportedGit) -> DepTable {
        remote.to_dep_table().unwrap()
    }

    #[test]
    fn git_remotes_are_at_their_branch_or_commit() {
        let at = |reference: Option<&str>, sha: Option<&str>| {
            git_dep(ImportedGit {
                reference: reference.map(str::to_string),
                sha: sha.map(str::to_string),
                ..github("r")
            })
        };
        // The branch, or tag: `rproj.lock` gets the commit.
        let t = at(Some("main"), Some("3f2a9c1"));
        assert_eq!((t.branch.as_deref(), t.rev), (Some("main"), None));
        assert_eq!(at(Some("v1.2.0"), None).branch.as_deref(), Some("v1.2.0"));
        // The default branch.
        let t = at(Some("HEAD"), Some("3f2a9c1"));
        assert_eq!((t.branch, t.tag, t.rev), (None, None, None));
        // Without a ref, the commit is all there is.
        assert_eq!(at(None, Some("3f2a9c1")).rev.as_deref(), Some("3f2a9c1"));
        // A ref that is a commit.
        let t = at(Some("3f2a9c1e"), Some("3f2a9c1e"));
        assert_eq!((t.branch, t.rev.as_deref()), (None, Some("3f2a9c1e")));

        let t = git_dep(ImportedGit {
            subdir: Some("pkg".to_string()),
            ..github("r")
        });
        assert_eq!(t.subdir.as_deref(), Some("pkg"));
    }

    #[test]
    fn git_remotes_on_a_host_are_https_urls_of_the_host() {
        use ImportedGitKind::{Bitbucket, GitHub, GitLab};
        let on = |kind: ImportedGitKind, host: Option<&str>, username: &str, repo: &str| {
            git_dep(ImportedGit {
                host: host.map(str::to_string),
                username: Some(username.to_string()),
                repo: Some(repo.to_string()),
                ..remote(kind)
            })
            .git
            .unwrap()
        };
        // The host, or its web API.
        for (kind, host, git) in [
            (GitHub, None, "https://github.com/o/r.git"),
            (GitHub, Some("github.com"), "https://github.com/o/r.git"),
            (GitHub, Some("api.github.com"), "https://github.com/o/r.git"),
            (GitHub, Some("API.GitHub.com"), "https://github.com/o/r.git"),
            (
                GitHub,
                Some("https://api.github.com"),
                "https://github.com/o/r.git",
            ),
            (
                GitHub,
                Some("github.example.com"),
                "https://github.example.com/o/r.git",
            ),
            (
                GitHub,
                Some("github.example.com/api/v3"),
                "https://github.example.com/o/r.git",
            ),
            (
                GitHub,
                Some("https://github.example.com/api/v3/"),
                "https://github.example.com/o/r.git",
            ),
            (GitLab, None, "https://gitlab.com/o/r.git"),
            (
                GitLab,
                Some("gitlab.example.com"),
                "https://gitlab.example.com/o/r.git",
            ),
            (Bitbucket, None, "https://bitbucket.org/o/r.git"),
            (
                Bitbucket,
                Some("api.bitbucket.org/2.0"),
                "https://bitbucket.org/o/r.git",
            ),
            (
                Bitbucket,
                Some("API.BITBUCKET.ORG/2.0"),
                "https://bitbucket.org/o/r.git",
            ),
        ] {
            assert_eq!(on(kind, host, "o", "r"), git, "{:?} {:?}", kind, host);
        }
        // A repository name can end in `.git`, and a GitLab group can have
        // subgroups.
        assert_eq!(on(GitHub, None, "o", "r.git"), "https://github.com/o/r.git");
        assert_eq!(
            on(GitLab, None, "group/sub", "p"),
            "https://gitlab.com/group/sub/p.git"
        );
    }

    #[test]
    fn git_remotes_at_a_url_keep_it() {
        let t = git_dep(ImportedGit {
            sha: Some("abc123".to_string()),
            ..git_url("https://git.example.com/team/p.git")
        });
        assert_eq!(t.git.as_deref(), Some("https://git.example.com/team/p.git"));
        assert_eq!(t.rev.as_deref(), Some("abc123"));
        // GitHub does not serve the git protocol any more.
        assert_eq!(
            git_dep(git_url("git://github.com/o/p.git")).git.as_deref(),
            Some("https://github.com/o/p.git")
        );
    }

    #[test]
    fn a_git_remote_needs_a_location() {
        assert!(github("r").has_location());
        assert!(!remote(ImportedGitKind::GitHub).has_location());
        assert_eq!(remote(ImportedGitKind::GitHub).to_dep_table(), None);
        let no_repo = ImportedGit {
            repo: None,
            ..github("r")
        };
        assert_eq!(no_repo.to_dep_table(), None);
        assert_eq!(remote(ImportedGitKind::Url).to_dep_table(), None);
    }

    #[test]
    fn git_source_names_are_git_kinds() {
        let kind = ImportedGitKind::from_source_name;
        assert_eq!(kind("GitHub"), Some(ImportedGitKind::GitHub));
        assert_eq!(kind(" gitlab "), Some(ImportedGitKind::GitLab));
        assert_eq!(kind("Bitbucket"), Some(ImportedGitKind::Bitbucket));
        for name in ["git", "xgit", "git2r"] {
            assert_eq!(kind(name), Some(ImportedGitKind::Url));
        }
        for name in ["CRAN", "Repository", "svn", "url", ""] {
            assert_eq!(kind(name), None);
        }
    }

    // ------------------------------------------------------------------------
    // How a repository is imported

    /// How a repository of type `rtype` at `url` is imported.
    fn import_as_type(url: &str, rtype: RepoType, bioc_version: Option<&str>) -> ImportAs {
        import_as(&describe(url, rtype), url, bioc_version, false)
    }

    fn own(url: &str) -> ImportAs {
        ImportAs::Url(url.to_string())
    }

    #[test]
    fn public_cran_repositories_are_the_builtin_cran() {
        let cran = ImportAs::Builtin(CRAN_REPOSITORY_NAME);
        for url in [
            "https://cloud.r-project.org/",
            "http://CRAN.r-project.org",
            "https://cran.rstudio.com",
        ] {
            assert_eq!(import_as_type(url, RepoType::Cran, None), cran, "{}", url);
        }
        for url in [
            "https://p3m.dev/cran/__linux__/noble/latest",
            "https://packagemanager.posit.co/cran/latest",
        ] {
            assert_eq!(
                import_as_type(url, RepoType::PpmCran, None),
                cran,
                "{}",
                url
            );
        }
        // Another repository of the public PPM is not CRAN.
        let url = "https://p3m.dev/all/latest";
        assert_eq!(import_as_type(url, RepoType::PpmOther, None), own(url));
    }

    #[test]
    fn private_repositories_are_kept() {
        for (url, rtype) in [
            ("https://cran.example.com", RepoType::Cran),
            ("https://ppm.example.com/cran/latest", RepoType::PpmCran),
            (PRIVATE_BIOC_URL, RepoType::PpmBioc),
            (
                "https://pkgs.example.com/packages/3.19/bioc",
                RepoType::Bioc,
            ),
            ("https://cloud.r-project.org.example.com", RepoType::Cran),
        ] {
            assert_eq!(
                import_as_type(url, rtype, Some("3.19")),
                own(url),
                "{}",
                url
            );
        }
    }

    #[test]
    fn public_bioconductor_of_the_records_release_is_the_builtin_bioconductor() {
        let bioc = ImportAs::Builtin(BIOC_REPOSITORY_NAME);
        let url = "https://bioconductor.org/packages/3.18/bioc";
        assert_eq!(import_as_type(url, RepoType::Bioc, Some("3.18")), bioc);
        assert_eq!(import_as_type(url, RepoType::Bioc, Some("3.19")), own(url));
        assert_eq!(import_as_type(url, RepoType::Bioc, None), own(url));
        let url = "https://p3m.dev/bioconductor/__linux__/noble/latest/packages/3.18/bioc";
        assert_eq!(import_as_type(url, RepoType::PpmBioc, Some("3.18")), bioc);
    }

    #[test]
    fn public_ppm_snapshots_are_builtin_unless_kept() {
        let cran = "https://p3m.dev/cran/__linux__/noble/2024-05-01";
        let bioc = "https://p3m.dev/bioconductor/2024-05-01/packages/3.18/bioc";
        assert_eq!(
            import_as_type(cran, RepoType::PpmSnapshot, None),
            ImportAs::Builtin(CRAN_REPOSITORY_NAME)
        );
        assert_eq!(
            import_as_type(bioc, RepoType::PpmSnapshot, Some("3.18")),
            ImportAs::Builtin(BIOC_REPOSITORY_NAME)
        );
        assert_eq!(import_as_type(bioc, RepoType::PpmSnapshot, None), own(bioc));

        let d = describe(cran, RepoType::PpmSnapshot);
        assert_eq!(import_as(&d, cran, None, true), own(cran));
    }

    #[test]
    fn private_ppm_snapshots_are_their_repository_at_latest_unless_kept() {
        for (snapshot, latest) in [
            (
                "https://ppm.example.com/cran/2024-05-01",
                "https://ppm.example.com/cran/latest",
            ),
            (
                "https://ppm.example.com/internal/__linux__/noble/2024-05-01/",
                "https://ppm.example.com/internal/latest",
            ),
            (BIOC_SNAPSHOT_URL, PRIVATE_BIOC_URL),
        ] {
            assert_eq!(
                import_as_type(snapshot, RepoType::PpmSnapshot, Some("3.19")),
                own(latest),
                "{}",
                snapshot
            );
            let d = describe(snapshot, RepoType::PpmSnapshot);
            assert_eq!(import_as(&d, snapshot, None, true), own(snapshot));
        }
    }

    // ------------------------------------------------------------------------
    // Repository URLs and names

    #[test]
    fn source_urls_of_linux_binary_urls() {
        assert_eq!(
            strip_binary_path("https://p3m.dev/cran/__linux__/noble/2024-05-01").as_deref(),
            Some("https://p3m.dev/cran/2024-05-01")
        );
        assert_eq!(
            strip_binary_path(
                "https://ppm.example.com/bioconductor/__linux__/manylinux_2_28/latest/packages/3.19/bioc"
            )
            .as_deref(),
            Some("https://ppm.example.com/bioconductor/latest/packages/3.19/bioc")
        );
        assert_eq!(strip_binary_path("https://p3m.dev/cran/2024-05-01"), None);
        assert_eq!(
            strip_binary_path("https://p3m.dev/cran/__linux__/noble"),
            None
        );
    }

    #[test]
    fn equivalent_repository_urls_are_normalized_alike() {
        let url = normalize_repo_url("https://example.com/cran");
        for same in [
            "https://example.com/cran/",
            "HTTPS://Example.COM/cran",
            "https://example.com:443/cran",
            " https://example.com/cran ",
        ] {
            assert_eq!(normalize_repo_url(same), url, "{}", same);
        }
        assert_ne!(normalize_repo_url("https://example.com/other"), url);
        assert_ne!(normalize_repo_url("http://example.com/cran"), url);
        // Credentials keep their case.
        assert_eq!(
            normalize_repo_url("https://Alice:Secret@HOST.example.com/cran/"),
            "https://Alice:Secret@host.example.com/cran"
        );
    }

    #[test]
    fn repository_references_are_names_or_urls() {
        assert_eq!(
            ImportedRepoRef::new("CRAN", Some("ignored")),
            ImportedRepoRef::Named("CRAN".to_string())
        );
        assert_eq!(
            ImportedRepoRef::new("HTTPS://example.com", Some("mine")),
            ImportedRepoRef::Url {
                url: "HTTPS://example.com".to_string(),
                name: Some("mine".to_string()),
            }
        );
        // A URL is no name.
        assert_eq!(
            ImportedRepoRef::new(INTERNAL_URL, Some("https://example.com")),
            ImportedRepoRef::Url {
                url: INTERNAL_URL.to_string(),
                name: None,
            }
        );
        // Neither is a name with characters of more than one byte, however
        // long.
        for name in ["日本語", "日本語日本語"] {
            assert_eq!(
                ImportedRepoRef::new(name, None),
                ImportedRepoRef::Named(name.to_string())
            );
        }
        let mut repos = RepositoryPlan::new(&[], None, &[], &test_detect, false);
        let reference = ImportedRepoRef::new("日本語のリポジトリ", None);
        assert_eq!(repos.resolve(&reference), None);
    }

    #[test]
    fn two_names_for_cran_are_one_repository() {
        let mut repos = RepositoryPlan::new(
            &[
                repo("RSPM", "https://packagemanager.posit.co/cran/latest"),
                repo("CRAN", "https://cloud.r-project.org"),
            ],
            None,
            &[],
            &test_detect,
            false,
        );
        for name in ["RSPM", "cran"] {
            let reference = ImportedRepoRef::Named(name.to_string());
            assert_eq!(repos.resolve(&reference).as_deref(), Some("cran"));
        }
        assert_eq!(repos.finish(false), vec![bioc_off()]);
    }

    // ------------------------------------------------------------------------
    // The summary of the repositories

    /// A detection that finds the type `rtype` for every URL, unless the
    /// type is declared.
    fn detect_as(rtype: RepoType) -> impl Fn(&str, Option<RepoType>) -> DetectedRepo {
        move |url, declared| describe(url, declared.unwrap_or(rtype))
    }

    #[test]
    fn the_summary_shows_the_type_and_protocol_of_each_repository() {
        let m = import(imported(
            &[cran(), repo("internal", INTERNAL_URL)],
            &[
                pkg("acme", "1.0.0", "internal"),
                pkg("acme2", "1.0.0", "internal"),
                pkg("cli", "3.6.3", "CRAN"),
            ],
        ));
        let lines = repository_summary(&m, None, detect_as(RepoType::PpmOther)).unwrap();
        assert_eq!(
            lines,
            vec![
                "cran: built-in CRAN, extended protocol".to_string(),
                format!(
                    "internal: {}, type ppm-other, cran protocol, only for 2 pinned package(s)",
                    INTERNAL_URL
                ),
                "bioc: off".to_string(),
            ]
        );
    }

    #[test]
    fn the_summary_uses_the_detected_protocol() {
        let m = import(imported(
            &[repo("acme", "https://acme.r-universe.dev")],
            &[pkg("acme", "1.0.0", "acme")],
        ));
        let lines = repository_summary(&m, None, detect_as(RepoType::RUniverse)).unwrap();
        assert_eq!(
            lines[0],
            "acme: https://acme.r-universe.dev, type r-universe, r-universe protocol, \
             only for 1 pinned package(s)"
        );

        let lines = repository_summary(&m, None, detect_as(RepoType::Cran)).unwrap();
        assert!(
            lines[0].contains("type cran, extended protocol"),
            "{}",
            lines[0]
        );
    }

    #[test]
    fn the_summary_reports_repositories_that_did_not_respond() {
        let m = import(imported(
            &[repo("internal", INTERNAL_URL)],
            &[pkg("acme", "1.0.0", "internal")],
        ));
        let down = |url: &str, _: Option<RepoType>| {
            let mut d = DetectedRepo::new(url, RepoType::CranLike);
            d.notes
                .push("src/contrib/PACKAGES did not respond".to_string());
            d
        };
        let lines = repository_summary(&m, None, down).unwrap();
        assert!(
            lines[0].contains("type unknown, it did not respond, cran protocol"),
            "{}",
            lines[0]
        );
    }

    #[test]
    fn the_summary_shows_the_bioconductor_release() {
        let m = import(bioc_imported(
            "3.19",
            &[
                cran(),
                bioc_repo("BioCsoft", "https://bioconductor.org/packages/3.19/bioc"),
            ],
            &[bioc_pkg("limma", "3.60.0", None)],
        ));
        let lines = repository_summary(&m, Some("3.19"), detect_as(RepoType::Bioc)).unwrap();
        assert!(
            lines.contains(
                &"bioc: built-in Bioconductor 3.19, extended protocol, only for 1 pinned package(s)"
                    .to_string()
            ),
            "{:?}",
            lines
        );
    }

    // An importer's command does not need to define every argument.
    #[test]
    fn import_args_that_a_command_leaves_out_have_their_defaults() {
        let args = clap::Command::new("import").get_matches_from(["import"]);
        let options = ImportArgs::from_args(&args, "default.lock");
        assert_eq!(options.input(), "default.lock");
        assert!(!options.merge_dependencies);
        assert!(!options.overwrite);
        assert!(options.lock_versions);
        assert!(!options.keep_ppm_snapshots);
        assert_eq!(options.r_version_override, None);

        let args = clap::Command::new("import")
            .arg(clap::Arg::new("input"))
            .arg(
                clap::Arg::new("no-lock-versions")
                    .long("no-lock-versions")
                    .action(clap::ArgAction::SetTrue),
            )
            .get_matches_from(["import", "other.lock", "--no-lock-versions"]);
        let options = ImportArgs::from_args(&args, "default.lock");
        assert_eq!(options.input(), "other.lock");
        assert!(!options.lock_versions);
    }
}
