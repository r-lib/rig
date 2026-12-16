//! Posit Connect interoperability.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::error::Error;
use std::fs;

use clap::ArgMatches;
use serde_json::Value;

use crate::hardcoded::HC_BIOC_VERSION_TO_R_VERSION;
use crate::import::{
    is_commit_sha, is_http_url, normalize_repo_url, ImportArgs, ImportedGit, ImportedGitKind,
    ImportedPackage, ImportedProject, ImportedRepo, ImportedRepoRef, ImportedSource,
    ProjectImporter,
};
use crate::output::OUTPUT;
use crate::proj::BASE_PKGS;
use crate::repos::cranlike_metadata::minor_r_version;
use crate::repos::detect::DetectedRepo;
use crate::repos::repo_types::resolve_repo;

/// `Source` values that name no place packages can be installed from.
const UNINSTALLABLE_SOURCES: [&str; 5] = ["local", "source", "unknown", "url", ""];

pub fn sc_connect(args: &ArgMatches, mainargs: &ArgMatches) -> Result<(), Box<dyn Error>> {
    match args.subcommand() {
        Some(("import", s)) => sc_connect_import(s, args, mainargs),
        _ => Ok(()), // unreachable
    }
}

/// Import a Posit Connect manifest: `rig proj connect import`.
fn sc_connect_import(
    args: &ArgMatches,
    _connectargs: &ArgMatches,
    _mainargs: &ArgMatches,
) -> Result<(), Box<dyn Error>> {
    let options = ImportArgs::from_args(args, "manifest.json");
    let input = options.input();
    let platforms: Vec<String> = args
        .get_many::<String>("platform")
        .map(|vs| vs.cloned().collect())
        .unwrap_or_default();
    // A deployed application needs exactly its packages, so a package that
    // cannot come from where it was installed from fails the import.
    let project = ProjectImporter::new(&options)?
        .strict()
        .platforms(platforms);

    OUTPUT.status(&format!("Reading packages from {}", input));
    let text = fs::read_to_string(input).map_err(|e| format!("Cannot read {}: {}", input, e))?;
    let manifest = Manifest::parse(&text).map_err(|e| format!("Invalid {}: {}", input, e))?;
    let r_version = manifest.project_r_version(options.r_version_override());
    let detect = |url: &str| resolve_repo(url, None);
    let imported = manifest.imported(r_version.as_deref(), &detect)?;
    project.import(&imported)
}

/// The R version and packages of a manifest.
#[derive(Debug)]
struct Manifest {
    /// `platform`: the R version the content was deployed with.
    r_version: Option<String>,
    /// The packages, by name.
    packages: BTreeMap<String, ManifestPackage>,
}

#[derive(Debug)]
struct ManifestPackage {
    name: String,
    /// `Source`: a repository name, `Bioconductor`, `github`, ...
    source: String,
    /// `Repository`: the URL of the repository, if recorded.
    repository: Option<String>,
    /// The package's own fields, and its `description`'s, by lowercase name.
    /// The package's own come first, so they win.
    fields: Vec<(String, String)>,
}

impl ManifestPackage {
    /// The first non-empty value of any of `names`, in the order of `names`.
    fn field(&self, names: &[&str]) -> Option<&str> {
        names.iter().find_map(|name| {
            let name = name.to_lowercase();
            self.fields
                .iter()
                .find(|(k, v)| *k == name && !v.is_empty())
                .map(|(_, v)| v.as_str())
        })
    }

    fn field_string(&self, names: &[&str]) -> Option<String> {
        self.field(names).map(str::to_string)
    }

    fn version(&self) -> Result<&str, Box<dyn Error>> {
        match self.field(&["Version"]) {
            Some(v) => Ok(v),
            None => bail!("Package {} has no Version in the manifest", self.name),
        }
    }

    /// The names of the packages this one needs installed: its `Depends`,
    /// `Imports` and `LinkingTo`, without R itself and version requirements.
    fn dependencies(&self) -> Vec<String> {
        let mut names: Vec<String> = vec![];
        for field in ["Depends", "Imports", "LinkingTo"] {
            for item in self.field(&[field]).unwrap_or_default().split(',') {
                let name = item.split('(').next().unwrap_or_default().trim();
                if !name.is_empty() && name != "R" && !names.iter().any(|n| n == name) {
                    names.push(name.to_string());
                }
            }
        }
        names
    }

