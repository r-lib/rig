use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::fmt;
use std::ops::Bound;

use log::debug;
use pubgrub::*;
use serde::{Deserialize, Serialize};

use crate::dcf::*;
use crate::output::OUTPUT;
use crate::repos::feed::RepoId;
use crate::repos::r_universe::RUniverseRemote;

type RPackageName = String;

/// A source of package metadata that the registry can query lazily, one package
/// at a time, instead of preloading every version up front. Returns all known
/// versions of `package` (with their dependencies); an empty vector means the
/// package is unknown.
pub trait PackageVersionLoader: Send {
    fn load_versions(&self, package: &str) -> Result<Vec<crate::dcf::Package>, Box<dyn Error>>;

    /// The `OS_type` of `package`, if [`Self::load_versions`] found no
    /// version of it only because they do not work on the OS of the solve.
    /// For the message about the missing package.
    fn os_type_hidden(&self, _package: &str) -> Option<String> {
        None
    }

    /// The versions of `package` that [`Self::load_versions`] left out
    /// because their repository blocks them, with the reason, see
    /// [`crate::repos::policy::VersionPolicy::block_reason`]. For the
    /// messages about them.
    fn blocked_hidden(&self, _package: &str) -> Vec<(RPackageVersion, String)> {
        vec![]
    }
}

/// Which artifact of a package version gets installed.
///
/// This is part of the solver's version type rather than a choice made after
/// solving, because a binary build is only usable if the `LinkingTo` dependency
/// versions it was compiled against are the ones the solve actually picks.
/// Expressing that as dependencies *of the artifact* is what lets pubgrub
/// backtrack to another build, or to the source tarball, instead of us silently
/// installing a binary whose ABI does not match its dependencies.
///
/// `LowerBound` and `UpperBound` are not artifacts anybody can install. They
/// exist so that a constraint on a *version* becomes a range that covers, or
/// excludes, all of that version's artifacts — see
/// [`rpackage_version_ranges_from_constraints`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum Artifact {
    /// Sorts below every real artifact of the same version.
    LowerBound,
    /// The source tarball. Always available, so it is the fallback.
    Source,
    /// The `n`th row of the package's binary index. Binaries sort above the
    /// source tarball, so `choose_version` prefers them at equal versions, and
    /// later rows (newer P3M snapshots) above earlier ones.
    Binary(u32),
    /// Sorts above every real artifact of the same version.
    UpperBound,
}

impl Artifact {
    pub fn is_binary(&self) -> bool {
        matches!(self, Artifact::Binary(_))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct RegistryPackageVersion {
    pub name: RPackageName,
    pub version: RPackageVersion,
    #[serde(default = "artifact_source")]
    pub artifact: Artifact,
}

fn artifact_source() -> Artifact {
    Artifact::Source
}

impl RegistryPackageVersion {
    pub fn new(name: &str, version_str: &str) -> Result<Self, Box<dyn std::error::Error>> {
        Ok(RegistryPackageVersion {
            name: name.to_string(),
            version: RPackageVersion::from_str(version_str)?,
            artifact: Artifact::Source,
        })
    }

    /// A version used only as a range boundary, never as a candidate.
    fn bound(name: &str, version: &RPackageVersion, artifact: Artifact) -> Self {
        RegistryPackageVersion {
            name: name.to_string(),
            version: version.clone(),
            artifact,
        }
    }

    /// The range that covers every artifact of one version.
    fn artifacts_of(name: &str, version: &RPackageVersion) -> RPackageVersionRanges {
        // `between` is half-open, and `UpperBound` is not a candidate, so this is
        // every artifact of `version` and nothing else.
        RPackageVersionRanges::between(
            RegistryPackageVersion::bound(name, version, Artifact::LowerBound),
            RegistryPackageVersion::bound(name, version, Artifact::UpperBound),
        )
    }
}

impl Ord for RegistryPackageVersion {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // The name is deliberately not compared: pubgrub only ever orders
        // versions of one and the same package. The artifact is the least
        // significant key, so a newer version always beats an older one and a
        // binary only wins against the same version's source tarball.
        self.version
            .cmp(&other.version)
            .then_with(|| self.artifact.cmp(&other.artifact))
    }
}

impl PartialOrd for RegistryPackageVersion {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for RegistryPackageVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // The artifact is shown because pubgrub's conflict reports are written in
        // terms of versions, and "1.1.4 (binary 3)" versus "1.1.4" is exactly the
        // distinction those reports need to explain a LinkingTo conflict.
        match self.artifact {
            Artifact::Binary(row) => write!(f, "{} (binary {})", self.version, row),
            _ => write!(f, "{}", self.version),
        }
    }
}

pub type RPackageVersionRanges = version_ranges::Ranges<RegistryPackageVersion>;

/// The synthetic package a single project's solve is rooted at. Its
/// dependencies are the project's. Never shown to the user: the reports
/// [`format_solver_error`] renders call it "this project".
pub const PROJECT_ROOT_PKG: &str = "_project";

/// The synthetic package a workspace's solve is rooted at. It depends on
/// every member at the member's own version, which is what makes one solve
/// satisfy all of them at once.
pub const WORKSPACE_ROOT_PKG: &str = "_workspace";

/// The synthetic package a one-off `rig pkg install` solve is rooted at. Its
/// dependencies are the packages on the command line. There is no project
/// here, so [`format_solver_error`] calls them "the requested packages".
pub const REQUEST_ROOT_PKG: &str = "_request";

/// One root of a solve: a project, or one member of a workspace. Its
/// dependencies are requirements the solution has to satisfy, and its name and
/// version are what other members see when they depend on it.
#[derive(Debug)]
pub struct SolveRoot {
    pub name: RPackageName,
    pub version: RPackageVersion,
    pub deps: PackageDependencies,
}

impl SolveRoot {
    /// The single root of a plain project's solve, named [`PROJECT_ROOT_PKG`].
    pub fn project(deps: PackageDependencies) -> Result<Self, Box<dyn Error>> {
        Ok(SolveRoot {
            name: PROJECT_ROOT_PKG.to_string(),
            version: RPackageVersion::from_str("1.0.0")?,
            deps,
        })
    }

    /// The single root of a `rig pkg install` solve, named
    /// [`REQUEST_ROOT_PKG`]: `deps` are the packages the user asked for.
    pub fn request(deps: PackageDependencies) -> Result<Self, Box<dyn Error>> {
        Ok(SolveRoot {
            name: REQUEST_ROOT_PKG.to_string(),
            version: RPackageVersion::from_str("1.0.0")?,
            deps,
        })
    }
}

/// Register the roots of a solve in `reg` and return the package version to
/// call [`resolve`] with.
///
/// A single root *is* the solve's root, so a plain project resolves exactly as
/// it did before workspaces existed, with the same conflict reports. Several
/// roots are the members of a workspace: each becomes a package of its own, at
/// its declared version, so that a member depending on a sibling gets the
/// sibling's real dependencies, and the synthetic [`WORKSPACE_ROOT_PKG`] pins
/// them all, which is what forces one solution to satisfy every member.
///
/// Every root is marked local ([`RPackageRegistry::mark_local`]): a member is a
/// directory in the monorepo, and a synthetic root is not a package at all, so
/// neither is anything to download.
///
/// `self_alias`, when given, is registered the same way as a root, so that a
/// plain project whose own name matches one of its dependencies resolves that
/// dependency to itself, at its declared version and dependencies, rather than
/// fetching it from CRAN/PPM. Unlike a root it never affects which package
/// [`resolve`] is called for: a plain project still solves as `_project`.
pub fn register_roots(
    reg: &RPackageRegistry,
    roots: &[SolveRoot],
    self_alias: Option<&SolveRoot>,
) -> Result<(RPackageName, RegistryPackageVersion), Box<dyn Error>> {
    if roots.is_empty() {
        bail!("Nothing to solve, no project or workspace member was given");
    }

    for root in roots.iter().chain(self_alias) {
        reg.add_package_version(
            root.name.clone(),
            RegistryPackageVersion {
                name: root.name.clone(),
                version: root.version.clone(),
                artifact: Artifact::Source,
            },
            rpackage_version_ranges_from_constraints(&root.deps, true),
        );
        reg.mark_local(&root.name);
    }

    if let [only] = roots {
        return Ok((
            only.name.clone(),
            RegistryPackageVersion {
                name: only.name.clone(),
                version: only.version.clone(),
                artifact: Artifact::Source,
            },
        ));
    }

    // A member has exactly one version in the registry, the one just added, so
    // the pin is a singleton on that artifact rather than a version range:
    // there is nothing to choose between, and a range would read as the
    // nonsense `>=1.0.0, <1.0.0` in a conflict report.
    let mut pins = HashMap::with_hasher(rustc_hash::FxBuildHasher);
    for root in roots {
        pins.insert(
            root.name.clone(),
            RPackageVersionRanges::singleton(RegistryPackageVersion {
                name: root.name.clone(),
                version: root.version.clone(),
                artifact: Artifact::Source,
            }),
        );
    }
    let version = RegistryPackageVersion::new(WORKSPACE_ROOT_PKG, "1.0.0")?;
    reg.add_package_version(WORKSPACE_ROOT_PKG.to_string(), version.clone(), pins);
    reg.mark_local(WORKSPACE_ROOT_PKG);

    Ok((WORKSPACE_ROOT_PKG.to_string(), version))
}

pub fn rpackage_version_ranges_from_constraints(
    constraints: &PackageDependencies,
    dev: bool,
) -> HashMap<RPackageName, RPackageVersionRanges, rustc_hash::FxBuildHasher> {
    let mut vranges = HashMap::with_hasher(rustc_hash::FxBuildHasher);
    for dep in constraints.dependencies.iter() {
        if !dev && dep.types.iter().all(|x| DEP_TYPES_SOFT.contains(x)) {
            // we ignore soft dependencies for now, as they are not required for installation
            continue;
        }
        let mut vs = RPackageVersionRanges::full();
        for cs in dep.constraints.iter() {
            // A DESCRIPTION constraint is on the version, and says nothing about
            // which artifact of it to use, so each bound has to fall outside the
            // whole run of that version's artifacts: `>= 1.2` includes 1.2's
            // source *and* binary rows, while `> 1.2` excludes all of them.
            let lo = RegistryPackageVersion::bound(&dep.name, &cs.version, Artifact::LowerBound);
            let hi = RegistryPackageVersion::bound(&dep.name, &cs.version, Artifact::UpperBound);
            match cs.constraint_type {
                VersionConstraintType::Less => {
                    vs = vs.intersection(&Range::strictly_lower_than(lo));
                }
                VersionConstraintType::LessOrEqual => {
                    vs = vs.intersection(&Range::strictly_lower_than(hi));
                }
                VersionConstraintType::Equal => {
                    vs = vs.intersection(&RegistryPackageVersion::artifacts_of(
                        &dep.name,
                        &cs.version,
                    ));
                }
                VersionConstraintType::Greater => {
                    vs = vs.intersection(&Range::higher_than(hi));
                }
                VersionConstraintType::GreaterOrEqual => {
                    vs = vs.intersection(&Range::higher_than(lo));
                }
            }
        }
        vranges.insert(dep.name.clone(), vs);
    }
    vranges
}

/// What a package version's dependencies look like when it is installed from a
/// binary build: the version's own dependencies, with every `LinkingTo`
/// dependency pinned to the version the binary was compiled against.
///
/// Returns `None` when the build must not be offered at all: a pin that
/// contradicts the declared range can never hold, so the build is dead weight
/// for the solver.
///
/// Entries are *skipped* rather than pinned in two cases:
///
/// * `R` and the base packages, because the solver equates their version with
///   the R version, which is not what a `linkingto` entry means;
/// * a name the version does not declare a dependency on. The `linkingto`
///   column is the transitive header closure of the build, not just the
///   package's own `LinkingTo:` field — a macOS arm64 build of ragg 1.5.2, whose
///   `LinkingTo:` is `systemfonts, textshaping`, also lists `cpp11`, which those
///   two link to. Pinning such a name would add a dependency that is not in the
///   source metadata, and it would then leak into the lockfile's dependency
///   lists; rejecting the build over it would fall back to a source build of
///   every package with an indirect header dependency. The direct entries are
///   still pinned, and they pin their own `linkingto` in turn, so the chain is
///   constrained where it is declared.
fn binary_artifact_deps(
    source: &HashMap<RPackageName, RPackageVersionRanges, rustc_hash::FxBuildHasher>,
    binary: &BinaryArtifact,
) -> Option<HashMap<RPackageName, RPackageVersionRanges, rustc_hash::FxBuildHasher>> {
    let mut deps = source.clone();
    for (name, version, _sha256) in binary.linkingto.iter() {
        if is_base_package(name) {
            continue;
        }
        let Some(declared) = deps.get(name) else {
            continue;
        };
        let pinned = declared.intersection(&RegistryPackageVersion::artifacts_of(name, version));
        if pinned.is_empty() {
            return None;
        }
        deps.insert(name.clone(), pinned);
    }
    Some(deps)
}

/// Whether a name is R itself or one of the base packages, which ship with R
/// and so are never downloaded, resolved or looked up in a binary index.
pub fn is_base_package(name: &str) -> bool {
    name == "R" || crate::proj::BASE_PKGS.contains(&name)
}

