use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::path::{Path, PathBuf};

use clap::ArgMatches;
use serde_derive::Deserialize;
use serde_derive::Serialize;

use crate::common::*;
use crate::dcf::{DepVersionSpec, RDepType};
use crate::import::{
    is_bioc_repository_name, ImportArgs, ImportedGit, ImportedGitKind, ImportedPackage,
    ImportedProject, ImportedRepo, ImportedRepoRef, ImportedSource, ProjectImporter, CRAN_NAMES,
};
use crate::output::OUTPUT;
use crate::proj::{
    proj_binary_target, proj_lock_r_version, proj_read_manifest, proj_read_manifest_deps,
    read_existing_lock, sc_proj_solve_project_deps, BASE_PKGS,
};
use crate::proj_repos::ProjRepos;
use crate::rproj::LockRepository;
use crate::rversion::*;
use crate::solver::*;
use crate::utils::*;

pub fn sc_renv(args: &ArgMatches, mainargs: &ArgMatches) -> Result<(), Box<dyn Error>> {
    match args.subcommand() {
        Some(("export", s)) => sc_renv_export(s, args, mainargs),
        Some(("import", s)) => sc_renv_import(s, args, mainargs),
        _ => Ok(()), // unreachable
    }
}

/// Solve the project's dependencies (`rproj.toml`) for one `(R version,
/// platform)` target and write the result as `renv.lock`: `rig proj renv export`.
///
/// Always a single target -- `renv.lock` has no multi-target concept, unlike
/// `rproj.lock`. `--r-version` defaults to the same logic `rig proj lock`
/// uses (the default R version if it satisfies the manifest, else the
/// newest installed one that does, else the current release); `--platform`
/// defaults to this machine.
fn sc_renv_export(
    args: &ArgMatches,
    _renvargs: &ArgMatches,
    _mainargs: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    let root = Path::new(".");
    let (_name, _version, mut pkg_deps) = proj_read_manifest_deps(root, true)?;
    pkg_deps.dependencies.push(DepVersionSpec {
        name: "renv".to_string(),
        constraints: vec![],
        types: vec![RDepType::Depends],
    });

    let rver = match args.get_one::<String>("r-version") {
        Some(rv) => rv.clone(),
        None => proj_lock_r_version(&pkg_deps, args)?,
    };
    let platform = args.get_one::<String>("platform").cloned();
    let target = proj_binary_target(platform.as_ref(), &rver)?;

    // The project's repositories, with the types and the curated
    // transactions of `rproj.lock`, if there is one, so the export has the
    // same snapshots.
    let mut repos = ProjRepos::from_manifest(&proj_read_manifest(root)?)?;
    let existing = read_existing_lock(root);
    repos.resolve_types(
        existing
            .as_ref()
            .map(|l| l.tool.rig.repositories.as_slice())
            .unwrap_or_default(),
    );

    let (registry, solution) =
        sc_proj_solve_project_deps(&rver, &pkg_deps, target, None, true, &repos)?;
    OUTPUT.success("Solved dependencies");

    let lockfile = REnvLockfile::from_solution(&registry, &solution, &repos.lock_repositories());
    fs::write(
        root.join("renv.lock"),
        serde_json::to_string_pretty(&lockfile)?,
    )?;
    OUTPUT.success("Written renv lockfile to renv.lock");
    Ok(())
}

/// Import an existing `renv.lock` into `rproj.toml`: `rig proj renv import`.
///
/// Mirrors `rig proj import`'s DESCRIPTION import: by default creates a new
/// `rproj.toml` (refusing to run if one already exists), `--dependencies`
/// merges into an existing one instead. Only package-level information
/// makes it across -- `renv.lock` has no project metadata (name, title,
/// authors, ...) to import, so a fresh manifest is named after the current
/// directory.
fn sc_renv_import(
    args: &ArgMatches,
    _renvargs: &ArgMatches,
    _mainargs: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    let options = ImportArgs::from_args(args, "renv.lock");
    let input = options.input();
    let project = ProjectImporter::new(&options)?;

    OUTPUT.status(&format!("Reading dependencies from {}", input));
    let contents =
        fs::read_to_string(input).map_err(|e| format!("Cannot read {}: {}", input, e))?;
    let lockfile: REnvLockfile = serde_json::from_str(&contents)?;
    project.import(&lockfile.to_imported())
}

#[derive(Serialize, Deserialize, Debug)]
#[allow(non_snake_case)]
struct REnvLockfileSimpleR {
    Version: String,
}

#[derive(Serialize, Deserialize, Debug)]
#[allow(non_snake_case)]
struct REnvLockfileSimple {
    R: REnvLockfileSimpleR,
}

// -------------------------------------------------------------------------------------

pub fn parse_r_version(lockfile: PathBuf) -> Result<String, Box<dyn Error>> {
    let contents = read_file_string(&lockfile)?;
    let lockf: REnvLockfileSimple = serde_json::from_str(&contents)?;
    Ok(lockf.R.Version.to_string())
}

