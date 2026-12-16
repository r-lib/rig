//! The package metadata the solver reads. There are two kinds of
//! repositories:
//!
//! * Repositories with extended metadata ("feeds", format 1.x of Tidyup 12):
//!   CRAN's, at `https://ppm.r-pkg.org/v1`, and one per Bioconductor release,
//!   at `https://ppm-bioc.r-pkg.org/v1/<bioc-version>`. Every feed has the
//!   same layout: a `METADATA` file with the format version, an
//!   `ALLPACKAGES.zst` history of every version ever published, an
//!   `ARCHIVEDPACKAGES.zst` list of removed packages, and per-package binary
//!   indices at `binaries/<package>.tsv.zst`.
//! * Plain CRAN-like repositories, with `PACKAGES` files for the current
//!   packages only, at `src/contrib` and `bin/<os>/.../contrib/<R version>`.

use std::collections::{HashMap, HashSet};
use std::fmt;

use crate::repos::blocks::BlockSource;
use crate::repos::vulns::VulnSource;

/// Default base URL of CRAN's extended metadata.
pub const PPM_METADATA_URL: &str = "https://ppm.r-pkg.org/v1";

/// Default base URL of the extended metadata of the Bioconductor releases,
/// `%v` is the Bioconductor version.
pub const BIOC_METADATA_URL: &str = "https://ppm-bioc.r-pkg.org/v1/%v";

/// [`BIOC_METADATA_URL`] without the version.
const BIOC_METADATA_BASE: &str = "https://ppm-bioc.r-pkg.org/v1";

/// The repository a package version comes from.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum RepoId {
    Cran,
    /// A Bioconductor release, e.g. `Bioc("3.22")`.
    Bioc(String),
    /// A plain CRAN-like repository, by its name in the R installation's
    /// `repositories` file and its URL, without a trailing `/`.
    Cranlike {
        name: String,
        url: String,
    },
}

impl RepoId {
    pub fn is_bioc(&self) -> bool {
        matches!(self, RepoId::Bioc(_))
    }

    pub fn is_cranlike(&self) -> bool {
        matches!(self, RepoId::Cranlike { .. })
    }
}

/// `cran` or `bioc/<version>`, as recorded in the lock file, or the name of a
/// CRAN-like repository.
impl fmt::Display for RepoId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RepoId::Cran => write!(f, "cran"),
            RepoId::Bioc(v) => write!(f, "bioc/{}", v),
            RepoId::Cranlike { name, .. } => write!(f, "{}", name),
        }
    }
}

/// How rig talks to a CRAN-like repository. All read the `PACKAGES` files;
/// r-universe also has an API with the git commit of each package, and a
/// Package Manager Git or local repository has an API with every version
/// ever added, see [`crate::repos::ppm_git`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CranlikeProtocol {
    #[default]
    Cran,
    RUniverse,
    PpmApi,
}

/// A repository of a Package Manager instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PpmRepoRef {
    /// The root of the instance, without a trailing `/`.
    pub base: String,
    /// The name of the repository.
    pub repo: String,
    /// The kind of its sources, `git` or `local`. The PPM source of a
    /// package version is `<kind>::<source name>`. For a mixed repository,
    /// [`PPM_MIXED_KIND`], the kind of each source comes from the API.
    pub kind: &'static str,
}

/// The [`PpmRepoRef::kind`] of a repository with a CRAN or curated CRAN
/// source and Git or local sources.
pub const PPM_MIXED_KIND: &str = "mixed";

impl PpmRepoRef {
    /// Whether this is a mixed repository, see [`CranlikeRepo::ppm_mixed`].
    pub fn is_mixed(&self) -> bool {
        self.kind == PPM_MIXED_KIND
    }
}

/// A plain CRAN-like repository.
#[derive(Debug, Clone)]
pub struct CranlikeRepo {
    pub name: String,
    /// Without a trailing `/`.
    pub url: String,
    pub protocol: CranlikeProtocol,
    /// For [`CranlikeProtocol::PpmApi`], the Package Manager repository.
    pub ppm: Option<PpmRepoRef>,
    /// Where to look up the known vulnerabilities of its packages, see
    /// [`crate::repos::vulns`].
    pub vulns: Option<VulnSource>,
    /// Where to look up its blocked package versions, see
    /// [`crate::repos::blocks`].
    pub blocks: Option<BlockSource>,
}

/// Where the vulnerabilities and blocks come from is not part of a
/// repository's identity.
impl PartialEq for CranlikeRepo {
    fn eq(&self, other: &CranlikeRepo) -> bool {
        self.name == other.name
            && self.url == other.url
            && self.protocol == other.protocol
            && self.ppm == other.ppm
    }
}

impl Eq for CranlikeRepo {}

impl CranlikeRepo {
    pub fn new(name: &str, url: &str) -> CranlikeRepo {
        // So that `RIG_REPO_<NAME>_*` apply to it. This also removes a
        // password from the URL.
        let url = crate::auth::register_repo(name, url);
        CranlikeRepo {
            name: name.to_string(),
            url: url.trim_end_matches('/').to_string(),
            protocol: CranlikeProtocol::Cran,
            ppm: None,
            vulns: None,
            blocks: None,
        }
    }

    /// An r-universe repository.
    pub fn r_universe(name: &str, url: &str) -> CranlikeRepo {
        CranlikeRepo {
            protocol: CranlikeProtocol::RUniverse,
            ..CranlikeRepo::new(name, url)
        }
    }

    /// A Package Manager repository whose sources are all Git: repository
    /// `repo` of the instance at `base`.
    pub fn ppm_git(name: &str, url: &str, base: &str, repo: &str) -> CranlikeRepo {
        CranlikeRepo::ppm_api(name, url, base, repo, "git")
    }