    /// The kind of git remote the package is from, `None` if it is not from
    /// git.
    fn git_kind(&self) -> Option<ImportedGitKind> {
        ImportedGitKind::from_source_name(&self.source)
    }

    fn is_git_source(&self) -> bool {
        self.git_kind().is_some()
    }

    fn is_bioconductor(&self) -> bool {
        self.source.eq_ignore_ascii_case("Bioconductor")
    }

    fn is_uninstallable(&self) -> bool {
        UNINSTALLABLE_SOURCES.contains(&self.source.to_lowercase().as_str())
    }

    /// The recorded repository URL, without the `src/contrib` or
    /// `bin/<platform>/contrib/<R version>` path of the package index it was
    /// found in.
    fn repository_url(&self) -> Option<&str> {
        let url = self.repository.as_deref()?.trim().trim_end_matches('/');
        let url = match url.strip_suffix("/src/contrib") {
            Some(root) => root,
            None => match url.rsplit_once("/bin/") {
                Some((root, tail)) if tail.contains("/contrib/") => root,
                _ => url,
            },
        };
        Some(url).filter(|u| !u.is_empty())
    }

    /// The git remote of a package from a git host or URL. rsconnect also
    /// records the GitHub fields of old versions of `remotes` and
    /// `devtools`.
    fn git_remote(&self, kind: ImportedGitKind) -> ImportedGit {
        ImportedGit {
            kind,
            host: self.field_string(&["RemoteHost"]),
            username: self.field_string(&["RemoteUsername", "GithubUsername"]),
            repo: self.field_string(&["RemoteRepo", "GithubRepo"]),
            url: self.field_string(&["RemoteUrl"]),
            reference: self.field_string(&["RemoteRef", "GithubRef"]),
            sha: self.field_string(&["RemoteSha", "GithubSha1"]),
            subdir: self.field_string(&["RemoteSubdir", "GithubSubdir"]),
        }
    }

    /// The imported package. A package from a repository is from the one at
    /// `url`, named after its `Source`, or else from the one its `Source`
    /// names.
    fn imported(&self, url: Option<&str>) -> Result<ImportedPackage, Box<dyn Error>> {
        let source = if let Some(kind) = self.git_kind() {
            ImportedSource::Git(self.git_remote(kind))
        } else {
            let reference = match url {
                Some(url) => ImportedRepoRef::new(url, Some(&self.source)),
                None => ImportedRepoRef::new(&self.source, None),
            };
            if self.is_bioconductor() {
                ImportedSource::Bioconductor(Some(reference))
            } else {
                ImportedSource::Repository(Some(reference))
            }
        };
        Ok(ImportedPackage {
            name: self.name.clone(),
            version: self.version()?.to_string(),
            source,
        })
    }
}

/// A JSON scalar as text. `null`, objects and arrays are no value.
fn json_text(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => Some(s.trim().to_string()),
        Value::Number(n) => Some(n.to_string()),
        Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

/// The member of a JSON object whose name is `name`, ignoring case.
fn member<'a>(object: &'a serde_json::Map<String, Value>, name: &str) -> Option<&'a Value> {
    object
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v)
}