/// One binary build of one package version, as the solver needs to see it.
#[derive(Debug, Clone)]
pub struct BinaryArtifact {
    pub version: RPackageVersion,
    /// Row index in the package's binary index, i.e. the payload of
    /// [`Artifact::Binary`]. Two builds of the same version differ in nothing
    /// else, so this is what identifies them.
    pub row: u32,
    pub url: String,
    /// Hash of the upstream CRAN source tarball this version was built from.
    /// The same on every platform's build of a version, and not a checksum of
    /// anything downloadable — see `crate::repos::binaries`.
    pub sha256: String,
    /// The `LinkingTo` dependency versions this build was compiled against, with
    /// their own upstream-CRAN hashes. This, not [`BinaryArtifact::sha256`], is
    /// what tells two builds of the same version apart.
    pub linkingto: Vec<(RPackageName, RPackageVersion, String)>,
    /// The repository whose index has this build. A version is only offered
    /// with the builds of the repository the solver took it from. `None`
    /// matches any repository.
    pub repository: Option<RepoId>,
    /// When the build was made, from the `Built` field of a CRAN-like
    /// repository's `PACKAGES` file, e.g. `2025-06-20 10:00:00 UTC`.
    pub built: Option<String>,
}

/// Everything a binary index knows about one package, for one build target.
#[derive(Debug, Default)]
pub struct PackageArtifacts {
    pub binaries: Vec<BinaryArtifact>,
    /// Source tarball URLs, by version. The index carries these too, and they
    /// are snapshot-pinned, unlike the CRAN URLs we would otherwise guess.
    pub source_urls: HashMap<RPackageVersion, String>,
    /// Upstream-CRAN hashes of the source tarballs, by version, from the same
    /// index rows as [`PackageArtifacts::source_urls`].
    pub source_sha256: HashMap<RPackageVersion, String>,
}

/// Provenance of a package version fetched from a git/GitHub source rather
/// than a repository index, recorded alongside `add_package_version` so the
/// lockfile writer can emit the standard R-ecosystem `Remote*` fields (see
/// `RPackageRegistry::set_git_source`) instead of a CRAN download URL.
#[derive(Debug, Clone)]
pub struct GitSourceInfo {
    /// `"github"` or `"git"`.
    pub remote_type: &'static str,
    /// The clone URL, e.g. `https://github.com/r-lib/crayon.git`.
    pub url: String,
    /// GitHub host part, e.g. `github.com`. `None` for a generic `git::` host
    /// URL that is not GitHub (`RemoteType` is `"git"`, which has no
    /// `RemoteHost`/`RemoteRepo`/`RemoteUsername` fields in the R convention).
    pub host: Option<String>,
    pub repo: Option<String>,
    pub username: Option<String>,
    pub subdir: Option<String>,
    /// The ref the user asked for (branch/tag/PR/release), human-readable.
    pub ref_: Option<String>,
    /// The commit this ref resolved to.
    pub sha: String,
    /// Whether the source is a built binary package, which is installed by
    /// unpacking it instead of by `R CMD INSTALL`. Only a `"local"` source
    /// can be one: a git checkout is source by definition, and a `url::`
    /// archive is treated as source.
    pub binary: bool,
}

/// A source of binary artifacts for one build target, queried lazily per package
/// just like [`PackageVersionLoader`].
pub trait BinaryIndexLoader: Send {
    /// The binary builds of `package` available for the target. An empty result
    /// means the package has no binaries, which is not an error.
    fn load_artifacts(&self, package: &str) -> Result<PackageArtifacts, Box<dyn Error>>;

    /// How the target is spelled in a lockfile, e.g. `macos-arm64`.
    fn target_name(&self) -> String;

    /// Warm whatever [`BinaryIndexLoader::load_artifacts`] reads, for many
    /// packages at once, so that a loader with a per-package round trip can pay
    /// them concurrently instead of one at a time.
    ///
    /// Purely an optimization: doing nothing is a valid implementation, and
    /// `load_artifacts` must behave the same whether or not this ran.
    fn prefetch(&self, _packages: &[String]) {}
}

#[derive(Default)]
pub struct RPackageRegistry {
    // for a package we have a list of versions
    versions: RefCell<HashMap<RPackageName, Vec<RegistryPackageVersion>>>,
    // for a package version, we have a list of dependencies
    #[allow(clippy::type_complexity)]
    deps: RefCell<
        HashMap<
            (RPackageName, RegistryPackageVersion),
            HashMap<RPackageName, RPackageVersionRanges, rustc_hash::FxBuildHasher>,
        >,
    >,
    // Packages whose versions have already been resolved: either added
    // explicitly via `add_package_version`, or lazily loaded (even if the
    // loader found nothing). Used to avoid re-querying the loader.
    loaded: RefCell<HashSet<RPackageName>>,
    // Optional lazy metadata source. When set, packages are loaded on first
    // access instead of being preloaded; when `None`, the registry only knows
    // what was added explicitly.
    loader: Option<Box<dyn PackageVersionLoader>>,
    // Optional binary artifacts for the target being solved for. When `None`,
    // only source artifacts are offered, which is what `--platform source` does.
    binaries: Option<Box<dyn BinaryIndexLoader>>,
    // Download URL of every artifact we offered, for the lockfile writers. The
    // solver itself never looks at these.
    urls: RefCell<HashMap<(RPackageName, RegistryPackageVersion), String>>,
    // Upstream-CRAN hash of every artifact we offered, recorded alongside
    // `urls` and, like it, never read by the solver itself. `rig pkg install`
    // writes it into the installed package's DESCRIPTION, as `RemoteHash`, to
    // recognize later what an installed package came from.
    sha256: RefCell<HashMap<(RPackageName, RegistryPackageVersion), String>>,
    // When an artifact of a CRAN-like repository was built, from its `Built`
    // field, if the repository has one. `rig pkg install` reinstalls a
    // package if the repository has a newer build of it.
    built: RefCell<HashMap<(RPackageName, RegistryPackageVersion), String>>,
    // Build provenance of every *binary* artifact we offered: the `LinkingTo`
    // dependency versions it was compiled against, with their own hashes, as
    // `(package, version, sha256)`. Empty for source artifacts, which have no
    // build to be provenant of.
    #[allow(clippy::type_complexity)]
    linkingto:
        RefCell<HashMap<(RPackageName, RegistryPackageVersion), Vec<(String, String, String)>>>,
    // The names in each artifact's `LinkingTo:` field, for source artifacts,
    // where the provenance has to be assembled from the solution instead: a
    // source build compiles against whatever version the solve picked.
    linkingto_names: RefCell<HashMap<(RPackageName, RegistryPackageVersion), Vec<RPackageName>>>,
    // Packages that are not installed from a repository: the synthetic solve
    // roots, and the members of a workspace, which are directories in the
    // monorepo. They take part in the solve, so that everything else is
    // resolved against their dependencies, but there is no artifact to
    // download and so nothing for a lockfile to record.
    locals: RefCell<HashSet<RPackageName>>,
    // Provenance of a package version fetched from a git/GitHub source, see
    // `GitSourceInfo`. Populated by `set_git_source`, read by the lockfile
    // writer (`RprojLockTarget::from_solution`) in place of `urls`/`sha256`.
    git_sources: RefCell<HashMap<(RPackageName, RegistryPackageVersion), GitSourceInfo>>,
    // The repository (CRAN or a Bioconductor release) of every artifact we
    // offered from a repository, for the lockfile writers.
    repositories: RefCell<HashMap<(RPackageName, RegistryPackageVersion), RepoId>>,
    // The Bioconductor release the loader searches besides CRAN, if any.
    bioc_version: Option<String>,
    // The repositories of the solve, for the message about a package none of
    // them has, if they are not just CRAN and Bioconductor. See
    // `with_repo_description`.
    repos_description: Option<String>,
    // Package to the repository it is pinned to, for the same message.
    pinned: HashMap<RPackageName, String>,
    // The mirror of every feed of the solve that has one, e.g. a CRAN
    // mirror for CRAN's feed, see `MetadataFeed::mirror`. Never read by the
    // solver itself, only by the lockfile writer, which downloads source
    // packages from the mirror first.
    mirrors: HashMap<RepoId, String>,
    // The configured repository of every feed of the solve that has one,
    // see `MetadataFeed::name`. Only read by the lockfile writer, for the
    // versions in `non_cran_sources`.
    feed_names: HashMap<RepoId, String>,
    // The versions of the CRAN feed that do not come from CRAN, according
    // to their `PPMSource`, see `is_cran_source`. The lockfile records the
    // feed's repository for them instead of CRAN.
    non_cran_sources: RefCell<HashSet<(RPackageName, RPackageVersion)>>,
    // The r-universe repositories of the solve, see `with_r_universes`.
    r_universes: HashSet<RepoId>,
    // Where every artifact of an r-universe repository was built from, see
    // `set_r_universe_remote`. Never read by the solver itself, only by the
    // lockfile writer.
    r_universe_remotes: RefCell<HashMap<(RPackageName, RegistryPackageVersion), RUniverseRemote>>,
    // The `SystemRequirements` of every package version we know one for, by
    // version rather than by artifact: the source and binary builds of a
    // version share it. Never read by the solver itself, only by the lockfile
    // writer, see `RprojLockTarget::from_solution`.
    system_requirements: RefCell<HashMap<(RPackageName, RPackageVersion), String>>,
    // The `OS_type` of every package version that has one, for the
    // lockfile, like `system_requirements`, so that `rig proj sync` can skip
    // the packages of a source-only lock that do not work on its OS.
    os_type: RefCell<HashMap<(RPackageName, RPackageVersion), String>>,
    // The known vulnerabilities of every package version that has any,
    // from its repository's extended metadata. Never read by the solver
    // itself: a vulnerable version is not avoided, the callers warn about
    // it after the solve.
    vulnerabilities:
        RefCell<HashMap<(RPackageName, RPackageVersion), Vec<crate::repos::policy::Vulnerability>>>,
    // How many newest binaries win. Can be None.
    prefer_binary: Option<usize>,
    // Passed over newer version that does not have a binary.
    held_back: RefCell<HashMap<(RPackageName, RegistryPackageVersion), RPackageVersion>>,
    // The version to pick for a package, if it is still allowed, typically
    // the one an existing lock file pins. See `with_preferences`.
    preferred: HashMap<RPackageName, RPackageVersion>,
    // Extra version ranges, on top of what the dependencies ask for, for
    // this solve only. See `with_overrides`.
    overrides: HashMap<RPackageName, RPackageVersionRanges, rustc_hash::FxBuildHasher>,
}

impl RPackageRegistry {
    /// A registry that lazily loads package versions from `loader` on demand,
    /// and also offers the binary builds `binaries` knows about. With no
    /// `binaries` loader only source artifacts are offered.
    pub fn with_loaders(
        loader: Box<dyn PackageVersionLoader>,
        binaries: Option<Box<dyn BinaryIndexLoader>>,
    ) -> Self {
        RPackageRegistry {
            loader: Some(loader),
            binaries,
            ..Default::default()
        }
    }

    /// Record the Bioconductor release the loader searches, see
    /// [`Self::bioc_version`].
    pub fn with_bioc_version(mut self, bioc_version: Option<String>) -> Self {
        self.bioc_version = bioc_version;
        self
    }

    /// Name the repositories of the solve, e.g. `CRAN or acme`, and the
    /// repository each pinned package is pinned to, for the message about a
    /// package that is not available.
    pub fn with_repo_description(
        mut self,
        description: Option<String>,
        pinned: HashMap<RPackageName, String>,
    ) -> Self {
        self.repos_description = description;
        self.pinned = pinned;
        self
    }

    /// The Bioconductor release the solve searched besides CRAN, if any.
    pub fn bioc_version(&self) -> Option<&str> {
        self.bioc_version.as_deref()
    }

    /// Let an older binary win against the most recent version.
    pub fn prefer_binary(mut self, lookback: Option<usize>) -> Self {
        self.prefer_binary = lookback;
        self
    }

    /// Pick these versions when they are still allowed, instead of the newest
    /// one. This is how a re-solve keeps the versions an existing lock file
    /// pins: a preferred version that conflicts with something is passed over
    /// the usual way, when pubgrub backtracks.
    pub fn with_preferences(mut self, preferred: HashMap<RPackageName, RPackageVersion>) -> Self {
        self.preferred = preferred;
        self
    }

    /// Only allow the versions that satisfy these constraints, in addition to
    /// whatever the dependencies of the solve ask for. Used for the
    /// requirements of `--upgrade-package <pkg>@<version>`, which are not
    /// written to the manifest. A package that nothing depends on is not
    /// pulled in by this.
    pub fn with_overrides(mut self, overrides: &PackageDependencies) -> Self {
        self.overrides = rpackage_version_ranges_from_constraints(overrides, true);
        self
    }