fn filter_ok_versions(all: Vec<InstalledVersion>) -> Vec<OKInstalledVersion> {
    let mut ok: Vec<OKInstalledVersion> = vec![];
    for ver in all.iter() {
        if let InstalledVersion {
            name: n,
            version: Some(v),
            path: Some(p),
            binary: Some(b),
            aliases: _,
        } = ver
        {
            if let Ok(sv) = semver::Version::parse(v) {
                ok.push(OKInstalledVersion {
                    name: n.to_string(),
                    version: sv,
                    path: p.to_string(),
                    binary: b.to_string(),
                });
            }
        }
    }
    ok
}

pub fn match_r_version(ver: &str) -> Result<OKInstalledVersion, Box<dyn Error>> {
    let allvers = sc_get_list_details()?;
    let mut okvers = filter_ok_versions(allvers);
    okvers.sort();

    let ver = match crate::resolve::parse_plain_version(ver) {
        Some(v) => v,
        None => {
            bail!("Invalid R version in renv.lock file: {:?}", ver);
        }
    };

    // Matching major.minor
    let goodvers: Vec<OKInstalledVersion> = okvers
        .into_iter()
        .filter(|v| v.version.major == ver.major && v.version.minor == ver.minor)
        .collect();

    // If we have a perfect match, then reduce further
    let goodvers2: Vec<OKInstalledVersion> =
        match goodvers.iter().find(|v| v.version.patch == ver.patch) {
            Some(_) => goodvers
                .into_iter()
                .filter(|v| v.version.patch == ver.patch)
                .collect(),
            None => goodvers,
        };

    // If we have an arm64 version, reduce to those
    let goodvers3: Vec<OKInstalledVersion> =
        match goodvers2.iter().find(|v| v.name.ends_with("-arm64")) {
            Some(_) => goodvers2
                .into_iter()
                .filter(|v| v.name.ends_with("-arm64"))
                .collect(),
            None => goodvers2,
        };

    // Choose the latest one of these (there is surely at least on left)
    match goodvers3.last() {
        Some(v) => Ok(v.to_owned()),
        None => bail!(
            "Cannot find any R version close to R {}, \
                       required by renv lock file.",
            ver
        ),
    }
}

// -------------------------------------------------------------------------------------

#[derive(Serialize, Deserialize, Debug)]
#[allow(non_snake_case)]
struct REnvLockfileRepository {
    Name: String,
    URL: String,
}

#[derive(Serialize, Deserialize, Debug)]
#[allow(non_snake_case)]
struct REnvLockfileR {
    Version: String,
    #[serde(default)]
    Repositories: Vec<REnvLockfileRepository>,
}

#[derive(Serialize, Deserialize, Debug)]
#[allow(non_snake_case)]
struct REnvLockfileBioconductor {
    Version: String,
}

#[derive(Serialize, Deserialize, Debug, Default)]
#[allow(non_snake_case)]
struct REnvLockfilePackage {
    Package: String,
    Version: String,
    /// Missing in some lock files, renv then infers it from `Repository`.
    #[serde(default)]
    #[serde(skip_serializing_if = "String::is_empty")]
    Source: String,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    Repository: Option<String>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    Depends: Option<Vec<String>>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    Imports: Option<Vec<String>>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    LinkingTo: Option<Vec<String>>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    RemoteRepos: Option<String>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    RemoteType: Option<String>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    RemoteHost: Option<String>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    RemoteUsername: Option<String>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    RemoteRepo: Option<String>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    RemoteUrl: Option<String>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    RemoteRef: Option<String>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    RemoteSha: Option<String>,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    RemoteSubdir: Option<String>,
}

impl REnvLockfilePackage {
    /// The package as installed from the GitHub, git, URL or local source
    /// that the solver fetched it from, in renv's `Source` and `Remote*`
    /// fields.
    fn with_remote(self, git: &GitSourceInfo) -> REnvLockfilePackage {
        let opt = |s: &Option<String>| s.clone().filter(|s| !s.is_empty());
        let sha = Some(git.sha.clone()).filter(|s| !s.is_empty());
        let subdir = opt(&git.subdir);
        match git.remote_type {
            "github" => {
                let host = git.host.as_deref().unwrap_or("github.com");
                let api = if host.eq_ignore_ascii_case("github.com") {
                    "api.github.com".to_string()
                } else {
                    format!("{}/api/v3", host)
                };
                // `repo` is `owner/repo`, renv has the two parts separately.
                let repo = git
                    .repo
                    .as_deref()
                    .map(|r| r.rsplit('/').next().unwrap_or(r).to_string());
                REnvLockfilePackage {
                    Source: "GitHub".to_string(),
                    RemoteType: Some("github".to_string()),
                    RemoteHost: Some(api),
                    RemoteUsername: opt(&git.username),
                    RemoteRepo: repo,
                    RemoteRef: Some(opt(&git.ref_).unwrap_or_else(|| "HEAD".to_string())),
                    RemoteSha: sha,
                    RemoteSubdir: subdir,
                    ..self
                }
            }
            "url" => REnvLockfilePackage {
                Source: "URL".to_string(),
                RemoteType: Some("url".to_string()),
                RemoteUrl: Some(git.url.clone()),
                RemoteSubdir: subdir,
                ..self
            },
            "local" => REnvLockfilePackage {
                Source: "Local".to_string(),
                RemoteType: Some("local".to_string()),
                RemoteUrl: Some(git.url.clone()),
                ..self
            },
            _ => REnvLockfilePackage {
                Source: "git".to_string(),
                RemoteType: Some("git".to_string()),
                RemoteUrl: Some(git.url.clone()),
                RemoteRef: opt(&git.ref_),
                RemoteSha: sha,
                RemoteSubdir: subdir,
                ..self
            },
        }
    }