    /// A Package Manager repository whose sources are local, possibly with
    /// Git sources: repository `repo` of the instance at `base`.
    pub fn ppm_local(name: &str, url: &str, base: &str, repo: &str) -> CranlikeRepo {
        CranlikeRepo::ppm_api(name, url, base, repo, "local")
    }

    /// A Package Manager repository with a CRAN or curated CRAN source and
    /// Git or local sources: repository `repo` of the instance at `base`.
    /// Only the packages that do not come from CRAN have their history
    /// looked up in the API, see
    /// [`crate::repos::cranlike_metadata::ensure_ppm_git_history`].
    pub fn ppm_mixed(name: &str, url: &str, base: &str, repo: &str) -> CranlikeRepo {
        CranlikeRepo::ppm_api(name, url, base, repo, PPM_MIXED_KIND)
    }

    fn ppm_api(name: &str, url: &str, base: &str, repo: &str, kind: &'static str) -> CranlikeRepo {
        CranlikeRepo {
            protocol: CranlikeProtocol::PpmApi,
            ppm: Some(PpmRepoRef {
                base: base.trim_end_matches('/').to_string(),
                repo: repo.to_string(),
                kind,
            }),
            ..CranlikeRepo::new(name, url)
        }
    }

    pub fn repo_id(&self) -> RepoId {
        RepoId::Cranlike {
            name: self.name.clone(),
            url: self.url.clone(),
        }
    }
}

/// A repository of a solve. A solve searches a list of these, and if several
/// of them have the same version of a package, the first one wins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PkgRepo {
    Extended(MetadataFeed),
    Cranlike(CranlikeRepo),
}

impl PkgRepo {
    pub fn repo_id(&self) -> RepoId {
        match self {
            PkgRepo::Extended(feed) => feed.repo.clone(),
            PkgRepo::Cranlike(repo) => repo.repo_id(),
        }
    }

    /// `feeds`, as repositories, in the same order.
    pub fn from_feeds(feeds: Vec<MetadataFeed>) -> Vec<PkgRepo> {
        feeds.into_iter().map(PkgRepo::Extended).collect()
    }

    /// Where to look up the known vulnerabilities of the packages of this
    /// repository, see [`crate::repos::vulns`]. An extended feed that was
    /// not set up by [`crate::repos::protocol::repos_for`], e.g. one of the
    /// default feeds, uses the public P3M instance.
    pub fn vulns(&self) -> Option<VulnSource> {
        match self {
            PkgRepo::Extended(feed) => feed.vulns.clone().or_else(|| match &feed.repo {
                RepoId::Cran => Some(VulnSource::public_cran()),
                RepoId::Bioc(v) => Some(VulnSource::public_bioc(v)),
                RepoId::Cranlike { .. } => None,
            }),
            PkgRepo::Cranlike(repo) => repo.vulns.clone(),
        }
    }

    /// This repository, with the known vulnerabilities of its packages
    /// from `vulns`.
    pub fn with_vulns(self, vulns: Option<VulnSource>) -> PkgRepo {
        match self {
            PkgRepo::Extended(feed) => PkgRepo::Extended(MetadataFeed { vulns, ..feed }),
            PkgRepo::Cranlike(repo) => PkgRepo::Cranlike(CranlikeRepo { vulns, ..repo }),
        }
    }

    /// Where to look up the blocked versions of the packages of this
    /// repository, see [`crate::repos::blocks`].
    pub fn blocks(&self) -> Option<BlockSource> {
        match self {
            PkgRepo::Extended(feed) => feed.blocks.clone(),
            PkgRepo::Cranlike(repo) => repo.blocks.clone(),
        }
    }

    /// This repository, with the blocked versions of its packages from
    /// `blocks`.
    pub fn with_blocks(self, blocks: Option<BlockSource>) -> PkgRepo {
        match self {
            PkgRepo::Extended(feed) => PkgRepo::Extended(MetadataFeed { blocks, ..feed }),
            PkgRepo::Cranlike(repo) => PkgRepo::Cranlike(CranlikeRepo { blocks, ..repo }),
        }
    }

    /// The extended feeds in `repos`, in order.
    pub fn feeds(repos: &[PkgRepo]) -> Vec<MetadataFeed> {
        repos
            .iter()
            .filter_map(|r| match r {
                PkgRepo::Extended(feed) => Some(feed.clone()),
                PkgRepo::Cranlike(_) => None,
            })
            .collect()
    }

    /// `repos` with a single CRAN feed. A solve has one CRAN: if one of
    /// the feeds is not the default (P3M's) feed, e.g. the own metadata of a
    /// PPM CRAN repository, it replaces the default one. Otherwise the first
    /// CRAN feed that is not filtered to a curated repository wins, because
    /// the curated packages are a subset of the full feed. If all CRAN feeds
    /// are curated, the first one wins.
    pub fn one_cran_feed(repos: Vec<PkgRepo>) -> Vec<PkgRepo> {
        let is_cran = |r: &PkgRepo| matches!(r, PkgRepo::Extended(f) if f.repo == RepoId::Cran);
        let default_url = MetadataFeed::cran().allpackages_url;
        let keep = repos
            .iter()
            .position(|r| {
                matches!(r, PkgRepo::Extended(f)
                    if f.repo == RepoId::Cran && f.allpackages_url != default_url)
            })
            .or_else(|| {
                repos.iter().position(
                    |r| matches!(r, PkgRepo::Extended(f) if f.repo == RepoId::Cran && f.curated.is_none()),
                )
            })
            .or_else(|| repos.iter().position(is_cran));
        repos
            .into_iter()
            .enumerate()
            .filter(|(i, r)| !is_cran(r) || Some(*i) == keep)
            .map(|(_, r)| r)
            .collect()
    }