    /// The version in `in_range` closest to `preferred`, which is not in it:
    /// the smallest newer version, or else the largest older one, best
    /// artifact first. With `prefer_binary` it goes on to the next closest
    /// version, at most `lookback` versions away, to find one that has a
    /// binary package, and takes the closest one if none of them has.
    fn nearest_version<'a>(
        &self,
        in_range: &[&'a RegistryPackageVersion],
        preferred: &RPackageVersion,
    ) -> Option<&'a RegistryPackageVersion> {
        let mut versions: Vec<&RPackageVersion> = in_range.iter().map(|v| &v.version).collect();
        versions.sort_unstable();
        versions.dedup();
        // Newer versions first, closest first, then older ones, closest first.
        let (older, newer): (Vec<_>, Vec<_>) = versions.into_iter().partition(|v| *v < preferred);
        let candidates: Vec<&RPackageVersion> =
            newer.into_iter().chain(older.into_iter().rev()).collect();
        let best_of = |version: &RPackageVersion| {
            in_range
                .iter()
                .copied()
                .filter(|v| &v.version == version)
                .max()
        };
        if let Some(lookback) = self.prefer_binary {
            let binary = candidates
                .iter()
                .take(lookback.max(1))
                .filter_map(|v| best_of(v))
                .find(|v| v.artifact.is_binary());
            if binary.is_some() {
                return binary;
            }
        }
        candidates.first().and_then(|v| best_of(v))
    }

    /// `range` narrowed by the override of `package`, if it has one.
    fn effective_range(
        &self,
        package: &RPackageName,
        range: &RPackageVersionRanges,
    ) -> RPackageVersionRanges {
        match self.overrides.get(package) {
            Some(extra) => range.intersection(extra),
            None => range.clone(),
        }
    }

    /// Record that `pkg` is solved from a local directory, or is a synthetic
    /// solve root, and so is not something to install. See `locals`.
    pub fn mark_local(&self, pkg: &str) {
        self.locals.borrow_mut().insert(pkg.to_string());
    }

    /// Whether `pkg` was marked by [`RPackageRegistry::mark_local`], i.e.
    /// whether the lockfile writers should skip it.
    pub fn is_local(&self, pkg: &str) -> bool {
        self.locals.borrow().contains(pkg)
    }

    /// The nearest versions of `pkg` below and above `range`, for a range that
    /// no version of `pkg` is in. `None` if some version is in `range`, i.e.
    /// when the range is not the problem.
    fn nearest_versions(
        &self,
        pkg: &RPackageName,
        range: &RPackageVersionRanges,
    ) -> Option<(Option<RPackageVersion>, Option<RPackageVersion>)> {
        self.ensure_loaded(pkg);
        let versions = self.versions.borrow();
        let versions = versions.get(pkg).map(|v| v.as_slice()).unwrap_or(&[]);
        if versions.iter().any(|v| range.contains(v)) {
            return None;
        }
        let Some((lower, upper)) = range.bounding_range() else {
            // An empty range: no version could ever match, there is nothing
            // nearer than any other.
            return None;
        };
        let below_range = |v: &RegistryPackageVersion| match lower {
            Bound::Included(b) => v < b,
            Bound::Excluded(b) => v <= b,
            Bound::Unbounded => false,
        };
        let above_range = |v: &RegistryPackageVersion| match upper {
            Bound::Included(b) => v > b,
            Bound::Excluded(b) => v >= b,
            Bound::Unbounded => false,
        };
        let below = versions.iter().filter(|v| below_range(v)).max();
        let above = versions.iter().filter(|v| above_range(v)).min();
        Some((
            below.map(|v| v.version.clone()),
            above.map(|v| v.version.clone()),
        ))
    }

    /// The version `choose_version` passed over when it picked `version` for
    /// having a binary, if that is why this artifact was chosen.
    pub fn held_back_from(
        &self,
        package: &RPackageName,
        version: &RegistryPackageVersion,
    ) -> Option<RPackageVersion> {
        self.held_back
            .borrow()
            .get(&(package.clone(), version.clone()))
            .cloned()
    }

    /// The download URL of a resolved artifact, when we know one.
    pub fn artifact_url(
        &self,
        package: &RPackageName,
        version: &RegistryPackageVersion,
    ) -> Option<String> {
        self.urls
            .borrow()
            .get(&(package.clone(), version.clone()))
            .cloned()
    }

    /// Record the mirrors of the feeds of the solve, see [`Self::mirror`].
    pub fn with_mirrors(mut self, mirrors: HashMap<RepoId, String>) -> Self {
        self.mirrors = mirrors;
        self
    }

    /// Record the names of the configured repositories of the feeds of the
    /// solve, see [`Self::lock_repository`].
    pub fn with_feed_names(mut self, names: HashMap<RepoId, String>) -> Self {
        self.feed_names = names;
        self
    }

    /// Record the r-universe repositories of the solve, see
    /// [`Self::is_r_universe`].
    pub fn with_r_universes(mut self, repos: HashSet<RepoId>) -> Self {
        self.r_universes = repos;
        self
    }

    /// Whether `repo` is an r-universe repository.
    pub fn is_r_universe(&self, repo: &RepoId) -> bool {
        self.r_universes.contains(repo)
    }

    /// Record where an artifact of an r-universe repository was built from.
    pub fn set_r_universe_remote(
        &self,
        package: &RPackageName,
        version: &RegistryPackageVersion,
        remote: RUniverseRemote,
    ) {
        self.r_universe_remotes
            .borrow_mut()
            .insert((package.clone(), version.clone()), remote);
    }

    /// Where an artifact of an r-universe repository was built from, if
    /// known.
    pub fn r_universe_remote(
        &self,
        package: &RPackageName,
        version: &RegistryPackageVersion,
    ) -> Option<RUniverseRemote> {
        self.r_universe_remotes
            .borrow()
            .get(&(package.clone(), version.clone()))
            .cloned()
    }

    /// The mirror of the feed `repo`, without a trailing `/`, if it has one.
    pub fn mirror(&self, repo: &RepoId) -> Option<&str> {
        self.mirrors.get(repo).map(|m| m.as_str())
    }

    /// The repository of a resolved artifact, when it came from one.
    pub fn artifact_repository(
        &self,
        package: &RPackageName,
        version: &RegistryPackageVersion,
    ) -> Option<RepoId> {
        self.repositories
            .borrow()
            .get(&(package.clone(), version.clone()))
            .cloned()
    }

    /// The repository of a resolved artifact, as the lock file records it:
    /// `None` for CRAN, also for a non-repository artifact. A version of the
    /// CRAN feed that does not come from CRAN, e.g. a GitHub package of a PPM
    /// repository that also has CRAN, is recorded under the name of the
    /// feed's repository.
    pub fn lock_repository(
        &self,
        package: &RPackageName,
        version: &RegistryPackageVersion,
    ) -> Option<String> {
        match self.artifact_repository(package, version)? {
            RepoId::Cran => {
                let key = (package.clone(), version.version.clone());
                if self.non_cran_sources.borrow().contains(&key) {
                    self.feed_names.get(&RepoId::Cran).cloned()
                } else {
                    None
                }
            }
            repo => Some(repo.to_string()),
        }
    }

    /// When a resolved artifact of a CRAN-like repository was built, if the
    /// repository says.
    pub fn artifact_built(
        &self,
        package: &RPackageName,
        version: &RegistryPackageVersion,
    ) -> Option<String> {
        self.built
            .borrow()
            .get(&(package.clone(), version.clone()))
            .cloned()
    }

    /// The upstream-CRAN hash of a resolved artifact, when we know one.
    ///
    /// This identifies the CRAN artifact the version was built from. It is *not*
    /// a checksum of what the artifact's URL serves, and must not be used to
    /// verify a download — see the `crate::repos::binaries` module docs.
    pub fn artifact_sha256(
        &self,
        package: &RPackageName,
        version: &RegistryPackageVersion,
    ) -> Option<String> {
        self.sha256
            .borrow()
            .get(&(package.clone(), version.clone()))
            .cloned()
    }

    /// The `LinkingTo` build provenance of a resolved *binary* artifact, as
    /// `(package, version, sha256)`. Empty for a source artifact; use
    /// [`RPackageRegistry::linkingto_names`] and the solution for those.
    pub fn artifact_linkingto(
        &self,
        package: &RPackageName,
        version: &RegistryPackageVersion,
    ) -> Vec<(String, String, String)> {
        self.linkingto
            .borrow()
            .get(&(package.clone(), version.clone()))
            .cloned()
            .unwrap_or_default()
    }

    /// The names in a resolved artifact's `LinkingTo:` field.
    ///
    /// A source package is compiled against whichever versions of these the
    /// solve picked, so its provenance can only be read off the solution.
    pub fn linkingto_names(
        &self,
        package: &RPackageName,
        version: &RegistryPackageVersion,
    ) -> Vec<RPackageName> {
        self.linkingto_names
            .borrow()
            .get(&(package.clone(), version.clone()))
            .cloned()
            .unwrap_or_default()
    }

    /// The build target binaries were resolved for, `None` for a source-only
    /// solve.
    pub fn binary_target(&self) -> Option<String> {
        self.binaries.as_ref().map(|b| b.target_name())
    }

    /// Record that `pkg`/`ver` was fetched from a git/GitHub source, not a
    /// repository index. Used together with `add_package_version` (which
    /// registers the version and its dependencies) — this only attaches the
    /// provenance the lockfile writer needs.
    pub fn set_git_source(
        &self,
        pkg: RPackageName,
        ver: RegistryPackageVersion,
        info: GitSourceInfo,
    ) {
        self.git_sources.borrow_mut().insert((pkg, ver), info);
    }

    /// The git/GitHub provenance of a resolved artifact, when it has one.
    pub fn git_source(
        &self,
        package: &RPackageName,
        version: &RegistryPackageVersion,
    ) -> Option<GitSourceInfo> {
        self.git_sources
            .borrow()
            .get(&(package.clone(), version.clone()))
            .cloned()
    }

    /// Record the `SystemRequirements` of `pkg` `version`.
    pub fn set_system_requirements(
        &self,
        pkg: &RPackageName,
        version: &RPackageVersion,
        text: String,
    ) {
        self.system_requirements
            .borrow_mut()
            .insert((pkg.clone(), version.clone()), text);
    }

    /// The `SystemRequirements` of `pkg` `version`, when it has any.
    pub fn system_requirements(
        &self,
        pkg: &RPackageName,
        version: &RPackageVersion,
    ) -> Option<String> {
        self.system_requirements
            .borrow()
            .get(&(pkg.clone(), version.clone()))
            .cloned()
    }

    /// The message about `pkg` having no versions because they only work on
    /// another OS, according to their `OS_type`.
    fn os_type_hint(&self, pkg: &RPackageName) -> Option<String> {
        let os_type = self.loader.as_ref()?.os_type_hidden(pkg)?;
        Some(format!(
            "Package {} only works on {} (OS_type: {}).",
            pkg,
            crate::dcf::describe_os_type(&os_type),
            os_type
        ))
    }

    /// The known vulnerabilities of `pkg` `version`, if it has any.
    pub fn vulnerabilities(
        &self,
        pkg: &RPackageName,
        version: &RPackageVersion,
    ) -> Option<Vec<crate::repos::policy::Vulnerability>> {
        self.vulnerabilities
            .borrow()
            .get(&(pkg.clone(), version.clone()))
            .cloned()
    }

    /// The versions of `pkg` that the solve does not see because their
    /// repository blocks them, with the reason.
    pub fn blocked_versions(&self, pkg: &RPackageName) -> Vec<(RPackageVersion, String)> {
        match self.loader.as_ref() {
            Some(loader) => {
                self.ensure_loaded(pkg);
                loader.blocked_hidden(pkg)
            }
            None => vec![],
        }
    }

    /// The message about the blocked versions of `pkg`, the ones in `range`
    /// if that is given.
    fn blocked_hint(
        &self,
        pkg: &RPackageName,
        range: Option<&RPackageVersionRanges>,
    ) -> Option<String> {
        let blocked: Vec<(RPackageVersion, String)> = self
            .blocked_versions(pkg)
            .into_iter()
            .filter(|(v, _)| {
                range.is_none_or(|r| {
                    r.contains(&RegistryPackageVersion {
                        name: pkg.clone(),
                        version: v.clone(),
                        artifact: Artifact::Source,
                    })
                })
            })
            .collect();
        match blocked.as_slice() {
            [] => None,
            [(v, reason)] => Some(format!(
                "{} {} is blocked by the repository ({}).",
                pkg, v, reason
            )),
            more => Some(format!(
                "These versions of {} are blocked by the repository: {}.",
                pkg,
                describe_blocked(more)
            )),
        }
    }

    /// Record the `OS_type` of `pkg` `version`.
    pub fn set_os_type(&self, pkg: &RPackageName, version: &RPackageVersion, os_type: String) {
        self.os_type
            .borrow_mut()
            .insert((pkg.clone(), version.clone()), os_type);
    }

    /// The `OS_type` of `pkg` `version`, when it has one.
    pub fn os_type(&self, pkg: &RPackageName, version: &RPackageVersion) -> Option<String> {
        self.os_type
            .borrow()
            .get(&(pkg.clone(), version.clone()))
            .cloned()
    }

    pub fn add_package_version(
        &self,
        pkg: RPackageName,
        ver: RegistryPackageVersion,
        deps: HashMap<RPackageName, RPackageVersionRanges, rustc_hash::FxBuildHasher>,
    ) {
        if self.versions.borrow().contains_key(&pkg) {
            self.versions
                .borrow_mut()
                .get_mut(&pkg)
                .unwrap()
                .push(ver.clone());
        } else {
            self.versions
                .borrow_mut()
                .insert(pkg.clone(), vec![ver.clone()]);
        }
        // Once a package has any explicit version it is considered resolved, so
        // the lazy loader is not consulted for it (this protects injected
        // packages like R, the base packages and `_project`).
        self.loaded.borrow_mut().insert(pkg.clone());
        // TODO: PACKAGES has multiple copies of the same version for Recommended packages,
        // but that does not matter for now, they should have the same dependencies.
        if !self.deps.borrow().contains_key(&(pkg.clone(), ver.clone())) {
            self.deps.borrow_mut().insert((pkg, ver), deps);
        }
    }

    /// Ensure a package's versions are available, loading them from the lazy
    /// loader on first access. A package with no versions (unknown) is still
    /// marked loaded so it is not queried again.
    ///
    /// Every version gets a source artifact, plus one candidate per binary build
    /// the target has. Binary builds of versions the source metadata does not
    /// know are skipped: without dependencies there is nothing to install.
    fn ensure_loaded(&self, pkg: &RPackageName) {
        if self.loaded.borrow().contains(pkg) {
            return;
        }
        if let Some(loader) = &self.loader {
            match loader.load_versions(pkg) {
                Ok(packages) => {
                    let artifacts = self.load_artifacts(pkg);
                    for package in packages {
                        let ranges =
                            rpackage_version_ranges_from_constraints(&package.dependencies, false);
                        // The `LinkingTo:` names, needed for both artifact
                        // kinds: a binary's provenance is checked against them,
                        // and a source build's has to be assembled from them.
                        let lt_names: Vec<RPackageName> = package
                            .dependencies
                            .dependencies
                            .iter()
                            .filter(|d| d.types.contains(&RDepType::LinkingTo))
                            .filter(|d| !is_base_package(&d.name))
                            .map(|d| d.name.clone())
                            .collect();
                        let src = RegistryPackageVersion {
                            name: pkg.clone(),
                            version: package.version.clone(),
                            artifact: Artifact::Source,
                        };
                        // The binary indices are keyed by version only, so
                        // a version from a CRAN-like repository must not take
                        // the source URL or hash of the same version in P3M.
                        let cranlike = package.repository.as_ref().is_some_and(|r| r.is_cranlike());
                        // The index's source URL, else the source metadata's own
                        // `DownloadURL`, both snapshot-pinned.
                        let index_url = artifacts
                            .source_urls
                            .get(&package.version)
                            .filter(|_| !cranlike);
                        if let Some(url) = index_url.or(package.download_url.as_ref()) {
                            self.urls
                                .borrow_mut()
                                .insert((pkg.clone(), src.clone()), url.clone());
                        }
                        if let Some(repo) = &package.repository {
                            self.repositories
                                .borrow_mut()
                                .insert((pkg.clone(), src.clone()), repo.clone());
                        }
                        if !is_cran_source(package.ppm_source.as_deref()) {
                            self.non_cran_sources
                                .borrow_mut()
                                .insert((pkg.clone(), package.version.clone()));
                        }
                        // The index's source row is authoritative when we have
                        // one; the source metadata's own `Id` is the
                        // fallback, and the only thing available for a
                        // source-only solve, where no index is loaded at all.
                        if let Some(sha) = artifacts
                            .source_sha256
                            .get(&package.version)
                            .filter(|_| !cranlike)
                            .cloned()
                            .or_else(|| package.sha256sum.clone())
                        {
                            self.sha256
                                .borrow_mut()
                                .insert((pkg.clone(), src.clone()), sha);
                        }
                        if let Some(built) = package.built.as_ref().filter(|_| cranlike) {
                            self.built
                                .borrow_mut()
                                .insert((pkg.clone(), src.clone()), built.timestamp.clone());
                        }
                        if !lt_names.is_empty() {
                            self.linkingto_names
                                .borrow_mut()
                                .insert((pkg.clone(), src.clone()), lt_names.clone());
                        }
                        if let Some(sysreqs) = &package.system_requirements {
                            self.set_system_requirements(pkg, &package.version, sysreqs.clone());
                        }
                        if let Some(os_type) = &package.os_type {
                            self.set_os_type(pkg, &package.version, os_type.clone());
                        }
                        if let Some(policy) = package.policy.as_ref().filter(|p| p.is_vulnerable())
                        {
                            self.vulnerabilities.borrow_mut().insert(
                                (pkg.clone(), package.version.clone()),
                                policy.vulnerabilities.clone(),
                            );
                        }
                        self.add_package_version(pkg.clone(), src, ranges.clone());
                        for bin in artifacts.binaries.iter().filter(|b| {
                            b.version == package.version
                                && (b.repository.is_none()
                                    || package.repository.is_none()
                                    || b.repository == package.repository)
                        }) {
                            match binary_artifact_deps(&ranges, bin) {
                                Some(deps) => {
                                    let v = RegistryPackageVersion {
                                        name: pkg.clone(),
                                        version: package.version.clone(),
                                        artifact: Artifact::Binary(bin.row),
                                    };
                                    self.urls
                                        .borrow_mut()
                                        .insert((pkg.clone(), v.clone()), bin.url.clone());
                                    // A binary of a CRAN-like repository has no hash.
                                    if !bin.sha256.is_empty() {
                                        self.sha256
                                            .borrow_mut()
                                            .insert((pkg.clone(), v.clone()), bin.sha256.clone());
                                    }
                                    if let Some(repo) = &package.repository {
                                        self.repositories
                                            .borrow_mut()
                                            .insert((pkg.clone(), v.clone()), repo.clone());
                                    }
                                    if let Some(built) = &bin.built {
                                        self.built
                                            .borrow_mut()
                                            .insert((pkg.clone(), v.clone()), built.clone());
                                    }
                                    if !bin.linkingto.is_empty() {
                                        let prov: Vec<(String, String, String)> = bin
                                            .linkingto
                                            .iter()
                                            .map(|(n, ver, sha)| {
                                                (n.clone(), ver.to_string(), sha.clone())
                                            })
                                            .collect();
                                        self.linkingto
                                            .borrow_mut()
                                            .insert((pkg.clone(), v.clone()), prov);
                                    }
                                    if !lt_names.is_empty() {
                                        self.linkingto_names
                                            .borrow_mut()
                                            .insert((pkg.clone(), v.clone()), lt_names.clone());
                                    }
                                    self.add_package_version(pkg.clone(), v, deps);
                                }
                                None => {
                                    debug!(
                                        "Not offering binary {} {} (row {}): its LinkingTo \
                                        versions cannot be satisfied",
                                        pkg, bin.version, bin.row
                                    );
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    OUTPUT.warn(&format!(
                        "Failed to load versions for package '{}': {}",
                        pkg, e
                    ));
                }
            }
        }
        // Mark loaded even when the loader found nothing, so a genuinely unknown
        // package is reported as such instead of being queried repeatedly.
        self.loaded.borrow_mut().insert(pkg.clone());
    }

    /// Warm the binary loader's cache for everything the solve is likely to
    /// visit, before solving starts.
    ///
    /// [`RPackageRegistry::ensure_loaded`] fetches one package's binary index at
    /// a time, exactly when pubgrub first looks at that package, so on a cold
    /// cache the solve stops for a network round trip at every package it
    /// discovers. The packages are predictable, though: they are the transitive
    /// closure of the project's dependencies, which the *source* metadata
    /// already describes and which is local. So we walk that closure first and
    /// hand the whole list to the loader, which can fetch it in parallel.
    ///
    /// The closure is taken over the newest version of each package, which is
    /// what a solve visits when nothing forces it to backtrack. That makes this
    /// an approximation in both directions — a backtracking solve reaches
    /// versions with dependencies the newest one does not have, and a solve that
    /// picks an old version never looks at some of what we fetched. Neither
    /// matters: `ensure_loaded` still loads whatever was missed, and a package
    /// fetched needlessly only costs one request.
    pub fn prefetch_binaries(&self, roots: &[RPackageName]) {
        let (binaries, loader) = match (&self.binaries, &self.loader) {
            (Some(binaries), Some(loader)) => (binaries, loader),
            // Source-only solve, or nothing to walk the closure with.
            _ => return,
        };

        let mut seen: HashSet<RPackageName> = HashSet::new();
        let mut queue: VecDeque<RPackageName> = VecDeque::new();
        let mut closure: Vec<RPackageName> = vec![];
        for root in roots {
            if !is_base_package(root) && seen.insert(root.clone()) {
                queue.push_back(root.clone());
            }
        }

        while let Some(pkg) = queue.pop_front() {
            closure.push(pkg.clone());
            let versions = match loader.load_versions(&pkg) {
                Ok(versions) => versions,
                Err(e) => {
                    // Hidden: `ensure_loaded` loads this package again and warns
                    // if the solve reaches it.
                    debug!("Failed to load versions for package '{}': {}", pkg, e);
                    continue;
                }
            };
            let newest = match versions.iter().max_by(|a, b| a.version.cmp(&b.version)) {
                Some(newest) => newest,
                None => continue,
            };
            for dep in newest.dependencies.dependencies.iter() {
                // Soft dependencies are not installed, so the solver never
                // visits them — see `rpackage_version_ranges_from_constraints`.
                if dep.types.iter().all(|t| DEP_TYPES_SOFT.contains(t)) {
                    continue;
                }
                if is_base_package(&dep.name) {
                    continue;
                }
                if seen.insert(dep.name.clone()) {
                    queue.push_back(dep.name.clone());
                }
            }
        }

        binaries.prefetch(&closure);
    }

    /// The binary builds of a package, or nothing if this is a source-only solve
    /// or the index could not be read. A missing index is not fatal: we just
    /// install from source.
    fn load_artifacts(&self, pkg: &RPackageName) -> PackageArtifacts {
        match &self.binaries {
            None => PackageArtifacts::default(),
            Some(binaries) => match binaries.load_artifacts(pkg) {
                Ok(artifacts) => artifacts,
                Err(e) => {
                    OUTPUT.warn(&format!(
                        "Failed to load binary artifacts for '{}': {}",
                        pkg, e
                    ));
                    PackageArtifacts::default()
                }
            },
        }
    }

    pub fn get_dependency_summary(
        &self,
        package: &RPackageName,
        version: &RegistryPackageVersion,
    ) -> Result<Vec<String>, Box<dyn Error>> {
        let key = (package.clone(), version.clone());
        match self.deps.borrow().get(&key) {
            Some(res) => Ok(res.keys().cloned().collect()),
            None => bail!("This should not happen"),
        }
    }
}

#[derive(Debug)]
pub enum ProviderError {
    UnknownPackage,
    // TODO: distinguish between unknown package and unknown version
    // UnknownVersion,
}

impl std::fmt::Display for ProviderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}", self)
    }
}