    /// Where the package was installed from, as rig imports it.
    ///
    /// renv installs from `Source` only. `RemoteType` may be left over from
    /// where the package was first installed from.
    fn source(&self) -> ImportedSource {
        if let Some(kind) = ImportedGitKind::from_source_name(&self.Source) {
            return ImportedSource::Git(self.git_remote(kind));
        }
        if self.is_bioconductor() {
            ImportedSource::Bioconductor(self.repository_reference())
        } else if self.is_repository_source() {
            ImportedSource::Repository(self.repository_reference())
        } else {
            ImportedSource::Other
        }
    }

    /// The git remote of a package from GitHub, GitLab, Bitbucket or a git
    /// URL.
    fn git_remote(&self, kind: ImportedGitKind) -> ImportedGit {
        let field = |s: &Option<String>| non_empty(s).map(str::to_string);
        ImportedGit {
            kind,
            host: field(&self.RemoteHost),
            username: field(&self.RemoteUsername),
            repo: field(&self.RemoteRepo),
            url: field(&self.RemoteUrl),
            reference: field(&self.RemoteRef),
            sha: field(&self.RemoteSha),
            subdir: field(&self.RemoteSubdir),
        }
    }

    /// Whether the package was installed from a package repository, as
    /// opposed to GitHub, git, a URL or a local file.
    fn is_repository_source(&self) -> bool {
        let source = self.Source.trim();
        if source.is_empty() {
            return non_empty(&self.Repository).is_some();
        }
        source.eq_ignore_ascii_case("Repository")
            || CRAN_NAMES.iter().any(|n| source.eq_ignore_ascii_case(n))
    }

    /// Whether the package was installed from Bioconductor.
    fn is_bioconductor(&self) -> bool {
        self.Source.eq_ignore_ascii_case("Bioconductor")
            || (self.is_repository_source()
                && non_empty(&self.Repository).is_some_and(is_bioc_repository_name))
    }

    /// The repository a package was installed from, if any. `RemoteRepos`
    /// is its URL, and `Repository` its name, or its URL if the lock file
    /// does not list it.
    fn repository_reference(&self) -> Option<ImportedRepoRef> {
        let name = non_empty(&self.Repository);
        match non_empty(&self.RemoteRepos) {
            Some(remote) => Some(ImportedRepoRef::new(remote, name)),
            None => name
                .or_else(|| {
                    let source = self.Source.trim();
                    CRAN_NAMES
                        .iter()
                        .copied()
                        .find(|n| source.eq_ignore_ascii_case(n))
                })
                .map(|n| ImportedRepoRef::new(n, None)),
        }
    }
}

type REnvLockfilePackages = HashMap<String, REnvLockfilePackage>;

#[derive(Serialize, Deserialize, Debug)]
#[allow(non_snake_case)]
pub struct REnvLockfile {
    R: REnvLockfileR,
    #[serde(default)]
    #[serde(skip_serializing_if = "Option::is_none")]
    Bioconductor: Option<REnvLockfileBioconductor>,
    Packages: REnvLockfilePackages,
}

impl REnvLockfile {
    /// The R version, repositories and packages of the lock file.
    fn to_imported(&self) -> ImportedProject {
        let repositories = self
            .R
            .Repositories
            .iter()
            .map(|r| ImportedRepo {
                name: r.Name.clone(),
                url: r.URL.clone(),
                bioconductor: RENV_BIOC_NAMES
                    .iter()
                    .any(|n| r.Name.eq_ignore_ascii_case(n)),
            })
            .collect();
        let packages = self
            .Packages
            .iter()
            .map(|(name, pkg)| ImportedPackage {
                name: name.clone(),
                version: pkg.Version.clone(),
                source: pkg.source(),
            })
            .collect();
        ImportedProject {
            r_version: Some(self.R.Version.clone()),
            bioc_version: self.Bioconductor.as_ref().map(|b| b.Version.clone()),
            repositories,
            packages,
        }
    }