impl Manifest {
    fn parse(text: &str) -> Result<Manifest, Box<dyn Error>> {
        let root: Value = serde_json::from_str(text)?;
        let root = root.as_object().ok_or("not a JSON object")?;
        let r_version = member(root, "platform")
            .and_then(json_text)
            .filter(|v| !v.is_empty());
        let mut packages = BTreeMap::new();
        // rsconnect writes `"packages": null` for content without packages.
        let empty = serde_json::Map::new();
        let listed = match member(root, "packages") {
            None | Some(Value::Null) => &empty,
            Some(Value::Object(listed)) => listed,
            Some(_) => bail!("its `packages` is not an object"),
        };
        for (name, entry) in listed {
            let Some(entry) = entry.as_object() else {
                bail!("Package {} is not an object", name);
            };
            let text_of = |field: &str| member(entry, field).and_then(json_text);
            let mut fields: Vec<(String, String)> = vec![];
            for (key, value) in entry {
                if let Some(value) = json_text(value) {
                    fields.push((key.to_lowercase(), value));
                }
            }
            if let Some(Value::Object(description)) = member(entry, "description") {
                for (key, value) in description {
                    if let Some(value) = json_text(value) {
                        fields.push((key.to_lowercase(), value));
                    }
                }
            }
            packages.insert(
                name.clone(),
                ManifestPackage {
                    name: name.clone(),
                    source: text_of("Source").unwrap_or_default(),
                    repository: text_of("Repository").filter(|r| !r.is_empty()),
                    fields,
                },
            );
        }
        Ok(Manifest {
            r_version,
            packages,
        })
    }

    /// The R version of the project: `option`, the `--r-version` if given,
    /// or else the one the content was deployed with, if it has one. The `R`
    /// requirement and `rproj.lock` both follow it.
    fn project_r_version(&self, option: Option<&str>) -> Option<String> {
        option
            .map(str::to_string)
            .or_else(|| self.r_version.clone())
    }

    /// The packages to import: all but R's base packages.
    fn packages(&self) -> Vec<&ManifestPackage> {
        self.packages
            .values()
            .filter(|p| !BASE_PKGS.contains(&p.name.as_str()))
            .collect()
    }

    /// The packages of the manifest, for R `r_version` if there is one.
    /// `detect` finds the type of the repository at a URL, see
    /// [`resolve_repo`].
    ///
    /// Every repository URL of the manifest that rig can load packages from
    /// is an imported repository, named after the `Source` of its first
    /// package. The Bioconductor release is
    /// the one of the Bioconductor packages' repositories.
    ///
    /// Fails if a package cannot be installed from where it came from, or a
    /// package depends on one that the manifest does not list.
    fn imported(
        &self,
        r_version: Option<&str>,
        detect: &dyn Fn(&str) -> DetectedRepo,
    ) -> Result<ImportedProject, Box<dyn Error>> {
        let packages = self.packages();
        let source_urls = source_urls(&packages);
        check_sources(&packages, &source_urls)?;
        check_dependencies(&packages)?;

        let mut repositories: Vec<ImportedRepo> = vec![];
        let mut bioc_versions: BTreeSet<String> = BTreeSet::new();
        let mut imported: Vec<ImportedPackage> = vec![];
        for pkg in packages {
            if let Some(url) = pkg.repository_url().filter(|_| !pkg.is_git_source()) {
                if pkg.is_bioconductor() {
                    bioc_versions.extend(detect(url).bioc_version);
                }
                if is_http_url(url) && !repositories.iter().any(|r| r.url == url) {
                    repositories.push(ImportedRepo {
                        name: pkg.source.clone(),
                        url: url.to_string(),
                        bioconductor: false,
                    });
                }
            }
            // A package with no URL of its own is from the repository of the
            // other packages from its `Source`.
            let url = pkg.repository_url().or_else(|| {
                source_urls
                    .get(&pkg.source.to_lowercase())
                    .filter(|urls| urls.len() == 1)
                    .and_then(|urls| urls.values().next().copied())
            });
            imported.push(pkg.imported(url)?);
        }
        if bioc_versions.len() > 1 {
            bail!(
                "The manifest has packages from more than one Bioconductor release: {}",
                bioc_versions.into_iter().collect::<Vec<_>>().join(", ")
            );
        }
        let bioc_version = bioc_versions.into_iter().next();
        if let (Some(bioc_version), Some(r_version)) = (&bioc_version, r_version) {
            check_bioc_release(bioc_version, r_version)?;
        }
        Ok(ImportedProject {
            r_version: r_version.map(str::to_string),
            bioc_version,
            repositories,
            packages: imported,
        })
    }
}