    /// The CRAN-like repositories in `repos`, in order.
    pub fn cranlike(repos: &[PkgRepo]) -> Vec<CranlikeRepo> {
        repos
            .iter()
            .filter_map(|r| match r {
                PkgRepo::Extended(_) => None,
                PkgRepo::Cranlike(repo) => Some(repo.clone()),
            })
            .collect()
    }
}

/// Which repositories a package may come from, on top of the list of
/// repositories of a solve. `rig proj` pins dependencies to a repository with
/// `{ repository = "<name>" }`, and an `explicit` repository only serves the
/// packages pinned to it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RepoFilter {
    /// Package name to the only repositories it may come from: the ones of
    /// the repository it is pinned to, e.g. several for the root of a
    /// Bioconductor mirror. Empty if that repository is not part of the
    /// solve, e.g. Bioconductor for an R version without a Bioconductor
    /// release: then there are no versions.
    pub pins: HashMap<String, Vec<RepoId>>,
    /// The repositories that only serve the packages pinned to them.
    pub explicit: HashSet<RepoId>,
}

impl RepoFilter {
    /// Whether `package` may come from `repo`.
    pub fn allows(&self, package: &str, repo: &RepoId) -> bool {
        match self.pins.get(package) {
            Some(pin) => pin.contains(repo),
            None => !self.explicit.contains(repo),
        }
    }
}

/// Where a feed's metadata lives.
#[derive(Debug, Clone)]
pub struct MetadataFeed {
    pub repo: RepoId,
    pub allpackages_url: String,
    pub archived_url: String,
    /// Base URL of the per-package binary indices, without a trailing `/`.
    pub binaries_url: String,
    /// A CRAN-like repository with the same packages, e.g. a CRAN mirror,
    /// without a trailing `/`. Source packages are downloaded from here
    /// first, see [`MetadataFeed::with_mirror`].
    pub mirror: Option<String>,
    /// The name of the configured repository of the feed, if it is not one
    /// of the built-in feeds, see [`MetadataFeed::with_name`].
    pub name: Option<String>,
    /// The repository that serves the package files of a P3M feed, at the
    /// paths of the metadata, without a trailing `/`: the configured private
    /// Package Manager repository of the feed. `None` for `p3m.dev`, see
    /// [`resolve_download_url`] and [`MetadataFeed::with_files`].
    pub files: Option<String>,
    /// For a `ppm-cran-extended-offline` repository: the PPM repository the
    /// feed is built from, see [`MetadataFeed::offline`]. Then there is no
    /// metadata to download from `allpackages_url`, `archived_url` and
    /// `binaries_url`; they are only keys.
    pub offline: Option<OfflineSource>,
    /// For a `ppm-curated-cran-external` or `ppm-curated-bioc-external`
    /// repository: the curated PPM repository. The feed's metadata is then
    /// filtered to the packages and versions of that repository, and the
    /// package files are downloaded from it, see [`crate::repos::curated`].
    pub curated: Option<Box<CuratedRepo>>,
    /// Where to look up the known vulnerabilities of its packages, see
    /// [`crate::repos::vulns`]. Not part of the feed's identity.
    pub vulns: Option<VulnSource>,
    /// Where to look up its blocked package versions, see
    /// [`crate::repos::blocks`]. Not part of the feed's identity.
    pub blocks: Option<BlockSource>,
}

/// A curated CRAN or Bioconductor repository of a PPM instance, see
/// [`MetadataFeed::curated`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct CuratedRepo {
    /// The root of the PPM instance, without a trailing `/`.
    pub base: String,
    /// The name of the repository.
    pub repo: String,
    /// The Bioconductor release, `None` for a curated CRAN repository.
    pub bioc_version: Option<String>,
    /// The fixed snapshot of the repository from its URL: a transaction id
    /// or a pinned snapshot, see [`crate::repos::curated::transaction`].
    /// `None` for `latest`.
    pub snapshot: Option<String>,
    /// A mixed repository, with a CRAN or curated CRAN source and Git or
    /// local sources, not a curated one. Its versions are at `latest`: a
    /// transaction of a mixed repository only has the packages of its Git
    /// and local sources.
    pub latest: bool,
}

/// The PPM repository of a `ppm-cran-extended-offline`,
/// `ppm-bioc-extended-offline`, `ppm-curated-cran-extended-offline` or
/// `ppm-curated-bioc-extended-offline` feed, see [`crate::repos::offline`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OfflineSource {
    /// The root of the PPM instance, without a trailing `/`.
    pub ppm_base: String,
    /// The name of the repository, e.g. `cran` or `bioconductor`.
    pub ppm_repo: String,
    /// The Bioconductor release of a Bioconductor repository, `None` for a
    /// CRAN repository.
    pub bioc_version: Option<String>,
    /// Whether this is a curated repository. A curated repository has no
    /// dated snapshots, only transactions, and its feed is built at its last
    /// transaction, see [`crate::repos::curated`].
    pub curated: bool,
    /// The fixed snapshot of a curated repository, see
    /// [`CuratedRepo::snapshot`]. `None` for `latest`.
    pub snapshot: Option<String>,
    /// Whether this is a mixed repository, with a CRAN or curated CRAN
    /// source and Git or local sources. Its feed is built at `latest`, but
    /// like for a curated repository, only with the versions of the
    /// repository, see [`CuratedRepo::latest`].
    pub mixed: bool,
}

impl OfflineSource {
    /// The curated repository of this source, to use the functions of
    /// [`crate::repos::curated`] with. Only meaningful if
    /// [`OfflineSource::curated`] is set.
    pub fn curated_repo(&self) -> CuratedRepo {
        CuratedRepo {
            base: self.ppm_base.clone(),
            repo: self.ppm_repo.clone(),
            bioc_version: self.bioc_version.clone(),
            snapshot: self.snapshot.clone(),
            latest: self.mixed,
        }
    }