impl std::error::Error for ProviderError {}

/// A solution found by pubgrub for an [`RPackageRegistry`].
pub type RegistrySolution = SelectedDependencies<RPackageName, RegistryPackageVersion>;

impl DependencyProvider for RPackageRegistry {
    type P = RPackageName;
    type V = RegistryPackageVersion;
    type VS = RPackageVersionRanges;
    type Priority = Reverse<usize>; // pick fewer versions first
    type M = String; // we won’t use custom messages
    type Err = ProviderError;

    fn prioritize(
        &self,
        package: &Self::P,
        range: &Self::VS,
        _stats: &PackageResolutionStatistics,
    ) -> Self::Priority {
        self.ensure_loaded(package);
        let range = self.effective_range(package, range);
        let count = self
            .versions
            .borrow()
            .get(package)
            .map(|vs| vs.iter().filter(|v| range.contains(v)).count())
            .unwrap_or(0);
        Reverse(count)
    }

    fn choose_version(
        &self,
        package: &Self::P,
        range: &Self::VS,
    ) -> Result<Option<Self::V>, Self::Err> {
        // Load the package's versions on demand; an unknown package (none found)
        // cannot be resolved.
        self.ensure_loaded(package);
        let versions = self.versions.borrow();
        let vlist = match versions.get(package) {
            Some(vlist) => vlist,
            None => return Err(ProviderError::UnknownPackage),
        };
        let range = self.effective_range(package, range);
        let in_range: Vec<&RegistryPackageVersion> =
            vlist.iter().filter(|v| range.contains(v)).collect();

        // The preferred version, if it is still allowed, best artifact first.
        // If it is not, the closest allowed version: the smallest newer one,
        // or else the largest older one. E.g. a new platform that has no
        // build of the version the rest of the lock pins.
        if let Some(preferred) = self.preferred.get(package) {
            if let Some(best) = in_range
                .iter()
                .copied()
                .filter(|v| &v.version == preferred)
                .max()
            {
                return Ok(Some(best.clone()));
            }
            // An override, e.g. `--upgrade-package a@>=2.0.0`, asks for the
            // newest version it allows instead.
            let nearest = if self.overrides.contains_key(package) {
                None
            } else {
                self.nearest_version(&in_range, preferred)
            };
            if let Some(nearest) = nearest {
                debug!(
                    "Choosing {} {}, the closest version to the preferred {}",
                    package, nearest, preferred
                );
                return Ok(Some(nearest.clone()));
            }
        }

        // Choice without a binary preference.
        let latest = match in_range.iter().copied().max() {
            Some(latest) => latest,
            None => return Ok(None),
        };
        let lookback = match self.prefer_binary {
            None => return Ok(Some(latest.clone())),
            Some(lookback) => lookback,
        };

        // Only the `lookback` newest versions may win on having a binary.
        let mut vs: Vec<&RPackageVersion> = in_range.iter().map(|v| &v.version).collect();
        vs.sort_unstable();
        vs.dedup();
        let floor = vs[vs.len().saturating_sub(lookback.max(1))];

        let eligible = |v: &RegistryPackageVersion| v.artifact.is_binary() && &v.version >= floor;
        let best = in_range
            .iter()
            .copied()
            // A tie on eligibility falls back to the normal ordering, so this
            // picks the newest eligible binary, or else exactly `latest`.
            .max_by(|a, b| eligible(a).cmp(&eligible(b)).then_with(|| a.cmp(b)))
            .unwrap_or(latest);

        if best.version < latest.version {
            debug!(
                "Choosing {} {} over {}: it has a binary package",
                package, best, latest.version
            );
            self.held_back
                .borrow_mut()
                .insert((package.clone(), best.clone()), latest.version.clone());
        }
        Ok(Some(best.clone()))
    }