/// Fail if the Bioconductor release `bioc_version` is not the one of R
/// `r_version`: the project is locked for that R version, with packages from
/// that release.
fn check_bioc_release(bioc_version: &str, r_version: &str) -> Result<(), Box<dyn Error>> {
    let Some(release_minor) = HC_BIOC_VERSION_TO_R_VERSION.get(bioc_version) else {
        return Ok(());
    };
    let minor = minor_r_version(r_version)?;
    if minor != *release_minor {
        bail!(
            "The manifest has packages from Bioconductor {}, which is for R {}, \
             not for R {}",
            bioc_version,
            release_minor,
            r_version
        );
    }
    Ok(())
}

/// The repository URLs of the packages of each `Source`, by lowercase
/// `Source`, then by normalized URL.
type SourceUrls<'a> = BTreeMap<String, BTreeMap<String, &'a str>>;

/// The repository URLs of each `Source`, to find the repository of a package
/// that has no URL of its own. Not for Bioconductor, which has several
/// repositories, see [`crate::import`] for where its packages come from.
fn source_urls<'a>(packages: &[&'a ManifestPackage]) -> SourceUrls<'a> {
    let mut urls: SourceUrls = BTreeMap::new();
    for pkg in packages
        .iter()
        .filter(|p| !p.is_git_source() && !p.is_bioconductor())
    {
        if let Some(url) = pkg.repository_url().filter(|u| is_http_url(u)) {
            urls.entry(pkg.source.to_lowercase())
                .or_default()
                .entry(normalize_repo_url(url))
                .or_insert(url);
        }
    }
    urls
}

/// Fail if a package does not come from a repository or a git remote, or
/// the manifest does not say which commit of which git remote.
fn check_sources(
    packages: &[&ManifestPackage],
    source_urls: &SourceUrls,
) -> Result<(), Box<dyn Error>> {
    let mut problems: Vec<String> = vec![];
    for pkg in packages {
        if let Some(kind) = pkg.git_kind() {
            let remote = pkg.git_remote(kind);
            match remote.sha.as_deref() {
                None => problems.push(format!(
                    "{} is from {}, but the manifest has no commit for it",
                    pkg.name, pkg.source
                )),
                Some(sha) if !is_commit_sha(sha) => problems.push(format!(
                    "{} is from {}, but the manifest has `{}` for its commit, \
                     which is not a commit hash",
                    pkg.name, pkg.source, sha
                )),
                Some(_) => {}
            }
            if remote.sha.is_some() && !remote.has_location() {
                problems.push(format!(
                    "{} is from {}, but the manifest does not say where to clone it from",
                    pkg.name, pkg.source
                ));
            }
        } else if pkg.is_uninstallable() {
            let what = if pkg.source.is_empty() {
                "has no Source".to_string()
            } else {
                format!("has Source `{}`", pkg.source)
            };
            problems.push(format!(
                "{} {}, it is not from a repository or a git remote",
                pkg.name, what
            ));
        } else if let Some(url) = pkg.repository_url().filter(|u| !is_http_url(u)) {
            problems.push(format!(
                "{} is from the repository at `{}`, which rig cannot use \
                 (it must be at an http:// or https:// URL)",
                pkg.name, url
            ));
        } else if pkg.repository_url().is_none()
            && source_urls
                .get(&pkg.source.to_lowercase())
                .is_some_and(|urls| urls.len() > 1)
        {
            problems.push(format!(
                "{} is from {}, but the manifest has no repository URL for it, and \
                 other packages from {} come from different repositories",
                pkg.name, pkg.source, pkg.source
            ));
        }
    }
    if !problems.is_empty() {
        bail!(
            "rig cannot install these packages of the manifest:\n  {}",
            problems.join("\n  ")
        );
    }
    Ok(())
}