    /// The `renv.lock` of `solution`, with the repositories `repos` of the
    /// solve, see [`renv_repositories`].
    pub fn from_solution(
        registry: &RPackageRegistry,
        solution: &RegistrySolution,
        repos: &[LockRepository],
    ) -> REnvLockfile {
        let renv_repos = renv_repositories(repos);
        let mut pkgs = REnvLockfilePackages::new();
        for (k, v) in solution.iter() {
            if k == "R" || registry.is_local(k) || BASE_PKGS.contains(&k.as_str()) {
                continue;
            }
            let deps = registry.get_dependency_summary(k, v).unwrap();
            let pkg = REnvLockfilePackage {
                Package: k.to_string(),
                Version: v.version.to_string(),
                Depends: Some(deps),
                ..Default::default()
            };
            let pkg = match registry.git_source(k, v) {
                Some(git) => pkg.with_remote(&git),
                None => REnvLockfilePackage {
                    Source: "Repository".to_string(),
                    Repository: Some(
                        renv_repos.package_repository(registry.lock_repository(k, v).as_deref()),
                    ),
                    ..pkg
                },
            };
            pkgs.insert(k.to_string(), pkg);
        }
        REnvLockfile {
            Bioconductor: None,
            R: REnvLockfileR {
                Version: solution.get(&"R".to_string()).unwrap().version.to_string(),
                Repositories: renv_repos.repositories,
            },
            Packages: pkgs,
        }
    }
}

/// The repositories of an exported `renv.lock`, see [`renv_repositories`].
struct RenvRepositories {
    repositories: Vec<REnvLockfileRepository>,
    /// The `renv.lock` name of a repository, by lowercase name in
    /// `rproj.lock`.
    names: HashMap<String, String>,
}

impl RenvRepositories {
    /// The `renv.lock` repository of a package from repository `repo` (see
    /// [`RPackageRegistry::lock_repository`]): `None` is the main CRAN
    /// repository. Others, e.g. Bioconductor, which this export does not
    /// write, are CRAN as well.
    fn package_repository(&self, repo: Option<&str>) -> String {
        repo.and_then(|r| self.names.get(&r.to_lowercase()))
            .cloned()
            .unwrap_or_else(|| RENV_CRAN_NAME.to_string())
    }
}

/// The name of the main repository in `renv.lock`. R needs a repository of
/// this name, to replace the `@CRAN@` placeholder of its `repos` option.
const RENV_CRAN_NAME: &str = "CRAN";

/// The repositories of `rproj.lock`, `repos`, for `renv.lock`, in order.
///
/// * The built-in `cran` entry is `CRAN`, at `https://cloud.r-project.org`,
///   or at the URL of the repository of a private Package Manager instance.
/// * A repository with a URL keeps its name. Without the built-in `cran`
///   entry the first one is `CRAN` instead.
/// * A curated Package Manager repository is at the transaction of the
///   solve, its `snapshot-url`, so that renv installs the same versions.
/// * Bioconductor is left out.
fn renv_repositories(repos: &[LockRepository]) -> RenvRepositories {
    let mut out = RenvRepositories {
        repositories: vec![],
        names: HashMap::new(),
    };
    let has_cran = repos.iter().any(|r| r.is_cran());
    for r in repos {
        if r.is_bioc() {
            continue;
        }
        let url = r.snapshot_url.as_deref().or(r.url.as_deref());
        let (name, url) = match url {
            None if r.is_cran() => (RENV_CRAN_NAME, "https://cloud.r-project.org"),
            None => continue,
            Some(url) if r.is_cran() || (!has_cran && out.repositories.is_empty()) => {
                (RENV_CRAN_NAME, url)
            }
            Some(url) => (r.name.as_str(), url),
        };
        // Two repositories of the same name are a broken `repos` option.
        if out.repositories.iter().any(|x| x.Name == name) {
            continue;
        }
        out.names.insert(r.name.to_lowercase(), name.to_string());
        out.repositories.push(REnvLockfileRepository {
            Name: name.to_string(),
            URL: url.to_string(),
        });
    }
    if out.repositories.is_empty() {
        out.repositories.push(REnvLockfileRepository {
            Name: RENV_CRAN_NAME.to_string(),
            URL: "https://cloud.r-project.org".to_string(),
        });
    }
    out
}

/// The names renv gives to the repositories of Bioconductor.
const RENV_BIOC_NAMES: [&str; 5] = [
    "BioCsoft",
    "BioCann",
    "BioCexp",
    "BioCworkflows",
    "BioCbooks",
];