    fn get_dependencies(
        &self,
        package: &Self::P,
        version: &Self::V,
    ) -> Result<Dependencies<Self::P, Self::VS, Self::M>, Self::Err> {
        // Look up the version's dependencies, loading the package on demand. A
        // still-missing entry means the package/version is unknown.
        self.ensure_loaded(package);
        let key = (package.clone(), version.clone());
        match self.deps.borrow().get(&key) {
            Some(deps) => Ok(Dependencies::Available(
                deps.iter().map(|(p, vs)| (p.clone(), vs.clone())).collect(),
            )),
            None => Err(ProviderError::UnknownPackage),
        }
    }
}

/// Turn a solver failure into the explanation we show the user.
///
/// `PubGrubError::NoSolution`'s own `Display` is the fixed string "There is no
/// solution": the whole explanation is in the derivation tree it carries, and
/// rendering that tree is what this does. The other variants carry a message
/// already.
///
/// The report says which requirement failed, but not that the reason is that
/// no version of the package matches it, e.g. a `dplyr = "0.13.0"` that is
/// really `>= 0.13.0, < 0.14.0`, when there is no 0.13.x. So for every
/// requirement in the tree that no version of the package satisfies, a hint
/// after the report names the nearest versions that do exist.
pub fn format_solver_error(err: PubGrubError<RPackageRegistry>, reg: &RPackageRegistry) -> String {
    let mut tree = match err {
        PubGrubError::NoSolution(tree) => tree,
        // `choose_version` fails only for a package with no versions at all.
        PubGrubError::ErrorChoosingVersion {
            package,
            source: ProviderError::UnknownPackage,
        } => {
            if let Some(hint) = reg.os_type_hint(&package) {
                return format!("  {}", hint);
            }
            if let Some(hint) = reg.blocked_hint(&package, None) {
                return format!("  {}", hint);
            }
            if let Some(repo) = reg.pinned.get(&package) {
                return format!(
                    "  Package {} is not available in {}, the repository it is pinned to.",
                    package, repo
                );
            }
            if let Some(repos) = &reg.repos_description {
                return format!("  Package {} is not available in {}.", package, repos);
            }
            return match reg.bioc_version() {
                Some(bioc) => format!(
                    "  Package {} is not available on CRAN or Bioconductor {}.",
                    package, bioc
                ),
                None => format!(
                    "  Package {} is not available in the configured repositories.",
                    package
                ),
            };
        }
        other => return other.to_string(),
    };

    let mut requirements = Vec::new();
    collect_requirements(&tree, &mut requirements);
    let mut hinted: HashSet<&RPackageName> = HashSet::new();
    let mut hints: Vec<String> = Vec::new();
    for (pkg, range) in requirements {
        if is_base_package(pkg) || reg.is_local(pkg) || hinted.contains(pkg) {
            continue;
        }
        if let Some(hint) = reg.os_type_hint(pkg) {
            hinted.insert(pkg);
            hints.push(hint);
            continue;
        }
        if let Some(hint) = reg.blocked_hint(pkg, Some(range)) {
            hinted.insert(pkg);
            hints.push(hint);
        }
        let Some((below, above)) = reg.nearest_versions(pkg, range) else {
            continue;
        };
        hinted.insert(pkg);
        hints.push(format!("No version of {} matches {}.", pkg, range));
        let nearest: Vec<String> = [(below, "below"), (above, "above")]
            .into_iter()
            .filter_map(|(v, side)| v.map(|v| format!("{} ({})", v, side)))
            .collect();
        if !nearest.is_empty() {
            hints.push(format!(
                "Nearest available versions: {}.",
                nearest.join(", ")
            ));
        }
    }

    // The registry is not offline — it loads every known version of a package
    // from the local package database — so a "no versions" node really means
    // there is no such version, and merging those nodes into the constraint they
    // conflict with makes the report much shorter.
    tree.collapse_no_versions();
    let report = DefaultStringReporter::report(&tree);

    // The root packages are ours, not the user's; they should not show up in
    // output. Workspace members do: they are the user's own packages, and
    // which member wants what is the point of the report.
    // A one-off install has no project, so its root reads as the user's
    // request: "you requested a >=1.0", and the conclusion that the root is
    // forbidden as "the requested packages cannot be installed".
    let request = format!("{} 1.0.0", REQUEST_ROOT_PKG);
    let report = report
        .replace(&format!("{} depends on ", request), "you requested ")
        .replace(
            &format!("{} is forbidden", request),
            "the requested packages cannot be installed",
        )
        .replace(&request, "your request")
        .replace(REQUEST_ROOT_PKG, "your request")
        .replace(&format!("{} 1.0.0", PROJECT_ROOT_PKG), "this project")
        .replace(PROJECT_ROOT_PKG, "this project")
        .replace(&format!("{} 1.0.0", WORKSPACE_ROOT_PKG), "this workspace")
        .replace(WORKSPACE_ROOT_PKG, "this workspace");

    report
        .lines()
        .map(String::from)
        .chain(hints)
        .map(|line| format!("  {}", line))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Every `(package, range)` requirement in a derivation tree, i.e. the ranges
/// the dependencies ask for. Not the ranges of the `NoVersions` nodes: pubgrub
/// also derives those itself, e.g. "a, but not 1.0.0" once it ruled out
/// a 1.0.0, and no version of `a` matching that range is not news to anybody.
fn collect_requirements<'a, M: Eq + Clone + fmt::Debug + fmt::Display>(
    tree: &'a DerivationTree<RPackageName, RPackageVersionRanges, M>,
    out: &mut Vec<(&'a RPackageName, &'a RPackageVersionRanges)>,
) {
    match tree {
        DerivationTree::External(External::FromDependencyOf(_, _, pkg, range)) => {
            out.push((pkg, range))
        }
        DerivationTree::External(_) => {}
        DerivationTree::Derived(derived) => {
            collect_requirements(&derived.cause1, out);
            collect_requirements(&derived.cause2, out);
        }
    }
}