/// Fail if a package depends on one that the manifest does not list. The
/// solver would add the latest version of it, which is not what was deployed.
fn check_dependencies(packages: &[&ManifestPackage]) -> Result<(), Box<dyn Error>> {
    let present: HashSet<&str> = packages.iter().map(|p| p.name.as_str()).collect();
    let mut missing: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for pkg in packages {
        for dep in pkg.dependencies() {
            if !BASE_PKGS.contains(&dep.as_str()) && !present.contains(dep.as_str()) {
                missing.entry(dep).or_default().push(pkg.name.clone());
            }
        }
    }
    if !missing.is_empty() {
        let list: Vec<String> = missing
            .iter()
            .map(|(dep, by)| format!("{} (needed by {})", dep, by.join(", ")))
            .collect();
        bail!(
            "The manifest does not list these packages that others depend on: {}",
            list.join("; ")
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::import::tests::{apply_new, test_detect, Applied};
    use crate::rproj::Rproj;

    fn fixture_path(name: &str) -> String {
        format!(
            "{}/tests/fixtures/connect/{}",
            env!("CARGO_MANIFEST_DIR"),
            name
        )
    }

    fn parse(json: &str) -> Manifest {
        Manifest::parse(json).unwrap()
    }

    fn imported(json: &str) -> Result<ImportedProject, Box<dyn Error>> {
        parse(json).imported(Some("4.4.3"), &test_detect)
    }

    /// Where the package `name` of `imported` is from.
    fn source_of(imported: &ImportedProject, name: &str) -> ImportedSource {
        let pkg = imported.packages.iter().find(|p| p.name == name).unwrap();
        pkg.source.clone()
    }

    /// Import the fixture manifest `<name>.json` into a new project, which
    /// must take every package from where it was installed from, and compare
    /// the project with `<name>.toml`. `RIG_UPDATE_GOLDEN=1` writes the
    /// project instead.
    fn import_fixture(name: &str) -> Applied {
        let json = fs::read_to_string(fixture_path(&format!("{}.json", name))).unwrap();
        let applied = apply_new(Rproj::minimal("app"), &imported(&json).unwrap());
        assert_eq!(applied.strict_error, None, "{}", name);
        let actual = toml::to_string_pretty(&applied.manifest).unwrap();
        let golden = fixture_path(&format!("{}.toml", name));
        if std::env::var_os("RIG_UPDATE_GOLDEN").is_some() {
            fs::write(&golden, &actual).unwrap();
        }
        let expected = fs::read_to_string(&golden).unwrap();
        assert_eq!(actual, expected, "{} differs from {}", name, golden);
        applied
    }

    fn locked(applied: &Applied) -> Vec<(&str, &str)> {
        applied
            .locked_versions
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .collect()
    }

    fn error_of(json: &str) -> String {
        imported(json).unwrap_err().to_string()
    }

    #[test]
    fn cran_packages_lock_their_versions() {
        let applied = import_fixture("cran");
        assert_eq!(
            locked(&applied),
            [
                ("Matrix", "= 1.7-0"),
                ("R6", "= 2.5.1"),
                ("lattice", "= 0.22-6"),
                ("rowr", "= 1.1.3"),
            ]
        );
    }

    #[test]
    fn bioconductor_release_comes_from_the_urls() {
        let json = fs::read_to_string(fixture_path("bioc.json")).unwrap();
        let imported = imported(&json).unwrap();
        assert_eq!(imported.bioc_version.as_deref(), Some("3.20"));
        import_fixture("bioc");
    }

    #[test]
    fn private_repositories_are_pinned() {
        import_fixture("custom-repo");
        import_fixture("ppm");
    }

    #[test]
    fn git_packages_lock_their_commits() {
        let applied = import_fixture("git");
        assert!(applied.locked_versions.is_empty());
        let mut shas: Vec<_> = applied
            .locked_git_shas
            .iter()
            .map(|((url, refspec, subdir), sha)| {
                (
                    url.as_str(),
                    refspec.as_deref(),
                    subdir.as_deref(),
                    sha.as_str(),
                )
            })
            .collect();
        shas.sort();
        assert_eq!(
            shas,
            [
                (
                    "https://bitbucket.org/quanttools/quanttools.git",
                    Some("master"),
                    None,
                    "3104c6d7108295d2c17b7ab712b62602bf867904"
                ),
                (
                    "https://github.com/acme-testing/adder.git",
                    None,
                    None,
                    "8f1248149d636f7427fc07a44cb750e8b49d741b"
                ),
                (
                    "https://github.com/acme-testing/sub_adder.git",
                    None,
                    Some("subadder"),
                    "7d7f31bda54403a7aad80a4c9a5a0b1c44e2625e"
                ),
                (
                    "https://gitlab.com/acme-testing/glab.git",
                    Some("v1.0.0"),
                    None,
                    "1111111111111111111111111111111111111111"
                ),
            ]
        );
    }

    #[test]
    fn r_version_comes_from_the_platform() {
        let manifest = parse(r#"{"platform": "4.3.2", "packages": {}}"#);
        assert_eq!(manifest.r_version.as_deref(), Some("4.3.2"));
        let manifest = parse(r#"{"packages": {}}"#);
        assert_eq!(manifest.r_version, None);
    }

    #[test]
    fn r_version_option_wins_over_the_platform() {
        let manifest = parse(r#"{"platform": "4.4.1", "packages": {}}"#);
        assert_eq!(
            manifest.project_r_version(Some("4.3.3")).as_deref(),
            Some("4.3.3")
        );
        assert_eq!(manifest.project_r_version(None).as_deref(), Some("4.4.1"));
        let imported = manifest.imported(Some("4.3.3"), &test_detect).unwrap();
        assert_eq!(imported.r_version.as_deref(), Some("4.3.3"));

        // Without one, the import has no R version either.
        let manifest = parse(r#"{"packages": {}}"#);
        assert_eq!(manifest.project_r_version(None), None);
        let imported = manifest.imported(None, &test_detect).unwrap();
        assert_eq!(imported.r_version, None);
    }

    #[test]
    fn a_package_without_a_url_needs_an_unambiguous_source() {
        let msg = error_of(
            r#"{"packages": {
                "a": {"Source": "internal", "Repository": "https://one.example.com",
                      "description": {"Version": "1.0.0"}},
                "b": {"Source": "internal", "Repository": "https://two.example.com",
                      "description": {"Version": "1.0.0"}},
                "c": {"Source": "internal", "description": {"Version": "1.0.0"}}
            }}"#,
        );
        assert!(
            msg.contains("c is from internal, but the manifest has no repository URL"),
            "{}",
            msg
        );
        assert!(!msg.contains("a is from"), "{}", msg);
    }

    // A Bioconductor package without a URL is from the Bioconductor
    // repositories, whichever of them the others came from.
    #[test]
    fn a_bioconductor_package_without_a_url_keeps_its_source() {
        let imported = imported(
            r#"{"packages": {
                "a": {"Source": "Bioconductor",
                      "Repository": "https://bioc.example.com/packages/3.20/bioc",
                      "description": {"Version": "1.0.0"}},
                "b": {"Source": "Bioconductor",
                      "Repository": "https://bioc.example.com/packages/3.20/data/annotation",
                      "description": {"Version": "1.0.0"}},
                "c": {"Source": "Bioconductor", "description": {"Version": "1.0.0"}}
            }}"#,
        )
        .unwrap();
        assert_eq!(
            source_of(&imported, "c"),
            ImportedSource::Bioconductor(Some(ImportedRepoRef::Named("Bioconductor".to_string())))
        );
    }

    // Even if its `Source` names the repository of other packages, or CRAN.
    #[test]
    fn a_package_without_a_url_is_from_the_repository_of_its_source_url() {
        let imported = imported(
            r#"{"packages": {
                "a": {"Source": "internal", "Repository": "https://ppm.example.com/cran",
                      "description": {"Version": "1.0.0"}},
                "b": {"Source": "CRAN", "Repository": "https://ppm.example.com/cran",
                      "description": {"Version": "1.0.0"}},
                "c": {"Source": "CRAN", "Repository": "https://PPM.example.com:443/cran/",
                      "description": {"Version": "1.0.0"}},
                "d": {"Source": "CRAN", "description": {"Version": "1.0.0"}}
            }}"#,
        )
        .unwrap();
        assert_eq!(
            source_of(&imported, "d"),
            ImportedSource::Repository(Some(ImportedRepoRef::new(
                "https://ppm.example.com/cran",
                Some("CRAN")
            )))
        );
    }

    #[test]
    fn rig_proj_connect_import_runs_the_import() {
        let argv = [
            "rig",
            "proj",
            "connect",
            "import",
            "--dependencies",
            "--input",
            "/nonexistent/manifest.json",
        ];
        let matches = crate::args::rig_app().try_get_matches_from(argv).unwrap();
        let (_, projargs) = matches.subcommand().unwrap();
        let err = crate::proj::sc_proj(projargs, &matches).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Cannot read /nonexistent/manifest.json"),
            "{}",
            err
        );
    }

    #[test]
    fn base_packages_are_left_out() {
        let imported = imported(
            r#"{"packages": {
                "grid": {"Source": "CRAN", "description": {"Version": "4.4.3"}},
                "R6": {"Source": "CRAN", "description": {"Version": "2.5.1", "Imports": "grid"}}
            }}"#,
        )
        .unwrap();
        let names: Vec<&str> = imported.packages.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["R6"]);
    }

    #[test]
    fn repository_urls_lose_their_index_path() {
        let imported = imported(
            r#"{"packages": {
                "a": {"Source": "CRAN", "Repository": "https://cran.example.com/src/contrib",
                      "description": {"Version": "1.0"}},
                "b": {"Source": "CRAN",
                      "Repository": "https://cran.example.com/bin/macosx/big-sur-arm64/contrib/4.4",
                      "description": {"Version": "1.0"}},
                "c": {"Source": "internal", "Repository": "https://pkgs.example.com/prod/",
                      "description": {"Version": "1.0"}}
            }}"#,
        )
        .unwrap();
        let repos: Vec<(&str, &str)> = imported
            .repositories
            .iter()
            .map(|r| (r.name.as_str(), r.url.as_str()))
            .collect();
        assert_eq!(
            repos,
            [
                ("CRAN", "https://cran.example.com"),
                ("internal", "https://pkgs.example.com/prod"),
            ]
        );
        let b = imported.packages.iter().find(|p| p.name == "b").unwrap();
        assert_eq!(
            b.source,
            ImportedSource::Repository(Some(ImportedRepoRef::Url {
                url: "https://cran.example.com".to_string(),
                name: Some("CRAN".to_string()),
            }))
        );
    }

    #[test]
    fn uninstallable_sources_fail() {
        let msg = error_of(
            r#"{"packages": {
                "a": {"Source": "local", "description": {"Version": "1.0"}},
                "b": {"description": {"Version": "1.0"}},
                "c": {"Source": "github", "description": {"Version": "1.0",
                      "RemoteUsername": "acme", "RemoteRepo": "c"}},
                "d": {"Source": "git", "description": {"Version": "1.0",
                      "RemoteSha": "1111111111111111111111111111111111111111"}}
            }}"#,
        );
        assert!(msg.contains("a has Source `local`"), "{}", msg);
        assert!(msg.contains("b has no Source"), "{}", msg);
        assert!(
            msg.contains("c is from github, but the manifest has no commit"),
            "{}",
            msg
        );
        assert!(
            msg.contains("d is from git, but the manifest does not say where"),
            "{}",
            msg
        );
    }

    #[test]
    fn missing_dependencies_fail() {
        let msg = error_of(
            r#"{"packages": {
                "a": {"Source": "CRAN", "description": {"Version": "1.0",
                      "Imports": "b (>= 1.0),\n  methods", "LinkingTo": "cpp11"}}
            }}"#,
        );
        assert!(
            msg.contains("b (needed by a); cpp11 (needed by a)"),
            "{}",
            msg
        );
    }

    #[test]
    fn mixed_bioconductor_releases_fail() {
        let msg = error_of(
            r#"{"packages": {
                "a": {"Source": "Bioconductor",
                      "Repository": "https://bioconductor.org/packages/3.19/bioc/src/contrib",
                      "description": {"Version": "1.0"}},
                "b": {"Source": "Bioconductor",
                      "Repository": "https://bioconductor.org/packages/3.20/bioc/src/contrib",
                      "description": {"Version": "1.0"}}
            }}"#,
        );
        assert!(msg.contains("3.19, 3.20"), "{}", msg);
    }

    #[test]
    fn repositories_that_are_not_at_an_http_url_fail() {
        let msg = error_of(
            r#"{"packages": {
                "a": {"Source": "files", "Repository": "file:///srv/cran",
                      "description": {"Version": "1.0"}},
                "b": {"Source": "Bioconductor", "Repository": "file:///srv/bioc",
                      "description": {"Version": "1.0"}},
                "c": {"Source": "Bioconductor",
                      "Repository": "https://bioconductor.org/packages/3.20/bioc/src/contrib",
                      "description": {"Version": "1.0"}}
            }}"#,
        );
        assert!(
            msg.contains("a is from the repository at `file:///srv/cran`"),
            "{}",
            msg
        );
        assert!(
            msg.contains("b is from the repository at `file:///srv/bioc`"),
            "{}",
            msg
        );
        assert!(!msg.contains("c is from"), "{}", msg);
    }

    #[test]
    fn a_git_commit_must_be_a_commit_hash() {
        let msg = error_of(
            r#"{"packages": {
                "a": {"Source": "github", "description": {"Version": "1.0",
                      "RemoteUsername": "acme", "RemoteRepo": "a", "RemoteSha": "main"}}
            }}"#,
        );
        assert!(msg.contains("`main` for its commit"), "{}", msg);
    }

    #[test]
    fn packages_must_be_an_object() {
        assert!(Manifest::parse(r#"{"packages": []}"#).is_err());
        assert!(Manifest::parse(r#"{"packages": "a"}"#).is_err());
        assert!(Manifest::parse(r#"{"packages": {}}"#).is_ok());
    }

    #[test]
    fn missing_packages_are_none() {
        for json in [r#"{"platform": "4.4.1"}"#, r#"{"packages": null}"#] {
            let manifest = parse(json);
            assert!(manifest.packages.is_empty(), "{}", json);
            assert!(imported(json).unwrap().packages.is_empty(), "{}", json);
        }
    }

    #[test]
    fn an_r_version_without_the_bioconductor_release_fails() {
        let json = r#"{"packages": {
            "a": {"Source": "Bioconductor",
                  "Repository": "https://bioconductor.org/packages/3.20/bioc/src/contrib",
                  "description": {"Version": "1.0"}}
        }}"#;
        let msg = parse(json)
            .imported(Some("4.3.3"), &test_detect)
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("Bioconductor 3.20, which is for R 4.4"),
            "{}",
            msg
        );
        assert!(parse(json).imported(Some("4.4.1"), &test_detect).is_ok());
    }

    // A package without a recorded URL is from the repository its `Source`
    // names, which may be one that another package has a URL for.
    #[test]
    fn a_package_without_a_url_is_from_the_repository_its_source_names() {
        let url = "https://pkgs.example.com/prod";
        let imported = imported(&format!(
            r#"{{"packages": {{
                "a": {{"Source": "internal", "description": {{"Version": "1.0"}}}},
                "b": {{"Source": "internal", "Repository": "{}",
                      "description": {{"Version": "1.0"}}}},
                "c": {{"Source": "CRAN", "description": {{"Version": "1.0"}}}},
                "d": {{"Source": "Bioconductor", "description": {{"Version": "1.0"}}}}
            }}}}"#,
            url
        ))
        .unwrap();
        assert_eq!(
            imported.repositories,
            [ImportedRepo {
                name: "internal".to_string(),
                url: url.to_string(),
                bioconductor: false,
            }]
        );
        let named = |name: &str| Some(ImportedRepoRef::Named(name.to_string()));
        let internal = ImportedSource::Repository(Some(ImportedRepoRef::Url {
            url: url.to_string(),
            name: Some("internal".to_string()),
        }));
        assert_eq!(source_of(&imported, "a"), internal);
        assert_eq!(source_of(&imported, "b"), internal);
        assert_eq!(
            source_of(&imported, "c"),
            ImportedSource::Repository(named("CRAN"))
        );
        assert_eq!(
            source_of(&imported, "d"),
            ImportedSource::Bioconductor(named("Bioconductor"))
        );
    }

    #[test]
    fn package_without_version_fails() {
        let msg = error_of(r#"{"packages": {"a": {"Source": "CRAN", "description": {}}}}"#);
        assert!(msg.contains("a has no Version"), "{}", msg);
    }
}