    /// Whether the feed only has the versions in the repository's own
    /// files, and none of the other versions of the embedded metadata: a
    /// curated or a mixed repository.
    pub fn own_versions_only(&self) -> bool {
        self.curated || self.mixed
    }

    /// The URL of the repository at `snapshot`, e.g. `latest` or a date.
    /// For a Bioconductor repository it is the URL of the release,
    /// `<snapshot>/packages/<release>`, with the Bioconductor repositories
    /// below it, see [`OfflineSource::subrepos`].
    pub fn url_at(&self, snapshot: &str) -> String {
        match &self.bioc_version {
            None => format!("{}/{}/{}", self.ppm_base, self.ppm_repo, snapshot),
            Some(v) => format!(
                "{}/{}/{}/packages/{}",
                self.ppm_base, self.ppm_repo, snapshot, v
            ),
        }
    }

    /// The URL of the repository at `latest`.
    pub fn url(&self) -> String {
        self.url_at("latest")
    }

    /// The repositories below [`OfflineSource::url_at`], each with its own
    /// `src/contrib`: the empty path for CRAN, `bioc`, `data/annotation`,
    /// etc. for Bioconductor.
    pub fn subrepos(&self) -> Vec<&'static str> {
        match &self.bioc_version {
            None => vec![""],
            Some(_) => crate::repos::protocol::BIOC_SUBREPOS
                .iter()
                .map(|(_, path)| *path)
                .collect(),
        }
    }

    /// The URL of `src/contrib` of the repository `subrepo` at `snapshot`.
    pub fn contrib_url(&self, snapshot: &str, subrepo: &str) -> String {
        if subrepo.is_empty() {
            format!("{}/src/contrib", self.url_at(snapshot))
        } else {
            format!("{}/{}/src/contrib", self.url_at(snapshot), subrepo)
        }
    }
}

/// The mirror, the name and the files are not part of a feed's identity:
/// two feeds with the same metadata are the same repository, wherever their
/// files are downloaded from. A feed filtered to a curated repository is not
/// the same as the full feed, though.
impl PartialEq for MetadataFeed {
    fn eq(&self, other: &MetadataFeed) -> bool {
        self.repo == other.repo
            && self.allpackages_url == other.allpackages_url
            && self.archived_url == other.archived_url
            && self.binaries_url == other.binaries_url
            && self.curated == other.curated
    }
}

impl Eq for MetadataFeed {}

impl MetadataFeed {
    /// CRAN's feed, overridable with `RIG_ALLPACKAGES_URL`,
    /// `RIG_ARCHIVEDPACKAGES_URL` and `RIG_BINARIES_URL`.
    pub fn cran() -> MetadataFeed {
        let env =
            |name: &str, default: &str| std::env::var(name).unwrap_or_else(|_| default.to_string());
        MetadataFeed {
            repo: RepoId::Cran,
            allpackages_url: env(
                "RIG_ALLPACKAGES_URL",
                &format!("{}/ALLPACKAGES.zst", PPM_METADATA_URL),
            ),
            archived_url: env(
                "RIG_ARCHIVEDPACKAGES_URL",
                &format!("{}/ARCHIVEDPACKAGES.zst", PPM_METADATA_URL),
            ),
            binaries_url: env(
                "RIG_BINARIES_URL",
                &format!("{}/binaries", PPM_METADATA_URL),
            )
            .trim_end_matches('/')
            .to_string(),
            mirror: None,
            name: None,
            files: None,
            offline: None,
            curated: None,
            vulns: None,
            blocks: None,
        }
    }

    /// The feed of a `ppm-cran-extended-offline` repository, the PPM CRAN
    /// repository `ppm_repo` at `ppm_base`. It is CRAN's feed, but built
    /// from the files of the repository and the metadata embedded in rig,
    /// see [`crate::repos::offline`]. Its URLs are only keys in the metadata
    /// database; the one of `allpackages_url` is the repository's
    /// `archive.rds`.
    pub fn offline(ppm_base: &str, ppm_repo: &str) -> MetadataFeed {
        MetadataFeed::offline_cran_source(OfflineSource {
            ppm_base: ppm_base.trim_end_matches('/').to_string(),
            ppm_repo: ppm_repo.to_string(),
            bioc_version: None,
            curated: false,
            snapshot: None,
            mixed: false,
        })
    }

    /// The feed of a `ppm-mixed-cran-extended-offline` repository, the
    /// PPM repository `ppm_repo` at `ppm_base`, with a CRAN or curated CRAN
    /// source and Git or local sources. The same as
    /// [`MetadataFeed::offline`], but only with the versions of the
    /// repository: the CRAN versions of a package of a Git source are not in
    /// the repository.
    pub fn offline_mixed(ppm_base: &str, ppm_repo: &str) -> MetadataFeed {
        MetadataFeed::offline_cran_source(OfflineSource {
            ppm_base: ppm_base.trim_end_matches('/').to_string(),
            ppm_repo: ppm_repo.to_string(),
            bioc_version: None,
            curated: false,
            mixed: true,
            snapshot: None,
        })
    }