/// The blocked versions `blocked`, in order, with their reasons. The
/// versions with the same reason are listed together, and a long run of
/// them is shortened to its first and last version.
fn describe_blocked(blocked: &[(RPackageVersion, String)]) -> String {
    let mut groups: Vec<(&str, Vec<&RPackageVersion>)> = vec![];
    for (v, reason) in blocked {
        match groups.last_mut() {
            Some((r, vs)) if *r == reason.as_str() => vs.push(v),
            _ => groups.push((reason.as_str(), vec![v])),
        }
    }
    groups
        .iter()
        .map(|(reason, vs)| {
            let versions = match vs.as_slice() {
                [first, .., last] if vs.len() > 5 => {
                    format!("{} to {}, {} versions", first, last, vs.len())
                }
                _ => vs
                    .iter()
                    .map(|v| v.to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
            };
            format!("{} ({})", versions, reason)
        })
        .collect::<Vec<_>>()
        .join("; ")
}

#[cfg(test)]
mod tests {
    #[test]
    fn describe_blocked_groups_reasons() {
        let v = |s: &str| RPackageVersion::from_str(s).unwrap();
        let rule = "blocklist rule 1".to_string();
        let blocked = vec![
            (v("1.0"), rule.clone()),
            (v("1.1"), rule.clone()),
            (v("2.0"), "too new".to_string()),
        ];
        assert_eq!(
            describe_blocked(&blocked),
            "1.0, 1.1 (blocklist rule 1); 2.0 (too new)"
        );
        let many: Vec<_> = (0..7)
            .map(|i| (v(&format!("1.{}", i)), rule.clone()))
            .collect();
        assert_eq!(
            describe_blocked(&many),
            "1.0 to 1.6, 7 versions (blocklist rule 1)"
        );
    }

    use super::*;
    use std::sync::{Arc, Mutex};

    fn version(v: &str) -> RPackageVersion {
        RPackageVersion::from_str(v).unwrap()
    }

    fn source(name: &str, v: &str) -> RegistryPackageVersion {
        RegistryPackageVersion {
            name: name.to_string(),
            version: version(v),
            artifact: Artifact::Source,
        }
    }

    fn binary(name: &str, v: &str, row: u32) -> RegistryPackageVersion {
        RegistryPackageVersion {
            name: name.to_string(),
            version: version(v),
            artifact: Artifact::Binary(row),
        }
    }

    /// `Imports:`-style dependency string, which is what the DB gives us.
    fn imports(deps: &str) -> PackageDependencies {
        PackageDependencies::from_str(deps, "Imports").unwrap()
    }

    fn ranges(
        deps: &str,
    ) -> HashMap<RPackageName, RPackageVersionRanges, rustc_hash::FxBuildHasher> {
        rpackage_version_ranges_from_constraints(&imports(deps), false)
    }

    #[test]
    fn artifacts_sort_below_the_next_version() {
        assert!(source("a", "1.0.0") < binary("a", "1.0.0", 0));
        assert!(binary("a", "1.0.0", 0) < binary("a", "1.0.0", 1));
        // The version is the significant key: no artifact of 1.0.0 reaches 1.0.1.
        assert!(binary("a", "1.0.0", u32::MAX) < source("a", "1.0.1"));
    }

    #[test]
    fn version_constraints_cover_every_artifact() {
        // `>= 1.0.0` and `<= 1.0.0` must admit both artifacts of 1.0.0, and
        // `> 1.0.0` / `< 1.0.0` must admit neither.
        for (spec, source_in, binary_in) in [
            ("p (>= 1.0.0)", true, true),
            ("p (<= 1.0.0)", true, true),
            ("p (== 1.0.0)", true, true),
            ("p (> 1.0.0)", false, false),
            ("p (< 1.0.0)", false, false),
        ] {
            let vs = &ranges(spec)["p"];
            assert_eq!(
                vs.contains(&source("p", "1.0.0")),
                source_in,
                "source artifact, {}",
                spec
            );
            assert_eq!(
                vs.contains(&binary("p", "1.0.0", 7)),
                binary_in,
                "binary artifact, {}",
                spec
            );
        }
    }

    #[test]
    fn strict_bounds_still_admit_the_neighbouring_versions() {
        let vs = &ranges("p (> 1.0.0)")["p"];
        assert!(vs.contains(&source("p", "1.0.1")));
        assert!(!vs.contains(&binary("p", "0.9.9", 3)));

        let vs = &ranges("p (< 1.0.0)")["p"];
        assert!(vs.contains(&binary("p", "0.9.9", 3)));
        assert!(!vs.contains(&source("p", "1.0.1")));
    }

    #[test]
    fn equality_admits_nothing_else() {
        let vs = &ranges("p (== 1.0.0)")["p"];
        assert!(!vs.contains(&source("p", "0.9.9")));
        assert!(!vs.contains(&source("p", "1.0.1")));
        assert!(!vs.contains(&source("p", "1.0.0.1")));
    }

    // ---------------------------------------------------------------------
    // Mirrors

    /// One version of `a` from CRAN's feed, at a P3M snapshot URL.
    struct FeedSource;

    impl PackageVersionLoader for FeedSource {
        fn load_versions(&self, package: &str) -> Result<Vec<crate::dcf::Package>, Box<dyn Error>> {
            if package != "a" {
                return Ok(vec![]);
            }
            let mut pkg =
                crate::dcf::Package::from_crandb("a".to_string(), version("1.0.0"), vec![]);
            pkg.download_url =
                Some("https://p3m.dev/cran/2026-01-01/src/contrib/a_1.0.0.tar.gz".to_string());
            pkg.sha256sum = Some("sha-a".to_string());
            pkg.repository = Some(RepoId::Cran);
            Ok(vec![pkg])
        }
    }

    /// A binary of `a` from CRAN's feed.
    struct FeedBinaries;

    impl BinaryIndexLoader for FeedBinaries {
        fn load_artifacts(&self, package: &str) -> Result<PackageArtifacts, Box<dyn Error>> {
            let binaries = if package == "a" {
                vec![BinaryArtifact {
                    version: version("1.0.0"),
                    row: 1,
                    url: "https://p3m.dev/cran/bin/a_1.0.0.tgz".to_string(),
                    sha256: "sha-a-bin".to_string(),
                    linkingto: vec![],
                    repository: Some(RepoId::Cran),
                    built: None,
                }]
            } else {
                vec![]
            };
            Ok(PackageArtifacts {
                binaries,
                source_urls: HashMap::new(),
                source_sha256: HashMap::new(),
            })
        }

        fn target_name(&self) -> String {
            "stub".to_string()
        }
    }

    fn lock_sources(binaries: Option<Box<dyn BinaryIndexLoader>>) -> Vec<String> {
        let reg = RPackageRegistry::with_loaders(Box::new(FeedSource), binaries).with_mirrors(
            HashMap::from([(RepoId::Cran, "https://cran.acme.com".to_string())]),
        );
        reg.add_package_version(
            "_project".to_string(),
            RegistryPackageVersion::new("_project", "1.0.0").unwrap(),
            ranges("a"),
        );
        let solution = resolve(
            &reg,
            "_project".to_string(),
            RegistryPackageVersion::new("_project", "1.0.0").unwrap(),
        )
        .unwrap();
        let target = crate::rproj::RprojLockTarget::from_solution(&reg, &solution);
        target
            .packages
            .iter()
            .find(|p| p.package == "a")
            .unwrap()
            .sources
            .clone()
    }

    #[test]
    fn source_packages_come_from_the_mirror_first() {
        assert_eq!(
            lock_sources(None),
            vec![
                "https://cran.acme.com/src/contrib/a_1.0.0.tar.gz",
                "https://cran.acme.com/src/contrib/Archive/a/a_1.0.0.tar.gz",
                "https://p3m.dev/cran/2026-01-01/src/contrib/a_1.0.0.tar.gz",
            ]
        );
    }

    #[test]
    fn binary_packages_come_from_the_feed() {
        assert_eq!(
            lock_sources(Some(Box::new(FeedBinaries))),
            vec!["https://p3m.dev/cran/bin/a_1.0.0.tgz"]
        );
    }

    // ---------------------------------------------------------------------
    // Solving with binaries

    struct StubSource {
        packages: Vec<(&'static str, &'static str, &'static str)>,
    }

    impl PackageVersionLoader for StubSource {
        fn load_versions(&self, package: &str) -> Result<Vec<crate::dcf::Package>, Box<dyn Error>> {
            Ok(self
                .packages
                .iter()
                .filter(|(name, _, _)| *name == package)
                .map(|(name, v, deps)| {
                    crate::dcf::Package::from_crandb(
                        name.to_string(),
                        version(v),
                        stub_deps(deps).dependencies,
                    )
                })
                .collect())
        }
    }

    /// Dependencies of a stub package: `Imports`, plus whatever follows a `|`
    /// as `Suggests`, e.g. `"b (>= 1.0.0) | c"`.
    fn stub_deps(spec: &str) -> PackageDependencies {
        match spec.split_once('|') {
            None => imports(spec),
            Some((hard, soft)) => {
                let mut deps = imports(hard);
                deps.append(&mut PackageDependencies::from_str(soft, "Suggests").unwrap());
                deps
            }
        }
    }

    #[derive(Default)]
    struct StubBinaries {
        /// package, version, row, `LinkingTo` pins as `pkg=version` pairs.
        builds: Vec<(&'static str, &'static str, u32, &'static str)>,
        /// What `prefetch` was called with, for the tests that check it.
        prefetched: Arc<Mutex<Vec<String>>>,
    }

    impl BinaryIndexLoader for StubBinaries {
        fn load_artifacts(&self, package: &str) -> Result<PackageArtifacts, Box<dyn Error>> {
            let binaries = self
                .builds
                .iter()
                .filter(|(name, _, _, _)| *name == package)
                .map(|(name, v, row, pins)| BinaryArtifact {
                    version: version(v),
                    row: *row,
                    url: format!("https://example.com/bin/{}_{}.bin", name, v),
                    sha256: format!("sha-{}-{}", name, v),
                    linkingto: pins
                        .split(',')
                        .filter(|p| !p.is_empty())
                        .map(|p| {
                            let (pkg, pin) = p.split_once('=').unwrap();
                            (
                                pkg.to_string(),
                                version(pin),
                                format!("sha-{}-{}", pkg, pin),
                            )
                        })
                        .collect(),
                    repository: None,
                    built: None,
                })
                .collect();
            Ok(PackageArtifacts {
                binaries,
                source_urls: HashMap::new(),
                source_sha256: HashMap::new(),
            })
        }

        fn target_name(&self) -> String {
            "testos-x86_64".to_string()
        }

        fn prefetch(&self, packages: &[String]) {
            self.prefetched.lock().unwrap().extend_from_slice(packages);
        }
    }

    /// Solve `deps` against the stubs, returning the solution keyed by package.
    fn solve(
        source: StubSource,
        binaries: Option<StubBinaries>,
        deps: &str,
    ) -> (
        RPackageRegistry,
        HashMap<String, RegistryPackageVersion, rustc_hash::FxBuildHasher>,
    ) {
        solve_preferring_binaries(source, binaries, deps, None)
    }

    /// [`solve`], with `--prefer-binary=lookback`.
    fn solve_preferring_binaries(
        source: StubSource,
        binaries: Option<StubBinaries>,
        deps: &str,
        lookback: Option<usize>,
    ) -> (
        RPackageRegistry,
        HashMap<String, RegistryPackageVersion, rustc_hash::FxBuildHasher>,
    ) {
        let binaries = binaries.map(|b| Box::new(b) as Box<dyn BinaryIndexLoader>);
        let reg =
            RPackageRegistry::with_loaders(Box::new(source), binaries).prefer_binary(lookback);
        reg.add_package_version(
            "_project".to_string(),
            RegistryPackageVersion::new("_project", "1.0.0").unwrap(),
            ranges(deps),
        );
        let solution = resolve(
            &reg,
            "_project".to_string(),
            RegistryPackageVersion::new("_project", "1.0.0").unwrap(),
        )
        .unwrap()
        .into_iter()
        .collect();
        (reg, solution)
    }

    #[test]
    fn a_failed_solve_is_explained() {
        let source = StubSource {
            packages: vec![("a", "1.0.0", "b (>= 2.0.0)"), ("b", "1.0.0", "")],
        };
        let reg = RPackageRegistry::with_loaders(Box::new(source), None);
        reg.add_package_version(
            "_project".to_string(),
            RegistryPackageVersion::new("_project", "1.0.0").unwrap(),
            ranges("a"),
        );
        let err = resolve(
            &reg,
            "_project".to_string(),
            RegistryPackageVersion::new("_project", "1.0.0").unwrap(),
        )
        .unwrap_err();

        let msg = format_solver_error(err, &reg);
        // Not pubgrub's own `Display`, which is only "There is no solution".
        assert!(msg.contains("b >=2.0.0"), "{}", msg);
        assert!(msg.contains("this project"), "{}", msg);
        assert!(!msg.contains("_project"), "{}", msg);
        assert!(msg.lines().all(|l| l.starts_with("  ")), "{}", msg);
        // No b version is >= 2.0.0, so the nearest one is named.
        assert!(msg.contains("No version of b matches >=2.0.0."), "{}", msg);
        assert!(
            msg.contains("Nearest available versions: 1.0.0 (below)."),
            "{}",
            msg
        );
    }

    /// https://github.com/r-lib/rig/issues/453: `0.3-3` satisfies `>= 0.3.3`.
    #[test]
    fn a_dash_version_satisfies_a_dot_constraint() {
        let source = StubSource {
            packages: vec![
                ("rphylopic", "1.7.0", "grImport2 (>= 0.3.3)"),
                ("grImport2", "0.3-3", ""),
            ],
        };
        let (_reg, solution) = solve(source, None, "rphylopic");
        assert_eq!(solution["grImport2"].version.to_string(), "0.3-3");
    }

    #[test]
    fn a_failed_request_is_not_called_a_project() {
        let source = StubSource {
            packages: vec![("a", "1.0.0", "R (>= 4.1.0)")],
        };
        let reg = RPackageRegistry::with_loaders(Box::new(source), None);
        reg.add_package_version(
            "R".to_string(),
            RegistryPackageVersion::new("R", "4.0.5").unwrap(),
            ranges(""),
        );
        let root = RegistryPackageVersion::new(REQUEST_ROOT_PKG, "1.0.0").unwrap();
        reg.add_package_version(REQUEST_ROOT_PKG.to_string(), root.clone(), ranges("a"));
        let err = resolve(&reg, REQUEST_ROOT_PKG.to_string(), root).unwrap_err();

        let msg = format_solver_error(err, &reg);
        assert!(msg.contains("you requested a"), "{}", msg);
        assert!(
            msg.contains("the requested packages cannot be installed"),
            "{}",
            msg
        );
        assert!(!msg.contains("project"), "{}", msg);
        assert!(!msg.contains(REQUEST_ROOT_PKG), "{}", msg);
    }

    /// The solver error for a project that depends on `deps`, which are
    /// version ranges keyed by package name.
    fn solve_error(
        source: StubSource,
        deps: HashMap<RPackageName, RPackageVersionRanges, rustc_hash::FxBuildHasher>,
    ) -> String {
        let reg = RPackageRegistry::with_loaders(Box::new(source), None);
        reg.add_package_version(
            "_project".to_string(),
            RegistryPackageVersion::new("_project", "1.0.0").unwrap(),
            deps,
        );
        let err = resolve(
            &reg,
            "_project".to_string(),
            RegistryPackageVersion::new("_project", "1.0.0").unwrap(),
        )
        .unwrap_err();
        format_solver_error(err, &reg)
    }

    #[test]
    fn a_range_with_no_versions_names_the_nearest_ones() {
        // `^0.13.0`, i.e. `>= 0.13.0, < 0.14.0`, with no 0.13.x.
        let range = Range::higher_than(RegistryPackageVersion::bound(
            "a",
            &version("0.13.0"),
            Artifact::LowerBound,
        ))
        .intersection(&Range::strictly_lower_than(RegistryPackageVersion::bound(
            "a",
            &version("0.14.0"),
            Artifact::LowerBound,
        )));
        let mut deps = HashMap::with_hasher(rustc_hash::FxBuildHasher);
        deps.insert("a".to_string(), range);
        let msg = solve_error(
            StubSource {
                packages: vec![
                    ("a", "0.8.0", ""),
                    ("a", "0.8.5", ""),
                    ("a", "1.0.0", ""),
                    ("a", "1.1.0", ""),
                ],
            },
            deps,
        );
        assert!(
            msg.contains("No version of a matches >=0.13.0, <0.14.0."),
            "{}",
            msg
        );
        assert!(
            msg.contains("Nearest available versions: 0.8.5 (below), 1.0.0 (above)."),
            "{}",
            msg
        );
    }

    #[test]
    fn an_unknown_package_names_the_bioc_release() {
        let reg = RPackageRegistry::with_loaders(Box::new(StubSource { packages: vec![] }), None)
            .with_bioc_version(Some("3.23".to_string()));
        let root = RegistryPackageVersion::new("_project", "1.0.0").unwrap();
        reg.add_package_version("_project".to_string(), root.clone(), ranges("nope"));
        let err = resolve(&reg, "_project".to_string(), root).unwrap_err();
        let msg = format_solver_error(err, &reg);
        assert!(
            msg.contains("Package nope is not available on CRAN or Bioconductor 3.23."),
            "{}",
            msg
        );
    }

    /// A loader with no versions of `RDesk`, because it only works on
    /// Windows.
    struct WindowsOnlySource;

    impl PackageVersionLoader for WindowsOnlySource {
        fn load_versions(
            &self,
            _package: &str,
        ) -> Result<Vec<crate::dcf::Package>, Box<dyn Error>> {
            Ok(vec![])
        }

        fn os_type_hidden(&self, package: &str) -> Option<String> {
            (package == "RDesk").then(|| "windows".to_string())
        }
    }

    #[test]
    fn a_package_of_another_os_names_its_os_type() {
        let reg = RPackageRegistry::with_loaders(Box::new(WindowsOnlySource), None)
            .with_repo_description(Some("CRAN".to_string()), HashMap::new());
        let root = RegistryPackageVersion::new("_project", "1.0.0").unwrap();
        reg.add_package_version("_project".to_string(), root.clone(), ranges("RDesk"));
        let err = resolve(&reg, "_project".to_string(), root).unwrap_err();
        let msg = format_solver_error(err, &reg);
        assert_eq!(
            msg,
            "  Package RDesk only works on Windows (OS_type: windows)."
        );
    }

    #[test]
    fn an_unknown_package_names_the_repositories() {
        let mut pinned = HashMap::new();
        pinned.insert("pinned".to_string(), "acme".to_string());
        let reg = RPackageRegistry::with_loaders(Box::new(StubSource { packages: vec![] }), None)
            .with_repo_description(Some("acme or CRAN".to_string()), pinned);
        let root = RegistryPackageVersion::new("_project", "1.0.0").unwrap();
        reg.add_package_version("_project".to_string(), root.clone(), ranges("nope"));
        let err = resolve(&reg, "_project".to_string(), root.clone()).unwrap_err();
        let msg = format_solver_error(err, &reg);
        assert!(
            msg.contains("Package nope is not available in acme or CRAN."),
            "{}",
            msg
        );
        let root2 = RegistryPackageVersion::new("_project2", "1.0.0").unwrap();
        reg.add_package_version("_project2".to_string(), root2.clone(), ranges("pinned"));
        let err = resolve(&reg, "_project2".to_string(), root2).unwrap_err();
        let msg = format_solver_error(err, &reg);
        assert!(
            msg.contains(
                "Package pinned is not available in acme, the repository it is pinned to."
            ),
            "{}",
            msg
        );
    }

    #[test]
    fn an_unknown_package_is_reported_as_not_available() {
        let msg = solve_error(StubSource { packages: vec![] }, ranges("nope"));
        assert!(
            msg.contains("Package nope is not available in the configured repositories."),
            "{}",
            msg
        );
        assert!(!msg.contains("Nearest"), "{}", msg);
    }

    #[test]
    fn a_conflict_between_existing_versions_gets_no_hint() {
        // Both c versions exist, they just cannot both be picked.
        let msg = solve_error(
            StubSource {
                packages: vec![
                    ("a", "1.0.0", "c (< 2.0.0)"),
                    ("b", "1.0.0", "c (>= 2.0.0)"),
                    ("c", "1.0.0", ""),
                    ("c", "2.0.0", ""),
                ],
            },
            ranges("a, b"),
        );
        assert!(!msg.contains("No version of"), "{}", msg);
        assert!(!msg.contains("Nearest"), "{}", msg);
    }

    #[test]
    fn a_binary_wins_against_the_source_tarball() {
        let (reg, solution) = solve(
            StubSource {
                packages: vec![("a", "1.0.0", "")],
            },
            Some(StubBinaries {
                builds: vec![("a", "1.0.0", 2, ""), ("a", "1.0.0", 5, "")],
                ..Default::default()
            }),
            "a",
        );
        // The newest build of the newest version.
        assert_eq!(solution["a"], binary("a", "1.0.0", 5));
        assert_eq!(
            reg.artifact_url(&"a".to_string(), &solution["a"]).unwrap(),
            "https://example.com/bin/a_1.0.0.bin"
        );
        assert_eq!(reg.binary_target().unwrap(), "testos-x86_64");
    }

    #[test]
    fn a_newer_version_beats_a_binary_of_an_older_one() {
        let (_reg, solution) = solve(
            StubSource {
                packages: vec![("a", "1.0.0", ""), ("a", "2.0.0", "")],
            },
            Some(StubBinaries {
                builds: vec![("a", "1.0.0", 1, "")],
                ..Default::default()
            }),
            "a",
        );
        assert_eq!(solution["a"], source("a", "2.0.0"));
    }

    #[test]
    fn a_binary_pins_the_versions_it_was_built_against() {
        let (_reg, solution) = solve(
            StubSource {
                packages: vec![
                    ("a", "1.0.0", "b (>= 1.0.0)"),
                    ("b", "1.0.0", ""),
                    ("b", "2.0.0", ""),
                ],
            },
            Some(StubBinaries {
                builds: vec![("a", "1.0.0", 1, "b=1.0.0")],
                ..Default::default()
            }),
            "a",
        );
        // Choosing the binary of `a` forces `b` back to the version it was
        // compiled against, even though 2.0.0 is allowed by the DESCRIPTION.
        assert_eq!(solution["a"], binary("a", "1.0.0", 1));
        assert_eq!(solution["b"], source("b", "1.0.0"));
    }

    #[test]
    fn an_unsatisfiable_pin_falls_back_to_the_source_tarball() {
        let (reg, solution) = solve(
            StubSource {
                packages: vec![
                    ("a", "1.0.0", "b (>= 1.0.0)"),
                    // Something else in the project needs the newer `b`, which the
                    // only binary build of `a` was not compiled against.
                    ("c", "1.0.0", "b (== 2.0.0)"),
                    ("b", "1.0.0", ""),
                    ("b", "2.0.0", ""),
                ],
            },
            Some(StubBinaries {
                builds: vec![("a", "1.0.0", 1, "b=1.0.0")],
                ..Default::default()
            }),
            "a, c",
        );
        assert_eq!(solution["a"], source("a", "1.0.0"));
        assert_eq!(solution["b"], source("b", "2.0.0"));
        // The pins never leak into the dependency list the lockfiles record.
        let mut deps = reg
            .get_dependency_summary(&"a".to_string(), &solution["a"])
            .unwrap();
        deps.sort();
        assert_eq!(deps, vec!["b".to_string()]);
    }

    #[test]
    fn a_build_of_an_unknown_version_is_not_offered() {
        // A build for a version the source metadata does not know has no
        // dependencies to install, so it is not a candidate.
        let (_reg, solution) = solve(
            StubSource {
                packages: vec![("a", "1.0.0", "")],
            },
            Some(StubBinaries {
                builds: vec![("a", "9.9.9", 2, "")],
                ..Default::default()
            }),
            "a",
        );
        assert_eq!(solution["a"], source("a", "1.0.0"));
    }

    #[test]
    fn an_indirect_linkingto_entry_does_not_disqualify_a_build() {
        // `linkingto` is the transitive header closure: ragg's macOS builds list
        // `cpp11`, which ragg does not depend on, only `systemfonts` and
        // `textshaping` do. An entry the package does not declare is ignored,
        // not a reason to fall back to a source build.
        let (reg, solution) = solve(
            StubSource {
                packages: vec![("a", "1.0.0", "b (>= 1.0.0)"), ("b", "1.0.0", "")],
            },
            Some(StubBinaries {
                builds: vec![("a", "1.0.0", 1, "b=1.0.0,c=0.5.5")],
                ..Default::default()
            }),
            "a",
        );
        assert_eq!(solution["a"], binary("a", "1.0.0", 1));
        // The declared entry is still pinned, the undeclared one adds nothing:
        // no `c` is installed and none leaks into the recorded dependencies.
        assert_eq!(solution["b"], source("b", "1.0.0"));
        assert!(!solution.contains_key("c"));
        let deps = reg
            .get_dependency_summary(&"a".to_string(), &solution["a"])
            .unwrap();
        assert_eq!(deps, vec!["b".to_string()]);
    }

    // ---------------------------------------------------------------------
    // Preferring binaries over newer versions (`--prefer-binary`)

    /// The `a_newer_version_beats_a_binary_of_an_older_one` case, with the
    /// preference turned on: `2.0.0` has no binary, `1.0.0` does, and the
    /// preference is what makes the older version win.
    fn solve_preferring(lookback: Option<usize>) -> (RPackageRegistry, RegistryPackageVersion) {
        let (reg, solution) = solve_preferring_binaries(
            StubSource {
                packages: vec![("a", "1.0.0", ""), ("a", "2.0.0", "")],
            },
            Some(StubBinaries {
                builds: vec![("a", "1.0.0", 1, "")],
                ..Default::default()
            }),
            "a",
            lookback,
        );
        let chosen = solution["a"].clone();
        (reg, chosen)
    }

    #[test]
    fn a_binary_can_win_against_a_newer_version() {
        let (reg, chosen) = solve_preferring(Some(3));
        assert_eq!(chosen, binary("a", "1.0.0", 1));
        // And the version it was chosen over is reported.
        assert_eq!(
            reg.held_back_from(&"a".to_string(), &chosen),
            Some(version("2.0.0"))
        );
    }

    #[test]
    fn a_binary_outside_the_window_does_not_win() {
        let (reg, solution) = solve_preferring_binaries(
            StubSource {
                packages: vec![
                    ("a", "1.0.0", ""),
                    ("a", "2.0.0", ""),
                    ("a", "3.0.0", ""),
                    ("a", "4.0.0", ""),
                ],
            },
            Some(StubBinaries {
                // Three versions back, so outside a window of three.
                builds: vec![("a", "1.0.0", 1, "")],
                ..Default::default()
            }),
            "a",
            Some(3),
        );
        assert_eq!(solution["a"], source("a", "4.0.0"));
        assert_eq!(reg.held_back_from(&"a".to_string(), &solution["a"]), None);
    }

    #[test]
    fn a_window_of_one_is_the_default_behaviour() {
        // Only the newest version is eligible, so there is nothing to trade.
        let (reg, chosen) = solve_preferring(Some(1));
        assert_eq!(chosen, source("a", "2.0.0"));
        assert_eq!(reg.held_back_from(&"a".to_string(), &chosen), None);
    }

    #[test]
    fn the_preference_never_holds_a_version_back_for_nothing() {
        let (reg, solution) = solve_preferring_binaries(
            StubSource {
                packages: vec![("a", "1.0.0", ""), ("a", "2.0.0", "")],
            },
            Some(StubBinaries::default()),
            "a",
            Some(3),
        );
        assert_eq!(solution["a"], source("a", "2.0.0"));
        assert_eq!(reg.held_back_from(&"a".to_string(), &solution["a"]), None);
    }

    #[test]
    fn a_version_a_constraint_ruled_out_is_not_reported_as_held_back() {
        // The project asks for the older version itself, so its binary is the
        // newest candidate there is: the preference did not trade anything.
        let (reg, solution) = solve_preferring_binaries(
            StubSource {
                packages: vec![("a", "1.0.0", ""), ("a", "2.0.0", "")],
            },
            Some(StubBinaries {
                builds: vec![("a", "1.0.0", 1, "")],
                ..Default::default()
            }),
            "a (<= 1.0.0)",
            Some(3),
        );
        assert_eq!(solution["a"], binary("a", "1.0.0", 1));
        assert_eq!(reg.held_back_from(&"a".to_string(), &solution["a"]), None);
    }

    #[test]
    fn a_preferred_binary_still_pins_what_it_was_built_against() {
        let (_reg, solution) = solve_preferring_binaries(
            StubSource {
                packages: vec![
                    ("a", "1.0.0", "b (>= 1.0.0)"),
                    ("a", "2.0.0", "b (>= 1.0.0)"),
                    ("b", "1.0.0", ""),
                    ("b", "2.0.0", ""),
                ],
            },
            Some(StubBinaries {
                builds: vec![("a", "1.0.0", 1, "b=1.0.0")],
                ..Default::default()
            }),
            "a",
            Some(3),
        );
        // Trading a version for a binary drags its `LinkingTo` dependencies back
        // with it: this is why the window is bounded.
        assert_eq!(solution["a"], binary("a", "1.0.0", 1));
        assert_eq!(solution["b"], source("b", "1.0.0"));
    }

    #[test]
    fn an_unsatisfiable_preferred_binary_backtracks_to_the_newest_version() {
        let (reg, solution) = solve_preferring_binaries(
            StubSource {
                packages: vec![
                    ("a", "1.0.0", "b (>= 1.0.0)"),
                    ("a", "2.0.0", "b (>= 1.0.0)"),
                    // Something else in the project needs the newer `b`, which
                    // the binary build of `a` 1.0.0 was not compiled against.
                    ("c", "1.0.0", "b (== 2.0.0)"),
                    ("b", "1.0.0", ""),
                    ("b", "2.0.0", ""),
                ],
            },
            Some(StubBinaries {
                builds: vec![("a", "1.0.0", 1, "b=1.0.0")],
                ..Default::default()
            }),
            "a, c",
            Some(3),
        );
        // The preference is a heuristic, so the solve still finds the answer that
        // works, and the abandoned choice is not reported as held back.
        assert_eq!(solution["a"], source("a", "2.0.0"));
        assert_eq!(solution["b"], source("b", "2.0.0"));
        assert_eq!(reg.held_back_from(&"a".to_string(), &solution["a"]), None);
    }

    /// Build a registry on the stubs, and hand back the list `prefetch` sees.
    fn registry(
        source: StubSource,
        binaries: StubBinaries,
    ) -> (RPackageRegistry, Arc<Mutex<Vec<String>>>) {
        let prefetched = binaries.prefetched.clone();
        let reg = RPackageRegistry::with_loaders(
            Box::new(source),
            Some(Box::new(binaries) as Box<dyn BinaryIndexLoader>),
        );
        (reg, prefetched)
    }

    fn prefetched_for(source: StubSource, roots: &[&str]) -> Vec<String> {
        let (reg, prefetched) = registry(source, StubBinaries::default());
        let roots: Vec<String> = roots.iter().map(|r| r.to_string()).collect();
        reg.prefetch_binaries(&roots);
        let mut names = prefetched.lock().unwrap().clone();
        names.sort();
        names
    }

    #[test]
    fn prefetching_walks_the_whole_dependency_closure() {
        // A diamond, so a package reached twice is still prefetched once, plus a
        // package nothing depends on, which is not prefetched at all.
        let names = prefetched_for(
            StubSource {
                packages: vec![
                    ("a", "1.0.0", "b, c"),
                    ("b", "1.0.0", "d"),
                    ("c", "1.0.0", "d"),
                    ("d", "1.0.0", ""),
                    ("unrelated", "1.0.0", ""),
                ],
            },
            &["a"],
        );
        assert_eq!(names, ["a", "b", "c", "d"]);
    }

    #[test]
    fn prefetching_skips_what_the_solver_never_downloads() {
        let names = prefetched_for(
            StubSource {
                packages: vec![
                    // The newest version is what the closure follows: 2.0.0
                    // needs `c`, and the `b` that only 1.0.0 needed is left to
                    // the lazy path in case the solve backtracks to it.
                    ("a", "1.0.0", "b"),
                    ("a", "2.0.0", "R (>= 4.0.0), stats, c | suggested"),
                    ("b", "1.0.0", ""),
                    ("c", "1.0.0", ""),
                    ("suggested", "1.0.0", ""),
                ],
            },
            // R and the base packages are not downloadable, whether they are
            // roots or dependencies.
            &["a", "utils"],
        );
        assert_eq!(names, ["a", "c"]);
    }

    #[test]
    fn without_a_binary_loader_there_is_nothing_to_prefetch() {
        // No loader to prefetch into, and nothing that could fail: a
        // source-only solve never asks about binaries.
        let reg = RPackageRegistry::with_loaders(
            Box::new(StubSource {
                packages: vec![("a", "1.0.0", "b"), ("b", "1.0.0", "")],
            }),
            None,
        );
        reg.prefetch_binaries(&["a".to_string()]);
        assert!(reg.binary_target().is_none());
    }

    #[test]
    fn without_a_binary_loader_only_source_is_offered() {
        let (reg, solution) = solve(
            StubSource {
                packages: vec![("a", "1.0.0", "")],
            },
            None,
            "a",
        );
        assert_eq!(solution["a"], source("a", "1.0.0"));
        assert!(reg.binary_target().is_none());
        assert!(reg.artifact_url(&"a".to_string(), &solution["a"]).is_none());
    }

    // ---------------------------------------------------------------------
    // Solving a workspace

    /// One workspace member: name, version, dependencies in `imports` syntax.
    fn member(spec: (&str, &str, &str)) -> SolveRoot {
        let (name, v, deps) = spec;
        SolveRoot {
            name: name.to_string(),
            version: version(v),
            deps: stub_deps(deps),
        }
    }

    /// Solve every member together against the stubs, as `rig proj lock` does
    /// in a workspace.
    #[allow(clippy::type_complexity)]
    fn solve_members(
        source: StubSource,
        members: &[(&str, &str, &str)],
    ) -> (
        RPackageRegistry,
        Result<HashMap<String, RegistryPackageVersion, rustc_hash::FxBuildHasher>, String>,
    ) {
        let reg = RPackageRegistry::with_loaders(Box::new(source), None);
        let roots: Vec<SolveRoot> = members.iter().map(|m| member(*m)).collect();
        let (root_pkg, root_version) = register_roots(&reg, &roots, None).unwrap();
        // The failure is the rendered report, which is what a caller shows,
        // rather than `NoSolution`'s own fixed "There is no solution".
        let solution = resolve(&reg, root_pkg, root_version)
            .map(|s| s.into_iter().collect())
            .map_err(|e| format_solver_error(e, &reg));
        (reg, solution)
    }

    #[test]
    fn two_members_share_one_version_of_a_common_dependency() {
        let (_reg, solution) = solve_members(
            StubSource {
                packages: vec![
                    ("cli", "3.0.0", ""),
                    ("cli", "3.4.0", ""),
                    ("cli", "3.6.0", ""),
                ],
            },
            &[
                ("a", "1.0.0", "cli (>= 3.4.0)"),
                ("b", "0.2.0", "cli (< 3.6.0)"),
            ],
        );
        // The newest version in the intersection of what the two members
        // allow, which is neither member's own first choice.
        assert_eq!(solution.unwrap()["cli"], source("cli", "3.4.0"));
    }

    #[test]
    fn conflicting_member_ranges_fail_naming_both_members() {
        let (_reg, solution) = solve_members(
            StubSource {
                packages: vec![("cli", "3.0.0", ""), ("cli", "3.6.0", "")],
            },
            &[
                ("a", "1.0.0", "cli (>= 3.6.0)"),
                ("b", "0.2.0", "cli (< 3.6.0)"),
            ],
        );
        let err = solution.unwrap_err();
        assert!(err.contains("a 1.0.0"), "{}", err);
        assert!(err.contains("b 0.2.0"), "{}", err);
        assert!(err.contains("cli"), "{}", err);
    }

    #[test]
    fn a_member_shadows_a_repository_package_of_the_same_name() {
        let (_reg, solution) = solve_members(
            StubSource {
                // A CRAN package called `cli` the workspace never sees: the
                // member of that name is registered first, which marks the
                // name resolved, so the loader is not consulted for it.
                packages: vec![("cli", "3.6.0", "")],
            },
            &[("cli", "0.1.0", ""), ("a", "1.0.0", "cli")],
        );
        assert_eq!(solution.unwrap()["cli"], source("cli", "0.1.0"));
    }

    #[test]
    fn a_self_alias_shadows_a_repository_package_of_the_same_name() {
        // A plain project (not a workspace) named `rlang`, depending on `cli`,
        // registers a self-alias root for `rlang` itself, so a package
        // depending on `rlang` gets the project's own version and
        // dependencies instead of CRAN/PPM's.
        let reg = RPackageRegistry::with_loaders(
            Box::new(StubSource {
                packages: vec![("rlang", "0.4.0", ""), ("cli", "3.6.0", "rlang")],
            }),
            None,
        );
        let roots = [SolveRoot::project(imports("cli")).unwrap()];
        let self_alias = member(("rlang", "1.0.1", ""));
        let (root_pkg, root_version) = register_roots(&reg, &roots, Some(&self_alias)).unwrap();
        let solution = resolve(&reg, root_pkg, root_version).unwrap();
        assert_eq!(
            solution.get(&"rlang".to_string()),
            Some(&source("rlang", "1.0.1"))
        );
    }

    #[test]
    fn a_member_depending_on_a_sibling_gets_the_siblings_dependencies() {
        let (_reg, solution) = solve_members(
            StubSource {
                packages: vec![("cli", "3.0.0", ""), ("cli", "3.6.0", "")],
            },
            // `a` only asks for `b`, and it is `b`'s own requirement that
            // decides which `cli` the workspace gets.
            &[("a", "1.0.0", "b"), ("b", "0.2.0", "cli (>= 3.6.0)")],
        );
        let solution = solution.unwrap();
        assert_eq!(solution["cli"], source("cli", "3.6.0"));
        assert_eq!(solution["b"], source("b", "0.2.0"));
    }

    #[test]
    fn a_members_own_version_is_what_siblings_see() {
        let (_reg, solution) = solve_members(
            StubSource { packages: vec![] },
            &[("a", "1.0.0", "b (>= 0.2.0)"), ("b", "0.2.0", "")],
        );
        assert_eq!(solution.unwrap()["b"], source("b", "0.2.0"));

        let (_reg, solution) = solve_members(
            StubSource { packages: vec![] },
            &[("a", "1.0.0", "b (>= 0.3.0)"), ("b", "0.2.0", "")],
        );
        // The member is the only `b` there is, so a requirement it does not
        // meet is a conflict, not a reason to look for another `b`.
        assert!(solution.is_err());
    }

    #[test]
    fn every_root_is_local_and_nothing_else_is() {
        let (reg, solution) = solve_members(
            StubSource {
                packages: vec![("cli", "3.6.0", "")],
            },
            &[("a", "1.0.0", "cli"), ("b", "0.2.0", "")],
        );
        solution.unwrap();
        assert!(reg.is_local("a"));
        assert!(reg.is_local("b"));
        assert!(reg.is_local(WORKSPACE_ROOT_PKG));
        assert!(!reg.is_local("cli"));
    }

    #[test]
    fn a_single_root_solve_is_rooted_at_the_project_itself() {
        let reg = RPackageRegistry::with_loaders(
            Box::new(StubSource {
                packages: vec![("cli", "3.6.0", "")],
            }),
            None,
        );
        let roots = [SolveRoot::project(imports("cli")).unwrap()];
        let (root_pkg, _version) = register_roots(&reg, &roots, None).unwrap();
        assert_eq!(root_pkg, PROJECT_ROOT_PKG);
        // No synthetic workspace node in a single-project solve, so its
        // conflict reports read exactly as they did before workspaces.
        assert!(!reg.is_local(WORKSPACE_ROOT_PKG));
    }

    #[test]
    fn solving_nothing_is_an_error() {
        let reg = RPackageRegistry::with_loaders(Box::new(StubSource { packages: vec![] }), None);
        assert!(register_roots(&reg, &[], None).is_err());
    }

    // ---------------------------------------------------------------------
    // Preferred versions and overrides

    /// The solution, or `None` if there is none.
    fn solve_with(
        reg: RPackageRegistry,
        deps: &str,
    ) -> Option<HashMap<String, RegistryPackageVersion, rustc_hash::FxBuildHasher>> {
        reg.add_package_version(
            "_project".to_string(),
            RegistryPackageVersion::new("_project", "1.0.0").unwrap(),
            ranges(deps),
        );
        resolve(
            &reg,
            "_project".to_string(),
            RegistryPackageVersion::new("_project", "1.0.0").unwrap(),
        )
        .ok()
        .map(|s| s.into_iter().collect())
    }

    fn three_versions() -> StubSource {
        StubSource {
            packages: vec![("a", "1.0.0", ""), ("a", "2.0.0", ""), ("a", "3.0.0", "")],
        }
    }

    fn prefer(name: &str, version: &str) -> HashMap<String, RPackageVersion> {
        HashMap::from([(
            name.to_string(),
            RPackageVersion::from_str(version).unwrap(),
        )])
    }

    #[test]
    fn a_preferred_version_wins_over_the_newest() {
        let reg = RPackageRegistry::with_loaders(Box::new(three_versions()), None)
            .with_preferences(prefer("a", "2.0.0"));
        let solution = solve_with(reg, "a").unwrap();
        assert_eq!(solution["a"], source("a", "2.0.0"));
    }

    #[test]
    fn a_preferred_version_out_of_range_falls_back_to_the_next_newer() {
        let reg = RPackageRegistry::with_loaders(Box::new(three_versions()), None)
            .with_preferences(prefer("a", "1.0.0"));
        let solution = solve_with(reg, "a (>= 2.0.0)").unwrap();
        assert_eq!(solution["a"], source("a", "2.0.0"));
    }

    #[test]
    fn a_missing_preferred_version_falls_back_to_the_next_newer() {
        let reg = RPackageRegistry::with_loaders(Box::new(three_versions()), None)
            .with_preferences(prefer("a", "1.5.0"));
        let solution = solve_with(reg, "a").unwrap();
        assert_eq!(solution["a"], source("a", "2.0.0"));
    }

    #[test]
    fn a_preferred_version_without_newer_falls_back_to_the_next_older() {
        let reg = RPackageRegistry::with_loaders(Box::new(three_versions()), None)
            .with_preferences(prefer("a", "2.5.0"));
        let solution = solve_with(reg, "a (< 2.5.0)").unwrap();
        assert_eq!(solution["a"], source("a", "2.0.0"));
    }

    #[test]
    fn the_nearest_version_prefers_a_binary_within_the_lookback() {
        let binaries = StubBinaries {
            builds: vec![("a", "3.0.0", 1, "")],
            ..Default::default()
        };
        let reg =
            RPackageRegistry::with_loaders(Box::new(three_versions()), Some(Box::new(binaries)))
                .prefer_binary(Some(2))
                .with_preferences(prefer("a", "1.5.0"));
        let solution = solve_with(reg, "a").unwrap();
        assert_eq!(solution["a"], binary("a", "3.0.0", 1));
    }

    #[test]
    fn the_nearest_version_ignores_a_binary_beyond_the_lookback() {
        let binaries = StubBinaries {
            builds: vec![("a", "3.0.0", 1, "")],
            ..Default::default()
        };
        let reg =
            RPackageRegistry::with_loaders(Box::new(three_versions()), Some(Box::new(binaries)))
                .prefer_binary(Some(1))
                .with_preferences(prefer("a", "1.5.0"));
        let solution = solve_with(reg, "a").unwrap();
        assert_eq!(solution["a"], source("a", "2.0.0"));
    }

    #[test]
    fn a_preferred_version_prefers_its_binary() {
        let binaries = StubBinaries {
            builds: vec![("a", "2.0.0", 1, "")],
            ..Default::default()
        };
        let reg =
            RPackageRegistry::with_loaders(Box::new(three_versions()), Some(Box::new(binaries)))
                .with_preferences(prefer("a", "2.0.0"));
        let solution = solve_with(reg, "a").unwrap();
        assert_eq!(solution["a"], binary("a", "2.0.0", 1));
    }

    #[test]
    fn an_override_narrows_the_choice() {
        let reg = RPackageRegistry::with_loaders(Box::new(three_versions()), None)
            .with_overrides(&imports("a (< 3.0.0)"));
        let solution = solve_with(reg, "a").unwrap();
        assert_eq!(solution["a"], source("a", "2.0.0"));
    }

    #[test]
    fn an_override_beats_a_preferred_version() {
        let reg = RPackageRegistry::with_loaders(Box::new(three_versions()), None)
            .with_preferences(prefer("a", "1.0.0"))
            .with_overrides(&imports("a (>= 2.0.0)"));
        let solution = solve_with(reg, "a").unwrap();
        assert_eq!(solution["a"], source("a", "3.0.0"));
    }

    #[test]
    fn an_override_that_conflicts_with_the_dependencies_fails() {
        let reg = RPackageRegistry::with_loaders(Box::new(three_versions()), None)
            .with_overrides(&imports("a (< 2.0.0)"));
        assert!(solve_with(reg, "a (>= 2.0.0)").is_none());
    }

    #[test]
    fn an_override_does_not_pull_a_package_in() {
        let reg = RPackageRegistry::with_loaders(Box::new(three_versions()), None)
            .with_overrides(&imports("b (>= 1.0.0)"));
        let solution = solve_with(reg, "a").unwrap();
        assert!(!solution.contains_key("b"));
    }
}