fn non_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    const INTERNAL_URL: &str = "https://pkgs.example.com/prod";

    fn lockfile(json: &str) -> REnvLockfile {
        serde_json::from_str(json).unwrap()
    }

    /// Where the package of a lock file was installed from, as rig imports it.
    fn source(json: &str) -> ImportedSource {
        serde_json::from_str::<REnvLockfilePackage>(json)
            .unwrap()
            .source()
    }

    /// The git remote of the package of a lock file.
    fn git_remote(json: &str) -> ImportedGit {
        match source(json) {
            ImportedSource::Git(remote) => remote,
            other => panic!("not a git remote: {:?}", other),
        }
    }

    fn named(name: &str) -> Option<ImportedRepoRef> {
        Some(ImportedRepoRef::Named(name.to_string()))
    }

    fn url(url: &str, name: Option<&str>) -> Option<ImportedRepoRef> {
        Some(ImportedRepoRef::Url {
            url: url.to_string(),
            name: name.map(str::to_string),
        })
    }

    fn imported_repo(name: &str, url: &str, bioconductor: bool) -> ImportedRepo {
        ImportedRepo {
            name: name.to_string(),
            url: url.to_string(),
            bioconductor,
        }
    }

    // ------------------------------------------------------------------------
    // Lock files

    #[test]
    fn a_lock_file_is_its_r_version_repositories_and_packages() {
        let record = lockfile(&format!(
            r#"{{"R": {{"Version": "4.4.1", "Repositories": [
                  {{"Name": "CRAN", "URL": "https://cloud.r-project.org"}},
                  {{"Name": "BioCsoft", "URL": "https://bioconductor.org/packages/3.19/bioc"}},
                  {{"Name": "Bioconductor", "URL": "{}"}}]}},
                "Bioconductor": {{"Version": "3.19"}},
                "Packages": {{"cli": {{"Package": "cli", "Version": "3.6.3",
                  "Source": "Repository", "Repository": "CRAN"}}}}}}"#,
            INTERNAL_URL
        ))
        .to_imported();
        assert_eq!(
            record,
            ImportedProject {
                r_version: Some("4.4.1".to_string()),
                bioc_version: Some("3.19".to_string()),
                repositories: vec![
                    imported_repo("CRAN", "https://cloud.r-project.org", false),
                    imported_repo(
                        "BioCsoft",
                        "https://bioconductor.org/packages/3.19/bioc",
                        true
                    ),
                    // renv keeps a repository called `Bioconductor` next to the
                    // ones of Bioconductor.
                    imported_repo("Bioconductor", INTERNAL_URL, false),
                ],
                packages: vec![ImportedPackage {
                    name: "cli".to_string(),
                    version: "3.6.3".to_string(),
                    source: ImportedSource::Repository(named("CRAN")),
                }],
            }
        );

        let record = lockfile(r#"{"R": {"Version": "4.4.1"}, "Packages": {}}"#).to_imported();
        assert_eq!(
            record,
            ImportedProject {
                r_version: Some("4.4.1".to_string()),
                ..Default::default()
            }
        );
    }

    // The lock files below are from renv's own test suite.

    #[test]
    fn a_lock_file_with_every_field_is_read() {
        let record = lockfile(
            r#"{"R": {"Version": "4.4.3", "Repositories": [{"Name": "CRAN", "URL": "https://cloud.r-project.org"}]},
                "Python": {"Name": ".venv", "Type": "virtualenv", "Version": "3.10.12"},
                "Bioconductor": {"Version": "3.18"},
                "Packages": {"fullpkg": {"Package": "fullpkg", "Version": "1.2.3", "Source": "Repository",
                  "Repository": "CRAN", "Hash": "0123456789abcdef0123456789abcdef", "biocViews": "Genomics",
                  "RemoteType": "github", "RemoteHost": "api.github.com", "RemoteUsername": "rstudio",
                  "RemoteRepo": "fullpkg", "RemoteRepos": "https://cloud.r-project.org", "RemoteRef": "main",
                  "RemotePkgRef": "fullpkg", "RemotePkgPlatform": "x86_64-pc-linux-gnu",
                  "RemoteSha": "abcdefabcdefabcdefabcdefabcdefab", "Authors@R": "person(\"Jane\")",
                  "Depends": ["R (>= 4.0)"], "Imports": ["cli", "rlang"], "LinkingTo": ["cpp11"],
                  "Config/Needs/website": "pkgdown"}}}"#,
        )
        .to_imported();
        assert_eq!(record.bioc_version.as_deref(), Some("3.18"));
        assert_eq!(
            record.packages[0].source,
            ImportedSource::Repository(url("https://cloud.r-project.org", Some("CRAN")))
        );
    }

    #[test]
    fn a_bioconductor_lock_file_is_read() {
        let record = lockfile(
            r#"{"R": {"Version": "4.1.2", "Repositories": [{"Name": "CRAN", "URL": "https://cloud.r-project.org"}]},
                "Bioconductor": {"Version": "3.13"},
                "Packages": {
                  "BiocGenerics": {"Package": "BiocGenerics", "Version": "0.38.0", "Source": "Bioconductor",
                    "git_url": "https://git.bioconductor.org/packages/BiocGenerics",
                    "git_branch": "RELEASE_3_13", "git_last_commit": "1db849a",
                    "git_last_commit_date": "2021-05-19", "Hash": "de5e346fed0fc44a0424a0531cf5d12d"},
                  "renv": {"Package": "renv", "Version": "0.14.0-69", "Source": "Local", "RemoteType": "local",
                    "RemoteUrl": "~/r/pkg/renv", "Hash": "41fed5e791a5f7ea1eb290eda0531722"}}}"#,
        )
        .to_imported();
        assert_eq!(record.bioc_version.as_deref(), Some("3.13"));
        let source_of = |name: &str| {
            let pkg = record.packages.iter().find(|p| p.name == name).unwrap();
            pkg.source.clone()
        };
        assert_eq!(
            source_of("BiocGenerics"),
            ImportedSource::Bioconductor(None)
        );
        assert_eq!(source_of("renv"), ImportedSource::Other);
    }

    // ------------------------------------------------------------------------
    // Packages from a repository

    #[test]
    fn a_package_names_its_repository_or_its_url() {
        // A repository of the lock file, or the URL of one it does not list.
        assert_eq!(
            source(
                r#"{"Package": "a", "Version": "1", "Source": "Repository", "Repository": "internal"}"#
            ),
            ImportedSource::Repository(named("internal"))
        );
        assert_eq!(
            source(&format!(
                r#"{{"Package": "a", "Version": "1", "Source": "Repository", "Repository": "{}"}}"#,
                INTERNAL_URL
            )),
            ImportedSource::Repository(url(INTERNAL_URL, None))
        );
        // `RemoteRepos` is more specific than the name, which names its URL.
        assert_eq!(
            source(&format!(
                r#"{{"Package": "a", "Version": "1", "Source": "Repository",
                    "Repository": "internal", "RemoteRepos": "{}"}}"#,
                INTERNAL_URL
            )),
            ImportedSource::Repository(url(INTERNAL_URL, Some("internal")))
        );
    }

    #[test]
    fn the_repository_name_can_be_the_source() {
        for name in ["CRAN", "RSPM"] {
            assert_eq!(
                source(&format!(
                    r#"{{"Package": "a", "Version": "1", "Source": "{}"}}"#,
                    name
                )),
                ImportedSource::Repository(named(name))
            );
        }
        assert_eq!(
            source(
                r#"{"Package": "a", "Version": "1", "Source": "RSPM", "Repository": "internal"}"#
            ),
            ImportedSource::Repository(named("internal"))
        );
    }

    // renv infers the source of a package that only has a repository.
    #[test]
    fn a_package_without_a_source_is_from_its_repository() {
        assert_eq!(
            source(r#"{"Package": "a", "Version": "1", "Repository": "internal"}"#),
            ImportedSource::Repository(named("internal"))
        );
        // Neither a source nor a repository.
        assert_eq!(
            source(r#"{"Package": "a", "Version": "1"}"#),
            ImportedSource::Other
        );
    }

    // renv knows `CRAN` and the names of Posit Package Manager as sources, no
    // other repository name.
    #[test]
    fn other_names_as_the_source_are_not_repositories() {
        assert_eq!(
            source(r#"{"Package": "a", "Version": "1", "Source": "internal"}"#),
            ImportedSource::Other
        );
    }

    // renv takes a package whose repository is called `bioc` or
    // `bioconductor` as from Bioconductor.
    #[test]
    fn bioconductor_packages_are_from_bioconductor() {
        assert_eq!(
            source(r#"{"Package": "a", "Version": "1", "Source": "Bioconductor"}"#),
            ImportedSource::Bioconductor(None)
        );
        assert_eq!(
            source(
                r#"{"Package": "a", "Version": "1", "Source": "Bioconductor", "Repository": "BioCsoft"}"#
            ),
            ImportedSource::Bioconductor(named("BioCsoft"))
        );
        for repository in ["bioc", "Bioconductor"] {
            assert_eq!(
                source(&format!(
                    r#"{{"Package": "a", "Version": "1", "Source": "Repository", "Repository": "{}"}}"#,
                    repository
                )),
                ImportedSource::Bioconductor(named(repository))
            );
        }
        assert_eq!(
            source(
                r#"{"Package": "a", "Version": "1", "Source": "Bioconductor",
                    "RemoteRepos": "ftp://example.com/bioc"}"#
            ),
            ImportedSource::Bioconductor(url("ftp://example.com/bioc", None))
        );
    }

    // ------------------------------------------------------------------------
    // Packages from git

    #[test]
    fn git_packages_are_git_remotes() {
        assert_eq!(
            git_remote(
                r#"{"Package": "ts", "Version": "0.1.0", "Source": "GitHub", "RemoteType": "github",
                    "RemoteHost": "api.github.com", "RemoteUsername": "o", "RemoteRepo": "ts",
                    "RemoteRef": "main", "RemoteSha": "3f2a9c1", "RemoteSubdir": "pkg"}"#
            ),
            ImportedGit {
                kind: ImportedGitKind::GitHub,
                host: Some("api.github.com".to_string()),
                username: Some("o".to_string()),
                repo: Some("ts".to_string()),
                url: None,
                reference: Some("main".to_string()),
                sha: Some("3f2a9c1".to_string()),
                subdir: Some("pkg".to_string()),
            }
        );
        // A remote that does not say where it is, which the import reports.
        assert_eq!(
            git_remote(r#"{"Package": "p", "Version": "1", "Source": "git"}"#),
            ImportedGit {
                kind: ImportedGitKind::Url,
                host: None,
                username: None,
                repo: None,
                url: None,
                reference: None,
                sha: None,
                subdir: None,
            }
        );
    }

    // renv installs from `Source` only, so a remote type is not a git remote
    // without one, and a package installed from a repository is from there,
    // even if it was first installed from git.
    #[test]
    fn the_remote_type_is_not_the_source() {
        assert_eq!(
            source(
                r#"{"Package": "p", "Version": "1.0.0", "RemoteType": "github",
                    "RemoteUsername": "o", "RemoteRepo": "p", "RemoteSha": "abc123"}"#
            ),
            ImportedSource::Other
        );
        assert_eq!(
            source(
                r#"{"Package": "p", "Version": "1", "Source": "Repository", "Repository": "CRAN",
                    "RemoteType": "github", "RemoteUsername": "o", "RemoteRepo": "p"}"#
            ),
            ImportedSource::Repository(named("CRAN"))
        );
        assert_eq!(
            source(
                r#"{"Package": "p", "Version": "1", "Source": "URL", "RemoteUrl": "https://x.org/p.tar.gz"}"#
            ),
            ImportedSource::Other
        );
    }

    // The records below are from renv's own test suite.

    #[test]
    fn source_names_are_case_insensitive() {
        for (source, kind) in [
            ("github", ImportedGitKind::GitHub),
            ("Gitlab", ImportedGitKind::GitLab),
            ("bitbucket", ImportedGitKind::Bitbucket),
        ] {
            let remote = git_remote(&format!(
                r#"{{"Package": "skeleton", "Version": "1.0.1", "Source": "{}",
                    "RemoteUsername": "kevinushey", "RemoteRepo": "skeleton",
                    "RemoteSha": "958296dbbbf7f1d82f7f5dd1b121c7558604809f"}}"#,
                source
            ));
            assert_eq!(remote.kind, kind, "{}", source);
        }
    }

    // A subgroup is part of `RemoteRepo`, and an empty subdirectory is none.
    #[test]
    fn empty_remote_fields_are_none() {
        let remote = git_remote(
            r#"{"Package": "testpackage", "Version": "0.1.0", "Source": "GitLab",
                "RemoteType": "gitlab", "RemoteHost": "gitlab.example.de",
                "RemoteUsername": "bioinf", "RemoteRepo": "rlib/testpackage", "RemoteSubdir": "",
                "RemoteRef": "main", "RemoteSha": "babda05db8146b37a552c77651e2cd084a05ce98"}"#,
        );
        assert_eq!(remote.repo.as_deref(), Some("rlib/testpackage"));
        assert_eq!(remote.subdir, None);
    }

    #[test]
    fn git_url_packages_are_remotes_at_their_url() {
        let remote = git_remote(
            r#"{"Package": "skeleton", "Version": "1.0.1", "Source": "git",
                "RemoteUrl": "git://github.com/kevinushey/skeleton.git",
                "RemoteSha": "958296dbbbf7f1d82f7f5dd1b121c7558604809f"}"#,
        );
        assert_eq!(remote.kind, ImportedGitKind::Url);
        assert_eq!(
            remote.url.as_deref(),
            Some("git://github.com/kevinushey/skeleton.git")
        );
    }

    // ------------------------------------------------------------------------
    // Export

    fn exported(info: GitSourceInfo) -> REnvLockfilePackage {
        let pkg = REnvLockfilePackage {
            Package: "p".to_string(),
            Version: "1.0.0".to_string(),
            ..Default::default()
        }
        .with_remote(&info);
        // What `renv.lock` has, read back.
        serde_json::from_str(&serde_json::to_string(&pkg).unwrap()).unwrap()
    }

    fn git_info(remote_type: &'static str, url: &str) -> GitSourceInfo {
        GitSourceInfo {
            remote_type,
            url: url.to_string(),
            host: None,
            repo: None,
            username: None,
            subdir: None,
            ref_: None,
            sha: "abc123".to_string(),
            binary: false,
        }
    }

    #[test]
    fn github_packages_are_exported_from_github() {
        let pkg = exported(GitSourceInfo {
            host: Some("github.com".to_string()),
            repo: Some("o/p".to_string()),
            username: Some("o".to_string()),
            subdir: Some("pkg".to_string()),
            ref_: Some("main".to_string()),
            ..git_info("github", "https://github.com/o/p.git")
        });
        assert_eq!(pkg.Source, "GitHub");
        assert_eq!(pkg.Repository, None);
        assert_eq!(pkg.RemoteType.as_deref(), Some("github"));
        assert_eq!(pkg.RemoteHost.as_deref(), Some("api.github.com"));
        assert_eq!(pkg.RemoteUsername.as_deref(), Some("o"));
        assert_eq!(pkg.RemoteRepo.as_deref(), Some("p"));
        assert_eq!(pkg.RemoteRef.as_deref(), Some("main"));
        assert_eq!(pkg.RemoteSha.as_deref(), Some("abc123"));
        // And it is imported back from the same remote.
        assert_eq!(
            pkg.source(),
            ImportedSource::Git(ImportedGit {
                kind: ImportedGitKind::GitHub,
                host: Some("api.github.com".to_string()),
                username: Some("o".to_string()),
                repo: Some("p".to_string()),
                url: None,
                reference: Some("main".to_string()),
                sha: Some("abc123".to_string()),
                subdir: Some("pkg".to_string()),
            })
        );
    }

    #[test]
    fn a_github_package_without_a_ref_is_from_the_default_branch() {
        let pkg = exported(GitSourceInfo {
            host: Some("github.com".to_string()),
            repo: Some("o/p".to_string()),
            username: Some("o".to_string()),
            ..git_info("github", "https://github.com/o/p.git")
        });
        assert_eq!(pkg.RemoteRef.as_deref(), Some("HEAD"));
    }

    #[test]
    fn git_url_and_local_packages_are_exported_from_their_source() {
        let pkg = exported(git_info("git", "https://git.example.com/p.git"));
        assert_eq!(pkg.Source, "git");
        assert_eq!(
            pkg.RemoteUrl.as_deref(),
            Some("https://git.example.com/p.git")
        );
        assert_eq!(
            pkg.source(),
            ImportedSource::Git(ImportedGit {
                kind: ImportedGitKind::Url,
                host: None,
                username: None,
                repo: None,
                url: Some("https://git.example.com/p.git".to_string()),
                reference: None,
                sha: Some("abc123".to_string()),
                subdir: None,
            })
        );

        let pkg = exported(git_info("url", "https://example.com/p_1.0.0.tar.gz"));
        assert_eq!(pkg.Source, "URL");
        assert_eq!(
            pkg.RemoteUrl.as_deref(),
            Some("https://example.com/p_1.0.0.tar.gz")
        );
        assert_eq!(pkg.RemoteSha, None);
        assert_eq!(pkg.source(), ImportedSource::Other);

        let pkg = exported(GitSourceInfo {
            sha: String::new(),
            ..git_info("local", "/tmp/p")
        });
        assert_eq!(pkg.Source, "Local");
        assert_eq!(pkg.RemoteUrl.as_deref(), Some("/tmp/p"));
        assert_eq!(pkg.source(), ImportedSource::Other);
    }

    #[test]
    fn exported_repositories() {
        let builtin = |name: &str| LockRepository {
            name: name.to_string(),
            ..Default::default()
        };
        let at = |name: &str, url: &str, snapshot: Option<&str>| LockRepository {
            name: name.to_string(),
            url: Some(url.to_string()),
            snapshot_url: snapshot.map(|s| s.to_string()),
            ..Default::default()
        };
        let pairs = |r: &RenvRepositories| -> Vec<(String, String)> {
            r.repositories
                .iter()
                .map(|x| (x.Name.clone(), x.URL.clone()))
                .collect()
        };

        // A curated repository at its transaction, next to CRAN.
        let r = renv_repositories(&[
            at(
                "cc",
                "https://ppm.acme.com/cc/latest",
                Some("https://ppm.acme.com/cc/63"),
            ),
            builtin("cran"),
            builtin("bioc"),
        ]);
        assert_eq!(
            pairs(&r),
            vec![
                ("cc".to_string(), "https://ppm.acme.com/cc/63".to_string()),
                (
                    "CRAN".to_string(),
                    "https://cloud.r-project.org".to_string()
                ),
            ]
        );
        assert_eq!(r.package_repository(Some("cc")), "cc");
        assert_eq!(r.package_repository(Some("CC")), "cc");
        assert_eq!(r.package_repository(None), "CRAN");
        assert_eq!(r.package_repository(Some("bioc/3.23")), "CRAN");

        // Without `cran`, the first repository is `CRAN`.
        let r = renv_repositories(&[
            at(
                "cc",
                "https://ppm.acme.com/cc/latest",
                Some("https://ppm.acme.com/cc/63"),
            ),
            at("extra", "https://example.com/extra", None),
        ]);
        assert_eq!(
            pairs(&r),
            vec![
                ("CRAN".to_string(), "https://ppm.acme.com/cc/63".to_string()),
                ("extra".to_string(), "https://example.com/extra".to_string()),
            ]
        );
        assert_eq!(r.package_repository(Some("cc")), "CRAN");
        assert_eq!(r.package_repository(None), "CRAN");

        // The `cran` entry of a private instance, at its transaction.
        let r = renv_repositories(&[at(
            "cran",
            "https://ppm.acme.com/curated/latest",
            Some("https://ppm.acme.com/curated/70"),
        )]);
        assert_eq!(
            pairs(&r),
            vec![(
                "CRAN".to_string(),
                "https://ppm.acme.com/curated/70".to_string()
            )]
        );
    }
}