    /// The feed of a `ppm-curated-cran-extended-offline` repository, the
    /// curated PPM CRAN repository `ppm_repo` at `ppm_base`, or of a
    /// `ppm-curated-bioc-extended-offline` repository, Bioconductor release
    /// `bioc_version` of the curated PPM Bioconductor repository. The same
    /// as [`MetadataFeed::offline`] and [`MetadataFeed::offline_bioc`], but
    /// only with the curated packages and versions.
    /// `snapshot` is the fixed snapshot of the repository, `None` for
    /// `latest`, see [`CuratedRepo::snapshot`].
    pub fn offline_curated(
        ppm_base: &str,
        ppm_repo: &str,
        bioc_version: Option<&str>,
        snapshot: Option<&str>,
    ) -> MetadataFeed {
        let source = OfflineSource {
            ppm_base: ppm_base.trim_end_matches('/').to_string(),
            ppm_repo: ppm_repo.to_string(),
            bioc_version: bioc_version.map(|v| v.to_string()),
            curated: true,
            snapshot: snapshot.map(|s| s.to_string()),
            mixed: false,
        };
        match bioc_version {
            None => MetadataFeed::offline_cran_source(source),
            Some(_) => MetadataFeed::offline_bioc_source(source),
        }
    }

    /// The offline feed of the CRAN repository `source`. A curated
    /// repository has no mirror: its download URLs are at its last
    /// transaction, and they are full URLs.
    /// The keys of a mixed repository are not the ones of the same repository
    /// as a `ppm-cran-extended-offline` repository, whose feed has more
    /// versions.
    fn offline_cran_source(source: OfflineSource) -> MetadataFeed {
        let url = source.url();
        let mixed = if source.mixed { "mixed-" } else { "" };
        MetadataFeed {
            repo: RepoId::Cran,
            allpackages_url: format!(
                "{}/src/contrib/Meta/archive.rds{}",
                url,
                if source.mixed { "#mixed" } else { "" }
            ),
            archived_url: format!("{}/src/contrib/Meta/archive.rds#{}archived", url, mixed),
            binaries_url: format!("{}#{}binaries", url, mixed),
            mirror: (!source.curated).then_some(url),
            name: None,
            files: None,
            offline: Some(source),
            curated: None,
            vulns: None,
            blocks: None,
        }
    }

    /// The feed of a `ppm-bioc-extended-offline` repository: Bioconductor
    /// release `version` of the PPM Bioconductor repository `ppm_repo` at
    /// `ppm_base`, built from the files of the repository and the metadata
    /// embedded in rig, see [`crate::repos::offline`]. Its URLs are only
    /// keys in the metadata database; the one of `allpackages_url` is the
    /// `archive.rds` of the release's `bioc` repository. It has no mirror:
    /// a mirror is a CRAN layout, and the download URLs of the feed are
    /// full URLs anyway.
    pub fn offline_bioc(ppm_base: &str, ppm_repo: &str, version: &str) -> MetadataFeed {
        MetadataFeed::offline_bioc_source(OfflineSource {
            ppm_base: ppm_base.trim_end_matches('/').to_string(),
            ppm_repo: ppm_repo.to_string(),
            bioc_version: Some(version.to_string()),
            curated: false,
            snapshot: None,
            mixed: false,
        })
    }

    /// The offline feed of the Bioconductor repository `source`, which must
    /// have a release.
    fn offline_bioc_source(source: OfflineSource) -> MetadataFeed {
        let version = source.bioc_version.clone().unwrap_or_default();
        let url = source.url();
        MetadataFeed {
            repo: RepoId::Bioc(version),
            allpackages_url: format!("{}/bioc/src/contrib/Meta/archive.rds", url),
            archived_url: format!("{}/bioc/src/contrib/Meta/archive.rds#archived", url),
            binaries_url: format!("{}#binaries", url),
            mirror: None,
            name: None,
            files: None,
            offline: Some(source),
            curated: None,
            vulns: None,
            blocks: None,
        }
    }

    /// This feed, with source packages downloaded from `mirror` first.
    pub fn with_mirror(self, mirror: &str) -> MetadataFeed {
        MetadataFeed {
            mirror: Some(mirror.trim_end_matches('/').to_string()),
            ..self
        }
    }

    /// This feed, of the configured repository `name`. The lock file names
    /// this repository for the versions of a CRAN feed that do not come from
    /// CRAN, e.g. the GitHub packages of a PPM repository that has both, see
    /// [`crate::dcf::is_cran_source`].
    pub fn with_name(self, name: &str) -> MetadataFeed {
        MetadataFeed {
            name: Some(name.to_string()),
            ..self
        }
    }

    /// This feed, with the package files of a P3M feed downloaded from the
    /// repository at `files`, see [`MetadataFeed::files`].
    pub fn with_files(self, files: &str) -> MetadataFeed {
        MetadataFeed {
            files: Some(files.trim_end_matches('/').to_string()),
            ..self
        }
    }

    /// This feed, filtered to the curated PPM repository `curated`, see
    /// [`MetadataFeed::curated`].
    pub fn with_curated(self, curated: CuratedRepo) -> MetadataFeed {
        MetadataFeed {
            curated: Some(Box::new(curated)),
            ..self
        }
    }

    /// Whether this is one of the P3M feeds, at `https://ppm.r-pkg.org` or
    /// `https://ppm-bioc.r-pkg.org`, whose package files are elsewhere, see
    /// [`resolve_download_url`].
    pub fn is_p3m_feed(&self) -> bool {
        reqwest::Url::parse(&self.allpackages_url).is_ok_and(|url| {
            url.scheme() == "https"
                && matches!(url.host_str(), Some("ppm.r-pkg.org" | "ppm-bioc.r-pkg.org"))
        })
    }

    /// The feed of Bioconductor release `version`, under
    /// `RIG_BIOC_METADATA_URL` (default `https://ppm-bioc.r-pkg.org/v1`).
    pub fn bioc(version: &str) -> MetadataFeed {
        let base = std::env::var("RIG_BIOC_METADATA_URL")
            .unwrap_or_else(|_| BIOC_METADATA_BASE.to_string());
        MetadataFeed::bioc_at(&base, version)
    }

    /// The base URL of CRAN's extended metadata, see [`MetadataFeed::cran`].
    /// The URL of `ALLPACKAGES.zst` if `RIG_ALLPACKAGES_URL` is not under a
    /// base URL.
    pub fn cran_metadata_url() -> String {
        let url = MetadataFeed::cran().allpackages_url;
        match url.strip_suffix("/ALLPACKAGES.zst") {
            Some(base) => base.to_string(),
            None => url,
        }
    }

    /// The base URL of the Bioconductor releases' extended metadata, with
    /// `%v` for the version, see [`MetadataFeed::bioc`].
    pub fn bioc_metadata_url() -> String {
        match std::env::var("RIG_BIOC_METADATA_URL") {
            Ok(base) => format!("{}/%v", base.trim_end_matches('/')),
            Err(_) => BIOC_METADATA_URL.to_string(),
        }
    }

    fn bioc_at(base: &str, version: &str) -> MetadataFeed {
        let base = format!("{}/{}", base.trim_end_matches('/'), version);
        MetadataFeed::at(RepoId::Bioc(version.to_string()), &base)
    }

    /// The feed of `repo` with base URL `base`.
    pub fn at(repo: RepoId, base: &str) -> MetadataFeed {
        let base = base.trim_end_matches('/');
        MetadataFeed {
            repo,
            allpackages_url: format!("{}/ALLPACKAGES.zst", base),
            archived_url: format!("{}/ARCHIVEDPACKAGES.zst", base),
            binaries_url: format!("{}/binaries", base),
            mirror: None,
            name: None,
            files: None,
            offline: None,
            curated: None,
            vulns: None,
            blocks: None,
        }
    }

    /// The feed of the extended metadata at `base`, the `metadata` field of a
    /// repository entry, see [`crate::repos::config::RepoEntry`]. The default
    /// URLs give [`MetadataFeed::cran`] and [`MetadataFeed::bioc`], with their
    /// environment variable overrides. A URL with `%v` is a Bioconductor feed
    /// and needs `bioc_version`, otherwise there is no feed. Any other URL is a
    /// CRAN feed.
    pub fn from_metadata_url(base: &str, bioc_version: Option<&str>) -> Option<MetadataFeed> {
        let base = base.trim_end_matches('/');
        if base == PPM_METADATA_URL {
            return Some(MetadataFeed::cran());
        }
        if !base.contains("%v") {
            return Some(MetadataFeed::at(RepoId::Cran, base));
        }
        let version = bioc_version?;
        if base == BIOC_METADATA_URL {
            return Some(MetadataFeed::bioc(version));
        }
        Some(MetadataFeed::at(
            RepoId::Bioc(version.to_string()),
            &base.replace("%v", version),
        ))
    }

    /// The feeds of a target: Bioconductor release `bioc`, if any, and CRAN.
    /// Bioconductor comes first, so it wins if both have the same version of a
    /// package.
    pub fn for_target(bioc: Option<&str>) -> Vec<MetadataFeed> {
        let mut feeds = vec![];
        if let Some(v) = bioc {
            feeds.push(MetadataFeed::bioc(v));
        }
        feeds.push(MetadataFeed::cran());
        feeds
    }
}

/// The host that serves the package files of the P3M feeds, unless the
/// configured repository of the feed does, see [`p3m_download_url`].
pub(crate) const P3M_DOWNLOAD_URL: &str = "https://p3m.dev";

/// The full URL of `url`, a `DownloadURL` from the metadata file at
/// `file_url`, e.g. ALLPACKAGES, or a `url` from a binary index. It is either
/// a full URL, an absolute path on the same server (`/cran/...`), or a path
/// relative to the file that contains it, as in RFC 3986. A `url` that cannot
/// be resolved is kept as is.
///
/// A path in the P3M feeds is resolved to the repository that serves the
/// file: `files`, the configured repository of the feed, see
/// [`MetadataFeed::files`], or `p3m.dev` if it is `None`. See
/// [`p3m_download_url`].
///
/// The metadata caches keep `url` as it is in the metadata, and it is
/// resolved when it is read, so that the URLs follow the configured
/// repository.
pub fn resolve_download_url(file_url: &str, url: &str, files: Option<&str>) -> String {
    if url.is_empty() || reqwest::Url::parse(url).is_ok() {
        return url.to_string();
    }
    match reqwest::Url::parse(file_url).and_then(|base| base.join(url)) {
        Ok(full) => p3m_download_url(&full, files).unwrap_or_else(|| full.to_string()),
        Err(_) => url.to_string(),
    }
}

/// The download URL of a package file of the P3M feeds at
/// `https://ppm.r-pkg.org` and `https://ppm-bioc.r-pkg.org`, from its URL
/// resolved against the metadata. These hosts only serve the metadata, the
/// files are in the repository `files`, or on `p3m.dev` if it is `None`:
///
/// * `https://ppm.r-pkg.org/v1/<path>` is `<files>/<path>`, by default
///   `https://p3m.dev/cran/<path>`, e.g. `<path>` is
///   `2026-04-10/src/contrib/cli_3.6.6.tar.gz`.
/// * `https://ppm-bioc.r-pkg.org/v1/<bioc-version>/<path>` is
///   `<files>/<path>`, by default `https://p3m.dev/bioconductor/<path>`,
///   e.g. `<path>` is
///   `2025-04-17/packages/3.22/bioc/src/contrib/limma_3.65.0.tar.gz`.
///
/// Any other path on these hosts is the same path on `p3m.dev`. `None` for
/// other hosts.
fn p3m_download_url(url: &reqwest::Url, files: Option<&str>) -> Option<String> {
    if url.scheme() != "https" {
        return None;
    }
    let path = url.path();
    let repo = |default: &str| {
        files
            .map(|f| f.trim_end_matches('/').to_string())
            .unwrap_or_else(|| format!("{}/{}", P3M_DOWNLOAD_URL, default))
    };
    let full = match url.host_str()? {
        "ppm.r-pkg.org" => match path.strip_prefix("/v1/") {
            Some(rest) => format!("{}/{}", repo("cran"), rest),
            None => format!("{}{}", P3M_DOWNLOAD_URL, path),
        },
        "ppm-bioc.r-pkg.org" => match path
            .strip_prefix("/v1/")
            .and_then(|rest| rest.split_once('/'))
        {
            Some((_version, rest)) => format!("{}/{}", repo("bioconductor"), rest),
            None => format!("{}{}", P3M_DOWNLOAD_URL, path),
        },
        _ => return None,
    };
    let query = url.query().map(|q| format!("?{}", q)).unwrap_or_default();
    Some(format!("{}{}", full, query))
}

/// Whether and which Bioconductor release a solve uses, besides CRAN.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BiocSetting {
    pub enabled: bool,
    /// A pinned release, instead of the one that belongs to the R version.
    pub version: Option<String>,
}

impl Default for BiocSetting {
    /// Bioconductor is on by default, `RIG_BIOCONDUCTOR=false` turns it off.
    fn default() -> Self {
        let enabled = !matches!(
            std::env::var("RIG_BIOCONDUCTOR")
                .map(|v| v.to_lowercase())
                .as_deref(),
            Ok("false" | "no" | "0" | "off")
        );
        BiocSetting {
            enabled,
            version: None,
        }
    }
}

impl BiocSetting {
    /// The Bioconductor release to use with R version `rver`, if any, see
    /// [`crate::repos::bioc_version_for`]. `cutoff` is the `--exclude-newer`
    /// day.
    pub fn bioc_version(&self, rver: &str, cutoff: Option<&str>) -> Option<String> {
        if !self.enabled {
            return None;
        }
        let ver = crate::repos::bioc_version_for(rver, self.version.as_deref(), cutoff);
        if ver.is_none() {
            log::debug!("No Bioconductor release for R {}, using CRAN only", rver);
        }
        ver
    }

    /// The feeds of a solve for R version `rver`.
    pub fn feeds(&self, rver: &str, cutoff: Option<&str>) -> Vec<MetadataFeed> {
        MetadataFeed::for_target(self.bioc_version(rver, cutoff).as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bioc_feed_urls() {
        let feed = MetadataFeed::bioc_at("https://ppm-bioc.r-pkg.org/v1/", "3.22");
        assert_eq!(feed.repo, RepoId::Bioc("3.22".to_string()));
        assert_eq!(
            feed.allpackages_url,
            "https://ppm-bioc.r-pkg.org/v1/3.22/ALLPACKAGES.zst"
        );
        assert_eq!(
            feed.archived_url,
            "https://ppm-bioc.r-pkg.org/v1/3.22/ARCHIVEDPACKAGES.zst"
        );
        assert_eq!(
            feed.binaries_url,
            "https://ppm-bioc.r-pkg.org/v1/3.22/binaries"
        );
    }

    #[test]
    fn own_cran_feed_replaces_the_default() {
        let own = PkgRepo::Extended(MetadataFeed::at(RepoId::Cran, "http://localhost:4242/cran"));
        let default = PkgRepo::Extended(MetadataFeed::cran());
        let bioc = PkgRepo::Extended(MetadataFeed::bioc("3.22"));
        let other = PkgRepo::Cranlike(CranlikeRepo::new("acme", "https://acme.com"));

        let repos = vec![default.clone(), other.clone(), own.clone(), bioc.clone()];
        assert_eq!(
            PkgRepo::one_cran_feed(repos),
            vec![other.clone(), own.clone(), bioc.clone()]
        );

        let repos = vec![bioc.clone(), default.clone(), default.clone()];
        assert_eq!(PkgRepo::one_cran_feed(repos), vec![bioc, default]);

        assert_eq!(PkgRepo::one_cran_feed(vec![other.clone()]), vec![other]);
    }

    #[test]
    fn full_cran_feed_wins_over_curated() {
        let curated = PkgRepo::Extended(MetadataFeed::cran().with_curated(CuratedRepo {
            base: "http://localhost:4242".to_string(),
            repo: "curated-cran".to_string(),
            bioc_version: None,
            ..Default::default()
        }));
        let default = PkgRepo::Extended(MetadataFeed::cran());
        assert_ne!(curated, default);
        assert_eq!(
            PkgRepo::one_cran_feed(vec![curated.clone(), default.clone()]),
            vec![default]
        );
        assert_eq!(
            PkgRepo::one_cran_feed(vec![curated.clone(), curated.clone()]),
            vec![curated]
        );
    }

    #[test]
    fn relative_ppm_download_urls_resolve() {
        let feed = MetadataFeed::at(RepoId::Cran, "http://localhost:4242/cran");
        assert_eq!(
            resolve_download_url(
                &feed.allpackages_url,
                "2025-08-30/src/contrib/otel_0.2.0.tar.gz",
                None
            ),
            "http://localhost:4242/cran/2025-08-30/src/contrib/otel_0.2.0.tar.gz"
        );
    }

    #[test]
    fn download_urls_resolve_against_allpackages() {
        let feed = MetadataFeed::at(RepoId::Cran, "https://example.com/meta/");
        assert_eq!(
            resolve_download_url(
                &feed.allpackages_url,
                "https://p3m.dev/cran/2020-01-01/src/contrib/a_1.0.tar.gz",
                None
            ),
            "https://p3m.dev/cran/2020-01-01/src/contrib/a_1.0.tar.gz"
        );
        assert_eq!(
            resolve_download_url(&feed.allpackages_url, "src/contrib/a_1.0.tar.gz", None),
            "https://example.com/meta/src/contrib/a_1.0.tar.gz"
        );
        assert_eq!(
            resolve_download_url(&feed.allpackages_url, "../cran/a_1.0.tar.gz", None),
            "https://example.com/cran/a_1.0.tar.gz"
        );
        assert_eq!(
            resolve_download_url(
                &feed.allpackages_url,
                "/cran/2020-01-01/src/contrib/a_1.0.tar.gz",
                None
            ),
            "https://example.com/cran/2020-01-01/src/contrib/a_1.0.tar.gz"
        );
        assert_eq!(resolve_download_url(&feed.allpackages_url, "", None), "");
    }

    #[test]
    fn binary_index_urls_resolve_against_the_index() {
        let index = "https://example.com/meta/v1/binaries/cli.tsv.zst";
        assert_eq!(
            resolve_download_url(index, "../2017-11-07/src/contrib/cli_1.0.0.tar.gz", None),
            "https://example.com/meta/v1/2017-11-07/src/contrib/cli_1.0.0.tar.gz"
        );
    }

    /// The P3M feeds only serve metadata, their files are on `p3m.dev`.
    #[test]
    fn p3m_feed_urls_resolve_to_p3m_dev() {
        let cran = MetadataFeed::at(RepoId::Cran, PPM_METADATA_URL);
        assert_eq!(
            resolve_download_url(
                &cran.allpackages_url,
                "2026-04-10/src/contrib/cli_3.6.6.tar.gz",
                None
            ),
            "https://p3m.dev/cran/2026-04-10/src/contrib/cli_3.6.6.tar.gz"
        );
        assert_eq!(
            resolve_download_url(
                &format!("{}/cli.tsv.zst", cran.binaries_url),
                "../2026-04-27/bin/macosx/big-sur-arm64/contrib/4.5/pak_0.9.5.tgz",
                None
            ),
            "https://p3m.dev/cran/2026-04-27/bin/macosx/big-sur-arm64/contrib/4.5/pak_0.9.5.tgz"
        );
        let bioc = MetadataFeed::at(
            RepoId::Bioc("3.22".to_string()),
            "https://ppm-bioc.r-pkg.org/v1/3.22",
        );
        let path = "2025-04-17/packages/3.22/bioc/src/contrib/limma_3.65.0.tar.gz";
        let want = format!("https://p3m.dev/bioconductor/{}", path);
        assert_eq!(
            resolve_download_url(&bioc.allpackages_url, path, None),
            want
        );
        assert_eq!(
            resolve_download_url(
                &format!("{}/limma.tsv.zst", bioc.binaries_url),
                &format!("../{}", path),
                None
            ),
            want
        );
        // An absolute path keeps its path, on p3m.dev.
        assert_eq!(
            resolve_download_url(&cran.allpackages_url, "/cran/2026-04-10/x.tar.gz", None),
            "https://p3m.dev/cran/2026-04-10/x.tar.gz"
        );
        // Full URLs are kept as they are.
        assert_eq!(
            resolve_download_url(
                &cran.allpackages_url,
                "https://ppm.r-pkg.org/v1/x.tar.gz",
                None
            ),
            "https://ppm.r-pkg.org/v1/x.tar.gz"
        );
        // A private Package Manager repository serves the same paths.
        let acme = Some("https://ppm.acme.com/cran");
        assert_eq!(
            resolve_download_url(
                &cran.allpackages_url,
                "2026-04-10/src/contrib/cli_3.6.6.tar.gz",
                acme
            ),
            "https://ppm.acme.com/cran/2026-04-10/src/contrib/cli_3.6.6.tar.gz"
        );
        assert_eq!(
            resolve_download_url(
                &format!("{}/limma.tsv.zst", bioc.binaries_url),
                &format!("../{}", path),
                Some("https://ppm.acme.com/bioc-mirror/")
            ),
            format!("https://ppm.acme.com/bioc-mirror/{}", path)
        );
        // Full URLs are kept, whatever the repository.
        assert_eq!(
            resolve_download_url(&cran.allpackages_url, "https://example.com/x.tar.gz", acme),
            "https://example.com/x.tar.gz"
        );
    }

    #[test]
    fn repo_id_labels() {
        assert_eq!(RepoId::Cran.to_string(), "cran");
        assert_eq!(RepoId::Bioc("3.22".to_string()).to_string(), "bioc/3.22");
        assert_eq!(
            CranlikeRepo::new("acme", "https://cran.acme.com/")
                .repo_id()
                .to_string(),
            "acme"
        );
    }

    #[test]
    fn feeds_from_metadata_urls() {
        let feed = MetadataFeed::from_metadata_url("https://example.com/cran/", None).unwrap();
        assert_eq!(feed.repo, RepoId::Cran);
        assert_eq!(
            feed.allpackages_url,
            "https://example.com/cran/ALLPACKAGES.zst"
        );
        assert!(MetadataFeed::from_metadata_url("https://example.com/%v", None).is_none());
        let feed = MetadataFeed::from_metadata_url("https://example.com/%v", Some("3.22")).unwrap();
        assert_eq!(feed.repo, RepoId::Bioc("3.22".to_string()));
        assert_eq!(feed.binaries_url, "https://example.com/3.22/binaries");
    }

    #[test]
    fn bioc_feed_comes_first() {
        let feeds = MetadataFeed::for_target(Some("3.22"));
        assert_eq!(feeds[0].repo, RepoId::Bioc("3.22".to_string()));
        assert_eq!(feeds[1].repo, RepoId::Cran);
    }
}
