//! Which protocol rig uses for a repository, from its type, see
//! [`crate::repos::detect`].
//!
//! * `extended`: the extended metadata (`ALLPACKAGES.zst`) of CRAN or of a
//!   Bioconductor release. CRAN mirrors, PPM's CRAN and Bioconductor
//!   repositories, and Bioconductor mirrors use it, unless `extend` is false.
//!   A CRAN mirror stays the first place to download source packages from.
//!   A `ppm-cran-extended-offline` repository uses an extended feed that rig
//!   builds itself, from the files of the repository and the metadata
//!   embedded in rig, see [`crate::repos::offline`]. So does a
//!   `ppm-bioc-extended-offline` repository, one feed per Bioconductor
//!   release.
//! * A `ppm-curated-cran-external` repository uses CRAN's extended feed,
//!   and a `ppm-curated-bioc-external` repository the feed of a
//!   Bioconductor release, filtered to the packages and versions of the
//!   curated repository, see [`crate::repos::curated`].
//! * A `ppm-curated-cran-extended-offline` or
//!   `ppm-curated-bioc-extended-offline` repository uses a feed that rig
//!   builds itself, like `ppm-cran-extended-offline`, from the files of the
//!   curated repository, so it only has the curated packages.
//! * `r-universe`: the `PACKAGES` files, plus the r-universe API for the git
//!   commit of each package.
//! * `cran`: the `PACKAGES` files, for everything else.

use super::blocks::BlockSource;
use super::detect::{DetectedRepo, RepoType};
use super::feed::{CranlikeRepo, CuratedRepo, MetadataFeed, RepoId};
use super::vulns::VulnSource;

/// The repositories of a Bioconductor release, below `packages/<version>`,
/// with the names R gives them in its `repositories` file.
pub const BIOC_SUBREPOS: [(&str, &str); 5] = [
    ("BioCsoft", "bioc"),
    ("BioCann", "data/annotation"),
    ("BioCexp", "data/experiment"),
    ("BioCworkflows", "workflows"),
    ("BioCbooks", "books"),
];

/// The repositories of a solve for the repository `name` at `repo.url`, of
/// type `repo.repo_type`. Usually one, but the root of a Bioconductor mirror
/// or a PPM instance may have several, and a Bioconductor repository has none
/// if there is no Bioconductor version for the target.
///
/// `extend = false` turns off the extended metadata, and `bioc_version` is the
/// Bioconductor version of the target, if any. Without the extended metadata,
/// a Bioconductor root has R's repositories, `BioCsoft`, `BioCann`, etc.
///
/// Each repository also has the PPM repository to look up the known
/// vulnerabilities of its packages from, see [`vuln_source`], and the one
/// to look up its blocked versions from, see [`block_source`].
pub fn repos_for(
    name: &str,
    repo: &DetectedRepo,
    extend: bool,
    bioc_version: Option<&str>,
) -> Vec<super::feed::PkgRepo> {
    let out = repos_for_type(name, repo, extend, bioc_version);
    // The repositories of a PPM root have their own sources already.
    if repo.repo_type == RepoType::Ppm {
        return out;
    }
    out.into_iter()
        .map(|r| {
            let src = vuln_source(repo, &r, bioc_version);
            let blocks = block_source(repo, &r, bioc_version);
            r.with_vulns(src).with_blocks(blocks)
        })
        .collect()
}

/// The PPM repository to look up the blocked versions of the packages of
/// `pkg_repo` from, one of the repositories of `repo`, see
/// [`crate::repos::blocks`]. Only a repository of a private PPM instance has
/// one, because the public P3M instance blocks nothing. A CRAN repository
/// that serves its own extended metadata has none either: that metadata has
/// its blocked versions.
fn block_source(
    repo: &DetectedRepo,
    pkg_repo: &super::feed::PkgRepo,
    bioc_version: Option<&str>,
) -> Option<BlockSource> {
    let (base, name) = (repo.ppm_base.as_ref()?, repo.ppm_repo.as_ref()?);
    if super::binaries::ppm_is_public(base) {
        return None;
    }
    let bioc = match pkg_repo.repo_id() {
        RepoId::Bioc(v) => Some(v),
        _ => repo
            .bioc_version
            .clone()
            .or_else(|| bioc_version.map(|v| v.to_string())),
    };
    match repo.repo_type {
        RepoType::PpmCran if has_own_metadata(repo) => None,
        RepoType::PpmCran
        | RepoType::PpmCranExtendedOffline
        | RepoType::PpmCuratedCranExternal
        | RepoType::PpmCuratedCranExtendedOffline
        | RepoType::PpmMixedCranExternal
        | RepoType::PpmMixedCranExtendedOffline
        | RepoType::PpmOther
        | RepoType::PpmSnapshot
        | RepoType::PpmGit
        | RepoType::PpmLocal => Some(BlockSource::new(base, name, None)),
        RepoType::PpmBioc
        | RepoType::PpmBiocExtendedOffline
        | RepoType::PpmCuratedBiocExternal
        | RepoType::PpmCuratedBiocExtendedOffline => {
            Some(BlockSource::new(base, name, Some(bioc.as_deref()?)))
        }
        RepoType::Cran
        | RepoType::Bioc
        | RepoType::Extended
        | RepoType::Ppm
        | RepoType::RUniverse
        | RepoType::CranLike => None,
    }
}

/// Whether the PPM CRAN repository `repo` serves its own extended metadata,
/// `<base>/<repo>/METADATA`, see [`repos_for_type`].
fn has_own_metadata(repo: &DetectedRepo) -> bool {
    let (Some(base), Some(name), Some(metadata)) = (&repo.ppm_base, &repo.ppm_repo, &repo.metadata)
    else {
        return false;
    };
    metadata.trim_end_matches('/') == format!("{}/{}", base.trim_end_matches('/'), name)
}

/// The PPM repository to look up the known vulnerabilities of the packages
/// of `pkg_repo` from, one of the repositories of `repo`, see
/// [`crate::repos::vulns`].
///
/// * A repository of a PPM instance uses its own PPM repository, except
///   for Git and local repositories, which do not support vulnerabilities.
/// * A CRAN mirror, P3M's CRAN feed, or an extended CRAN feed uses the
///   public P3M instance's `cran` repository, a Bioconductor mirror or
///   feed its `bioconductor` repository.
/// * Other repositories, e.g. r-universe, have none.
fn vuln_source(
    repo: &DetectedRepo,
    pkg_repo: &super::feed::PkgRepo,
    bioc_version: Option<&str>,
) -> Option<VulnSource> {
    let bioc = match pkg_repo.repo_id() {
        RepoId::Bioc(v) => Some(v),
        _ => repo
            .bioc_version
            .clone()
            .or_else(|| bioc_version.map(|v| v.to_string())),
    };
    match repo.repo_type {
        RepoType::PpmCran
        | RepoType::PpmCranExtendedOffline
        | RepoType::PpmCuratedCranExternal
        | RepoType::PpmCuratedCranExtendedOffline
        | RepoType::PpmMixedCranExternal
        | RepoType::PpmMixedCranExtendedOffline
        | RepoType::PpmOther
        | RepoType::PpmSnapshot => {
            let (base, name) = (repo.ppm_base.as_ref()?, repo.ppm_repo.as_ref()?);
            Some(VulnSource::new(base, name, None))
        }
        RepoType::PpmBioc
        | RepoType::PpmBiocExtendedOffline
        | RepoType::PpmCuratedBiocExternal
        | RepoType::PpmCuratedBiocExtendedOffline => {
            let (base, name) = (repo.ppm_base.as_ref()?, repo.ppm_repo.as_ref()?);
            Some(VulnSource::new(base, name, Some(bioc.as_deref()?)))
        }
        RepoType::Cran => Some(VulnSource::public_cran()),
        RepoType::Bioc => Some(VulnSource::public_bioc(bioc.as_deref()?)),
        RepoType::Extended => match pkg_repo.repo_id() {
            RepoId::Cran => Some(VulnSource::public_cran()),
            RepoId::Bioc(v) => Some(VulnSource::public_bioc(&v)),
            RepoId::Cranlike { .. } => None,
        },
        RepoType::PpmGit
        | RepoType::PpmLocal
        | RepoType::Ppm
        | RepoType::RUniverse
        | RepoType::CranLike => None,
    }
}

/// [`repos_for`], without the sources of the vulnerabilities.
fn repos_for_type(
    name: &str,
    repo: &DetectedRepo,
    extend: bool,
    bioc_version: Option<&str>,
) -> Vec<super::feed::PkgRepo> {
    use super::feed::PkgRepo;

    let url = repo.url.trim_end_matches('/');
    let cranlike = || vec![PkgRepo::Cranlike(CranlikeRepo::new(name, url))];

    match repo.repo_type {
        RepoType::Cran if extend => vec![PkgRepo::Extended(MetadataFeed::cran().with_mirror(url))],
        // A PPM CRAN repository may serve its own extended metadata, with
        // its blocked versions and known vulnerabilities. Then that is the
        // CRAN feed, instead of P3M's.
        RepoType::PpmCran if extend => {
            let feed = repo
                .metadata
                .as_deref()
                .and_then(|m| MetadataFeed::from_metadata_url(m, None))
                .unwrap_or_else(MetadataFeed::cran);
            let feed = with_ppm_files(feed, repo);
            vec![PkgRepo::Extended(
                feed.with_mirror(&ppm_source_url(repo)).with_name(name),
            )]
        }

        // A PPM CRAN repository, without access to CRAN's extended metadata.
        RepoType::PpmCranExtendedOffline if extend => match (&repo.ppm_base, &repo.ppm_repo) {
            (Some(base), Some(ppm_repo)) => vec![PkgRepo::Extended(
                MetadataFeed::offline(base, ppm_repo).with_name(name),
            )],
            _ => cranlike(),
        },

        // A curated PPM CRAN repository, without access to CRAN's extended
        // metadata.
        RepoType::PpmCuratedCranExtendedOffline if extend => {
            match (&repo.ppm_base, &repo.ppm_repo) {
                (Some(base), Some(ppm_repo)) => vec![PkgRepo::Extended(
                    MetadataFeed::offline_curated(base, ppm_repo, None, fixed_snapshot(repo))
                        .with_name(name),
                )],
                _ => cranlike(),
            }
        }

        // A mixed PPM CRAN repository, without access to CRAN's extended
        // metadata: the feed is built from its own files, at `latest`, with
        // only its own versions, like for a curated repository. The versions
        // that are not embedded in rig, e.g. the Git ones, are looked up in
        // its transactions.
        RepoType::PpmMixedCranExtendedOffline if extend => match (&repo.ppm_base, &repo.ppm_repo) {
            (Some(base), Some(ppm_repo)) => vec![PkgRepo::Extended(
                MetadataFeed::offline_mixed(base, ppm_repo).with_name(name),
            )],
            _ => cranlike(),
        },

        // A curated PPM CRAN repository: CRAN's feed, filtered to the
        // curated packages, with the files from the repository.
        RepoType::PpmCuratedCranExternal if extend => match curated_cran_feed(name, repo) {
            Some(feed) => vec![PkgRepo::Extended(feed)],
            None => cranlike(),
        },

        // A mixed PPM CRAN repository: CRAN's feed, filtered to the versions
        // of the repository, like a curated one. That drops the CRAN versions
        // of the packages that come from another source. Those come from the
        // repository's `PACKAGES` and the PPM API. The feed comes first, so
        // it wins for the CRAN packages, which are in `PACKAGES` as well.
        RepoType::PpmMixedCranExternal if extend => {
            match (
                curated_cran_feed(name, repo),
                &repo.ppm_base,
                &repo.ppm_repo,
            ) {
                (Some(feed), Some(base), Some(ppm_repo)) => vec![
                    PkgRepo::Extended(feed),
                    PkgRepo::Cranlike(CranlikeRepo::ppm_mixed(name, url, base, ppm_repo)),
                ],
                _ => cranlike(),
            }
        }

        RepoType::PpmBioc
        | RepoType::PpmBiocExtendedOffline
        | RepoType::PpmCuratedBiocExternal
        | RepoType::PpmCuratedBiocExtendedOffline
        | RepoType::Bioc
            if repo.bioc_subrepo.is_none() =>
        {
            // A URL ending in `packages/<version>` is that version only.
            let (version, base) = match &repo.bioc_version {
                Some(v) => (Some(v.as_str()), url.to_string()),
                None => (bioc_version, String::new()),
            };
            let Some(version) = version else {
                return vec![];
            };
            // A PPM Bioconductor repository, without access to the extended
            // metadata of Bioconductor.
            if extend && repo.repo_type == RepoType::PpmBiocExtendedOffline {
                if let (Some(b), Some(ppm_repo)) = (&repo.ppm_base, &repo.ppm_repo) {
                    let feed = MetadataFeed::offline_bioc(b, ppm_repo, version).with_name(name);
                    return vec![PkgRepo::Extended(feed)];
                }
            } else if extend && repo.repo_type == RepoType::PpmCuratedBiocExtendedOffline {
                // The same for a curated PPM Bioconductor repository.
                if let (Some(b), Some(ppm_repo)) = (&repo.ppm_base, &repo.ppm_repo) {
                    let feed = MetadataFeed::offline_curated(
                        b,
                        ppm_repo,
                        Some(version),
                        fixed_snapshot(repo),
                    )
                    .with_name(name);
                    return vec![PkgRepo::Extended(feed)];
                }
            } else if extend && repo.repo_type == RepoType::PpmCuratedBiocExternal {
                // A curated PPM Bioconductor repository: the feed of the
                // release, filtered to the curated packages.
                if let Some(curated) = curated_repo(repo, Some(version)) {
                    let feed = with_ppm_files(MetadataFeed::bioc(version), repo)
                        .with_curated(curated)
                        .with_name(name);
                    return vec![PkgRepo::Extended(feed)];
                }
            } else if extend {
                let feed = MetadataFeed::bioc(version);
                let feed = match repo.repo_type {
                    RepoType::PpmBioc => with_ppm_files(feed, repo),
                    _ => feed,
                };
                return vec![PkgRepo::Extended(feed)];
            }
            let base = if base.is_empty() {
                format!("{}/packages/{}", url, version)
            } else {
                base
            };
            BIOC_SUBREPOS
                .iter()
                .map(|(subname, sub)| {
                    PkgRepo::Cranlike(CranlikeRepo::new(subname, &format!("{}/{}", base, sub)))
                })
                .collect()
        }

        RepoType::Extended => {
            let feed = match (repo.extended_flavor.as_deref(), &repo.bioc_version) {
                (Some("bioc"), Some(v)) => Some(MetadataFeed::at(RepoId::Bioc(v.clone()), url)),
                (Some("bioc"), None) => {
                    MetadataFeed::from_metadata_url(&format!("{}/%v", url), bioc_version)
                }
                _ => MetadataFeed::from_metadata_url(url, None),
            };
            feed.into_iter().map(PkgRepo::Extended).collect()
        }

        RepoType::RUniverse => vec![PkgRepo::Cranlike(CranlikeRepo::r_universe(name, url))],

        // A live PPM Git or local repository: the PPM API has every version
        // of its packages, not only the current ones in `PACKAGES`.
        RepoType::PpmGit | RepoType::PpmLocal
            if extend && repo.snapshot.as_deref().is_none_or(|s| s == "latest") =>
        {
            match (&repo.ppm_base, &repo.ppm_repo) {
                (Some(base), Some(ppm_repo)) => {
                    let api = if repo.repo_type == RepoType::PpmLocal {
                        CranlikeRepo::ppm_local
                    } else {
                        CranlikeRepo::ppm_git
                    };
                    vec![PkgRepo::Cranlike(api(name, url, base, ppm_repo))]
                }
                _ => cranlike(),
            }
        }

        RepoType::Ppm => repo
            .ppm_repos
            .iter()
            .filter(|r| !r.hidden)
            .flat_map(|r| {
                let mut sub = DetectedRepo::new(&r.url, r.repo_type);
                sub.metadata = r.metadata.clone();
                sub.ppm_base = Some(url.to_string());
                sub.ppm_repo = Some(r.name.clone());
                sub.snapshot = Some("latest".to_string());
                repos_for(&format!("{}/{}", name, r.name), &sub, extend, bioc_version)
            })
            .collect(),

        // A CRAN mirror or a PPM CRAN repository with `extend = false`, a
        // single Bioconductor repository, other PPM repositories and PPM
        // snapshots, and any other CRAN-like repository.
        RepoType::Cran
        | RepoType::PpmCran
        | RepoType::PpmCranExtendedOffline
        | RepoType::PpmBioc
        | RepoType::PpmBiocExtendedOffline
        | RepoType::PpmCuratedCranExternal
        | RepoType::PpmCuratedBiocExternal
        | RepoType::PpmCuratedCranExtendedOffline
        | RepoType::PpmCuratedBiocExtendedOffline
        | RepoType::PpmMixedCranExternal
        | RepoType::PpmMixedCranExtendedOffline
        | RepoType::Bioc
        | RepoType::PpmOther
        | RepoType::PpmGit
        | RepoType::PpmLocal
        | RepoType::PpmSnapshot
        | RepoType::CranLike => cranlike(),
    }
}

/// `feed`, with its package files downloaded from the PPM repository
/// `repo`, if `feed` is a P3M feed and `repo` is on a private Package
/// Manager instance. The P3M feeds have the paths of `p3m.dev/cran` and
/// `p3m.dev/bioconductor`, and a full CRAN or Bioconductor repository of
/// Package Manager serves the same paths. For the public instance the files
/// come from `p3m.dev`, see [`MetadataFeed::files`].
pub(crate) fn with_ppm_files(feed: MetadataFeed, repo: &DetectedRepo) -> MetadataFeed {
    let (Some(base), Some(name)) = (&repo.ppm_base, &repo.ppm_repo) else {
        return feed;
    };
    if !feed.is_p3m_feed() || crate::repos::binaries::ppm_is_public(base) {
        return feed;
    }
    feed.with_files(&format!("{}/{}", base.trim_end_matches('/'), name))
}

/// The feed of `repo`, a `ppm-curated-cran-external` or
/// `ppm-mixed-cran-external` repository called `name`: CRAN's feed, filtered
/// to the versions of the repository, with the files from the repository.
/// `None` if the URL does not name the PPM instance and repository.
fn curated_cran_feed(name: &str, repo: &DetectedRepo) -> Option<MetadataFeed> {
    let mut curated = curated_repo(repo, None)?;
    curated.latest = repo.repo_type == RepoType::PpmMixedCranExternal;
    let feed = repo
        .metadata
        .as_deref()
        .and_then(|m| MetadataFeed::from_metadata_url(m, None))
        .unwrap_or_else(MetadataFeed::cran);
    Some(
        with_ppm_files(feed, repo)
            .with_curated(curated)
            .with_name(name),
    )
}

/// The curated PPM repository of `repo`, a `ppm-curated-cran-external` or
/// `ppm-curated-bioc-external` repository, for Bioconductor release
/// `bioc_version`. `None` if the URL does not name the PPM instance and
/// repository.
pub(crate) fn curated_repo(repo: &DetectedRepo, bioc_version: Option<&str>) -> Option<CuratedRepo> {
    match (&repo.ppm_base, &repo.ppm_repo) {
        (Some(base), Some(name)) => Some(CuratedRepo {
            base: base.trim_end_matches('/').to_string(),
            repo: name.clone(),
            bioc_version: bioc_version.map(|v| v.to_string()),
            snapshot: fixed_snapshot(repo).map(|s| s.to_string()),
            latest: false,
        }),
        _ => None,
    }
}

/// The snapshot of a PPM repository, if it is not `latest`.
fn fixed_snapshot(repo: &DetectedRepo) -> Option<&str> {
    repo.snapshot.as_deref().filter(|s| *s != "latest")
}

/// The URL of the source packages of a PPM repository: without the
/// `__linux__/<distro>` part, which serves Linux binaries instead.
fn ppm_source_url(repo: &DetectedRepo) -> String {
    match (&repo.ppm_base, &repo.ppm_repo) {
        (Some(base), Some(name)) => format!(
            "{}/{}/{}",
            base,
            name,
            repo.snapshot.as_deref().unwrap_or("latest")
        ),
        _ => repo.url.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::detect::PpmRepoInfo;
    use super::super::feed::{CranlikeProtocol, PkgRepo};
    use super::*;

    fn detected(url: &str, rtype: RepoType) -> DetectedRepo {
        DetectedRepo::new(url, rtype)
    }

    fn cranlike(name: &str, url: &str) -> PkgRepo {
        PkgRepo::Cranlike(CranlikeRepo::new(name, url))
    }

    fn feed_mirror(repos: &[PkgRepo]) -> Option<String> {
        match repos {
            [PkgRepo::Extended(f)] => f.mirror.clone(),
            _ => panic!("not one feed: {:?}", repos),
        }
    }

    #[test]
    fn test_cran() {
        let d = detected("https://cran.acme.com/", RepoType::Cran);
        let repos = repos_for("acme", &d, true, None);
        assert_eq!(repos, vec![PkgRepo::Extended(MetadataFeed::cran())]);
        assert_eq!(
            feed_mirror(&repos).as_deref(),
            Some("https://cran.acme.com")
        );

        assert_eq!(
            repos_for("acme", &d, false, None),
            vec![cranlike("acme", "https://cran.acme.com")]
        );
    }

    #[test]
    fn test_ppm_cran_own_metadata() {
        let mut d = detected("http://localhost:4242/cran/latest", RepoType::PpmCran);
        d.ppm_base = Some("http://localhost:4242".to_string());
        d.ppm_repo = Some("cran".to_string());
        d.metadata = Some("http://localhost:4242/cran".to_string());
        let repos = repos_for("ppm", &d, true, None);
        let [PkgRepo::Extended(feed)] = repos.as_slice() else {
            panic!("not one feed: {:?}", repos);
        };
        assert_eq!(feed.repo, RepoId::Cran);
        assert_eq!(
            feed.allpackages_url,
            "http://localhost:4242/cran/ALLPACKAGES.zst"
        );
        assert_eq!(feed.binaries_url, "http://localhost:4242/cran/binaries");
        assert_eq!(
            feed.mirror.as_deref(),
            Some("http://localhost:4242/cran/latest")
        );
        // The feed knows its repository, for the lock file.
        assert_eq!(feed.name.as_deref(), Some("ppm"));
    }

    #[test]
    fn test_ppm_cran_offline() {
        let mut d = detected(
            "https://ppm.acme.com/cran/__linux__/jammy/latest",
            RepoType::PpmCranExtendedOffline,
        );
        d.ppm_base = Some("https://ppm.acme.com".to_string());
        d.ppm_repo = Some("cran".to_string());
        let repos = repos_for("acme", &d, true, None);
        let [PkgRepo::Extended(feed)] = repos.as_slice() else {
            panic!("not one feed: {:?}", repos);
        };
        assert_eq!(feed.repo, RepoId::Cran);
        assert_eq!(
            feed.allpackages_url,
            "https://ppm.acme.com/cran/latest/src/contrib/Meta/archive.rds"
        );
        assert_eq!(
            feed.mirror.as_deref(),
            Some("https://ppm.acme.com/cran/latest")
        );
        assert_eq!(feed.name.as_deref(), Some("acme"));
        let source = feed.offline.as_ref().unwrap();
        assert_eq!(source.ppm_base, "https://ppm.acme.com");
        assert_eq!(source.ppm_repo, "cran");

        // It replaces the default CRAN feed.
        let all = PkgRepo::one_cran_feed(vec![
            PkgRepo::Extended(MetadataFeed::cran()),
            repos[0].clone(),
        ]);
        assert_eq!(all, repos);

        // Without the extended metadata it is the PACKAGES files.
        assert_eq!(
            repos_for("acme", &d, false, None),
            vec![cranlike(
                "acme",
                "https://ppm.acme.com/cran/__linux__/jammy/latest"
            )]
        );
    }

    #[test]
    fn test_ppm_cran() {
        let mut d = detected(
            "https://p3m.dev/cran/__linux__/jammy/latest",
            RepoType::PpmCran,
        );
        d.ppm_base = Some("https://p3m.dev".to_string());
        d.ppm_repo = Some("cran".to_string());
        d.distro = Some("jammy".to_string());
        d.snapshot = Some("latest".to_string());
        let repos = repos_for("p3m", &d, true, None);
        assert_eq!(
            feed_mirror(&repos).as_deref(),
            Some("https://p3m.dev/cran/latest")
        );

        // No snapshot is `latest`.
        d.snapshot = None;
        let repos = repos_for("p3m", &d, true, None);
        assert_eq!(
            feed_mirror(&repos).as_deref(),
            Some("https://p3m.dev/cran/latest")
        );

        // Without the extended metadata the Linux binaries are kept.
        assert_eq!(
            repos_for("p3m", &d, false, None),
            vec![cranlike(
                "p3m",
                "https://p3m.dev/cran/__linux__/jammy/latest"
            )]
        );
    }

    fn feed_files(repos: &[PkgRepo]) -> Option<String> {
        match repos {
            [PkgRepo::Extended(f)] => f.files.clone(),
            _ => panic!("not one feed: {:?}", repos),
        }
    }

    /// The package files of the P3M feeds come from the configured
    /// repository if it is on a private Package Manager instance, and from
    /// `p3m.dev` otherwise.
    #[test]
    fn test_p3m_feed_files() {
        let ppm = |base: &str, repo: &str, rtype: RepoType| {
            let mut d = detected(&format!("{}/{}/latest", base, repo), rtype);
            d.ppm_base = Some(base.to_string());
            d.ppm_repo = Some(repo.to_string());
            d.snapshot = Some("latest".to_string());
            d
        };

        let d = ppm("https://ppm.acme.com", "cran-mirror", RepoType::PpmCran);
        let repos = repos_for("acme", &d, true, None);
        assert_eq!(repos, vec![PkgRepo::Extended(MetadataFeed::cran())]);
        assert_eq!(
            feed_files(&repos).as_deref(),
            Some("https://ppm.acme.com/cran-mirror")
        );

        let d = ppm("https://ppm.acme.com", "bioc", RepoType::PpmBioc);
        let repos = repos_for("acme", &d, true, Some("3.22"));
        assert_eq!(repos, vec![PkgRepo::Extended(MetadataFeed::bioc("3.22"))]);
        assert_eq!(
            feed_files(&repos).as_deref(),
            Some("https://ppm.acme.com/bioc")
        );

        // Public Package Manager, CRAN and Bioconductor mirrors: p3m.dev.
        let d = ppm("https://p3m.dev", "cran", RepoType::PpmCran);
        assert_eq!(feed_files(&repos_for("p3m", &d, true, None)), None);
        let d = ppm("https://packagemanager.posit.co", "cran", RepoType::PpmCran);
        assert_eq!(feed_files(&repos_for("p3m", &d, true, None)), None);
        let d = ppm("https://p3m.dev", "bioconductor", RepoType::PpmBioc);
        assert_eq!(feed_files(&repos_for("p3m", &d, true, Some("3.22"))), None);
        let d = detected("https://cran.acme.com", RepoType::Cran);
        assert_eq!(feed_files(&repos_for("acme", &d, true, None)), None);
        let d = detected("https://bioconductor.org", RepoType::Bioc);
        assert_eq!(feed_files(&repos_for("bioc", &d, true, Some("3.22"))), None);

        // A repository with its own metadata is not a P3M feed.
        let mut d = ppm("https://ppm.acme.com", "cran", RepoType::PpmCran);
        d.metadata = Some("https://ppm.acme.com/cran".to_string());
        assert_eq!(feed_files(&repos_for("acme", &d, true, None)), None);
    }

    #[test]
    fn test_bioc_root() {
        let d = detected("https://bioconductor.org", RepoType::Bioc);
        assert_eq!(
            repos_for("bioc", &d, true, Some("3.22")),
            vec![PkgRepo::Extended(MetadataFeed::bioc("3.22"))]
        );
        assert_eq!(repos_for("bioc", &d, true, None), vec![]);

        let repos = repos_for("bioc", &d, false, Some("3.22"));
        assert_eq!(repos.len(), 5);
        assert_eq!(
            repos[1],
            cranlike(
                "BioCann",
                "https://bioconductor.org/packages/3.22/data/annotation"
            )
        );

        // A fixed version in the URL wins over the target's.
        let mut d = detected("https://bioconductor.org/packages/3.20", RepoType::Bioc);
        d.bioc_version = Some("3.20".to_string());
        assert_eq!(
            repos_for("bioc", &d, true, Some("3.22")),
            vec![PkgRepo::Extended(MetadataFeed::bioc("3.20"))]
        );
        assert_eq!(
            repos_for("bioc", &d, false, Some("3.22"))[0],
            cranlike("BioCsoft", "https://bioconductor.org/packages/3.20/bioc")
        );
    }

    #[test]
    fn test_bioc_subrepo() {
        let mut d = detected(
            "https://bioconductor.org/packages/3.22/bioc",
            RepoType::Bioc,
        );
        d.bioc_version = Some("3.22".to_string());
        d.bioc_subrepo = Some("bioc".to_string());
        assert_eq!(
            repos_for("BioCsoft", &d, true, Some("3.22")),
            vec![cranlike(
                "BioCsoft",
                "https://bioconductor.org/packages/3.22/bioc"
            )]
        );

        let mut d = detected(
            "https://p3m.dev/bioconductor/latest/packages/3.22/bioc",
            RepoType::PpmBioc,
        );
        d.bioc_subrepo = Some("bioc".to_string());
        assert_eq!(repos_for("b", &d, true, Some("3.22")).len(), 1);
        assert!(matches!(
            repos_for("b", &d, true, Some("3.22"))[0],
            PkgRepo::Cranlike(_)
        ));
    }

    #[test]
    fn test_ppm_bioc_offline() {
        let mut d = detected(
            "https://ppm.acme.com/bioconductor/__linux__/noble/latest",
            RepoType::PpmBiocExtendedOffline,
        );
        d.ppm_base = Some("https://ppm.acme.com".to_string());
        d.ppm_repo = Some("bioconductor".to_string());
        let repos = repos_for("acme-bioc", &d, true, Some("3.22"));
        let [PkgRepo::Extended(feed)] = repos.as_slice() else {
            panic!("not one feed: {:?}", repos);
        };
        assert_eq!(feed.repo, RepoId::Bioc("3.22".to_string()));
        assert_eq!(
            feed.allpackages_url,
            "https://ppm.acme.com/bioconductor/latest/packages/3.22/bioc/src/contrib/Meta/archive.rds"
        );
        assert_eq!(feed.mirror, None);
        assert_eq!(feed.name.as_deref(), Some("acme-bioc"));
        let source = feed.offline.as_ref().unwrap();
        assert_eq!(source.ppm_repo, "bioconductor");
        assert_eq!(source.bioc_version.as_deref(), Some("3.22"));

        // A release in the URL wins over the target's.
        let mut r = d.clone();
        r.bioc_version = Some("3.21".to_string());
        let repos = repos_for("acme-bioc", &r, true, Some("3.22"));
        assert!(matches!(&repos[..], [PkgRepo::Extended(f)]
            if f.repo == RepoId::Bioc("3.21".to_string())));

        // No release for the target: no repositories.
        assert_eq!(repos_for("acme-bioc", &d, true, None), vec![]);

        // Without the extended metadata it is the PACKAGES files.
        let plain = repos_for("acme-bioc", &d, false, Some("3.22"));
        assert_eq!(plain.len(), BIOC_SUBREPOS.len());
        assert_eq!(
            plain[0],
            cranlike(
                "BioCsoft",
                "https://ppm.acme.com/bioconductor/__linux__/noble/latest/packages/3.22/bioc"
            )
        );
    }

    fn curated(base: &str, repo: &str, bioc: Option<&str>) -> CuratedRepo {
        CuratedRepo {
            base: base.to_string(),
            repo: repo.to_string(),
            bioc_version: bioc.map(|v| v.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn test_ppm_mixed_cran() {
        let url = "http://localhost:4242/all/__linux__/noble/latest";
        let mut d = detected(url, RepoType::PpmMixedCranExternal);
        d.ppm_base = Some("http://localhost:4242".to_string());
        d.ppm_repo = Some("all".to_string());
        let repos = repos_for("all", &d, true, None);
        // CRAN's feed, filtered to the versions of the repository at
        // `latest`, then the repository itself, through the PPM API.
        let [PkgRepo::Extended(feed), PkgRepo::Cranlike(rest)] = repos.as_slice() else {
            panic!("not a feed and a repository: {:?}", repos);
        };
        assert_eq!(feed.repo, RepoId::Cran);
        assert_eq!(feed.allpackages_url, MetadataFeed::cran().allpackages_url);
        let mut want = curated("http://localhost:4242", "all", None);
        want.latest = true;
        assert_eq!(feed.curated, Some(Box::new(want)));
        assert_eq!(feed.name.as_deref(), Some("all"));
        assert_eq!(rest.name, "all");
        assert_eq!(rest.url, url);
        assert_eq!(rest.protocol, CranlikeProtocol::PpmApi);
        let ppm = rest.ppm.as_ref().unwrap();
        assert!(ppm.is_mixed());
        assert_eq!(ppm.base, "http://localhost:4242");
        assert_eq!(ppm.repo, "all");

        assert_eq!(
            repos_for("all", &d, false, None),
            vec![cranlike("all", url)]
        );

        // Without CRAN's extended metadata: the feed that rig builds itself,
        // at `latest`, with only the versions of the repository.
        d.repo_type = RepoType::PpmMixedCranExtendedOffline;
        let repos = repos_for("all", &d, true, None);
        let [PkgRepo::Extended(feed)] = repos.as_slice() else {
            panic!("not one feed: {:?}", repos);
        };
        assert_eq!(feed.repo, RepoId::Cran);
        assert_eq!(feed.curated, None);
        assert_eq!(
            feed.mirror.as_deref(),
            Some("http://localhost:4242/all/latest")
        );
        let source = feed.offline.as_ref().unwrap();
        assert!(source.mixed);
        assert!(!source.curated);
        assert!(source.own_versions_only());
        assert!(source.curated_repo().latest);
        assert_eq!(
            *feed,
            MetadataFeed::offline_mixed("http://localhost:4242", "all")
        );
        assert_eq!(
            repos_for("all", &d, false, None),
            vec![cranlike("all", url)]
        );
    }

    #[test]
    fn test_ppm_curated() {
        let mut d = detected(
            "http://localhost:4242/curated-cran/latest",
            RepoType::PpmCuratedCranExternal,
        );
        d.ppm_base = Some("http://localhost:4242".to_string());
        d.ppm_repo = Some("curated-cran".to_string());
        let repos = repos_for("cur", &d, true, None);
        let [PkgRepo::Extended(feed)] = repos.as_slice() else {
            panic!("not one feed: {:?}", repos);
        };
        assert_eq!(feed.repo, RepoId::Cran);
        assert_eq!(feed.allpackages_url, MetadataFeed::cran().allpackages_url);
        assert_eq!(
            feed.curated,
            Some(Box::new(curated(
                "http://localhost:4242",
                "curated-cran",
                None
            )))
        );
        assert_eq!(
            feed.files.as_deref(),
            Some("http://localhost:4242/curated-cran")
        );
        assert_eq!(feed.name.as_deref(), Some("cur"));
        assert_eq!(
            repos_for("cur", &d, false, None),
            vec![cranlike("cur", "http://localhost:4242/curated-cran/latest")]
        );

        let mut d = detected(
            "http://localhost:4242/curated-bioc/latest",
            RepoType::PpmCuratedBiocExternal,
        );
        d.ppm_base = Some("http://localhost:4242".to_string());
        d.ppm_repo = Some("curated-bioc".to_string());
        let repos = repos_for("cb", &d, true, Some("3.23"));
        let [PkgRepo::Extended(feed)] = repos.as_slice() else {
            panic!("not one feed: {:?}", repos);
        };
        assert_eq!(feed.repo, RepoId::Bioc("3.23".to_string()));
        assert_eq!(
            feed.curated,
            Some(Box::new(curated(
                "http://localhost:4242",
                "curated-bioc",
                Some("3.23")
            )))
        );
        assert_eq!(repos_for("cb", &d, true, None), vec![]);

        // Without the external metadata: the feeds that rig builds itself.
        let mut d = detected(
            "http://localhost:4242/curated-cran/latest",
            RepoType::PpmCuratedCranExtendedOffline,
        );
        d.ppm_base = Some("http://localhost:4242".to_string());
        d.ppm_repo = Some("curated-cran".to_string());
        let repos = repos_for("cur", &d, true, None);
        let [PkgRepo::Extended(feed)] = repos.as_slice() else {
            panic!("not one feed: {:?}", repos);
        };
        assert_eq!(feed.repo, RepoId::Cran);
        assert_eq!(feed.curated, None);
        assert_eq!(feed.mirror, None);
        let source = feed.offline.as_ref().unwrap();
        assert!(source.curated);
        assert_eq!(source.ppm_repo, "curated-cran");
        assert_eq!(
            *feed,
            MetadataFeed::offline_curated("http://localhost:4242", "curated-cran", None, None)
        );
        assert_eq!(
            repos_for("cur", &d, false, None),
            vec![cranlike("cur", "http://localhost:4242/curated-cran/latest")]
        );

        let mut d = detected(
            "http://localhost:4242/curated-bioc/latest",
            RepoType::PpmCuratedBiocExtendedOffline,
        );
        d.ppm_base = Some("http://localhost:4242".to_string());
        d.ppm_repo = Some("curated-bioc".to_string());
        let repos = repos_for("cb", &d, true, Some("3.23"));
        let [PkgRepo::Extended(feed)] = repos.as_slice() else {
            panic!("not one feed: {:?}", repos);
        };
        assert_eq!(feed.repo, RepoId::Bioc("3.23".to_string()));
        let source = feed.offline.as_ref().unwrap();
        assert!(source.curated);
        assert_eq!(source.bioc_version.as_deref(), Some("3.23"));
        assert_eq!(
            repos_for("cb", &d, false, Some("3.23")).len(),
            BIOC_SUBREPOS.len()
        );
        assert_eq!(
            repos_for("cb", &d, false, Some("3.23")).len(),
            BIOC_SUBREPOS.len()
        );
    }

    #[test]
    fn test_ppm_bioc() {
        let d = detected("https://p3m.dev/bioconductor/latest", RepoType::PpmBioc);
        assert_eq!(
            repos_for("pb", &d, true, Some("3.22")),
            vec![PkgRepo::Extended(MetadataFeed::bioc("3.22"))]
        );
        assert_eq!(
            repos_for("pb", &d, false, Some("3.22"))[0],
            cranlike(
                "BioCsoft",
                "https://p3m.dev/bioconductor/latest/packages/3.22/bioc"
            )
        );
    }

    #[test]
    fn test_extended() {
        let mut d = detected("https://ppm.r-pkg.org/v1", RepoType::Extended);
        d.extended_flavor = Some("cran".to_string());
        assert_eq!(
            repos_for("x", &d, true, None),
            vec![PkgRepo::Extended(MetadataFeed::cran())]
        );
        // `extend` does not matter, this is the extended metadata itself.
        assert_eq!(repos_for("x", &d, false, None).len(), 1);

        let mut d = detected("https://ppm-bioc.r-pkg.org/v1", RepoType::Extended);
        d.extended_flavor = Some("bioc".to_string());
        assert_eq!(
            repos_for("x", &d, true, Some("3.22")),
            vec![PkgRepo::Extended(MetadataFeed::bioc("3.22"))]
        );
        assert_eq!(repos_for("x", &d, true, None), vec![]);

        let mut d = detected("https://ppm-bioc.r-pkg.org/v1/3.21", RepoType::Extended);
        d.extended_flavor = Some("bioc".to_string());
        d.bioc_version = Some("3.21".to_string());
        assert_eq!(
            repos_for("x", &d, true, Some("3.22")),
            vec![PkgRepo::Extended(MetadataFeed::bioc("3.21"))]
        );
    }

    #[test]
    fn test_r_universe() {
        let d = detected("https://r-lib.r-universe.dev", RepoType::RUniverse);
        match repos_for("rlib", &d, true, None).as_slice() {
            [PkgRepo::Cranlike(r)] => {
                assert_eq!(r.url, "https://r-lib.r-universe.dev");
                assert_eq!(r.protocol, CranlikeProtocol::RUniverse);
            }
            other => panic!("{:?}", other),
        }
    }

    #[test]
    fn test_plain_cranlike() {
        for rtype in [
            RepoType::PpmOther,
            RepoType::PpmSnapshot,
            RepoType::CranLike,
        ] {
            let d = detected("https://x.org/repo", rtype);
            assert_eq!(
                repos_for("x", &d, true, None),
                vec![cranlike("x", "https://x.org/repo")]
            );
        }
    }

    #[test]
    fn test_ppm_api_repos() {
        for (rtype, kind) in [(RepoType::PpmGit, "git"), (RepoType::PpmLocal, "local")] {
            let mut d = detected("http://localhost:4242/local/latest", rtype);
            d.ppm_base = Some("http://localhost:4242".to_string());
            d.ppm_repo = Some("local".to_string());
            d.snapshot = Some("latest".to_string());
            match repos_for("local", &d, true, None).as_slice() {
                [PkgRepo::Cranlike(r)] => {
                    assert_eq!(r.url, "http://localhost:4242/local/latest");
                    assert_eq!(r.protocol, CranlikeProtocol::PpmApi);
                    let ppm = r.ppm.as_ref().unwrap();
                    assert_eq!(ppm.base, "http://localhost:4242");
                    assert_eq!(ppm.repo, "local");
                    assert_eq!(ppm.kind, kind);
                }
                other => panic!("{:?}", other),
            }

            // A dated snapshot, or no extended metadata, is plain.
            let mut snap = d.clone();
            snap.snapshot = Some("2026-11-27".to_string());
            assert_eq!(
                repos_for("local", &snap, true, None),
                vec![cranlike("local", "http://localhost:4242/local/latest")]
            );
            assert_eq!(
                repos_for("local", &d, false, None),
                vec![cranlike("local", "http://localhost:4242/local/latest")]
            );
        }
    }

    #[test]
    fn test_ppm_root() {
        let info = |name: &str, rtype: RepoType, hidden: bool| PpmRepoInfo {
            name: name.to_string(),
            ppm_type: "R".to_string(),
            hidden,
            repo_type: rtype,
            extensible: false,
            metadata: None,
            url: format!("https://p3m.dev/{}/latest", name),
            guessed: false,
        };
        let mut d = detected("https://p3m.dev", RepoType::Ppm);
        let mut all = info("all", RepoType::PpmCran, false);
        all.metadata = Some("https://p3m.dev/all".to_string());
        d.ppm_repos = vec![
            info("hidden", RepoType::PpmOther, true),
            all,
            info("bioconductor", RepoType::PpmBioc, false),
            info("cran", RepoType::PpmCran, false),
            info("internal", RepoType::PpmOther, false),
        ];
        let repos = repos_for("p3m", &d, true, Some("3.22"));
        assert_eq!(
            repos,
            vec![
                // A repository with CRAN and other sources, with its own
                // metadata.
                PkgRepo::Extended(MetadataFeed::at(RepoId::Cran, "https://p3m.dev/all")),
                PkgRepo::Extended(MetadataFeed::bioc("3.22")),
                PkgRepo::Extended(MetadataFeed::cran()),
                cranlike("p3m/internal", "https://p3m.dev/internal/latest"),
            ]
        );
        assert_eq!(
            feed_mirror(&repos[0..1]).as_deref(),
            Some("https://p3m.dev/all/latest")
        );
        assert_eq!(
            feed_mirror(&repos[2..3]).as_deref(),
            Some("https://p3m.dev/cran/latest")
        );
        let PkgRepo::Extended(all) = &repos[0] else {
            panic!("not a feed: {:?}", repos[0]);
        };
        assert_eq!(all.name.as_deref(), Some("p3m/all"));

        // Each repository of the root asks its own PPM repository about
        // vulnerabilities.
        let keys: Vec<Option<String>> = repos.iter().map(|r| r.vulns().map(|s| s.key())).collect();
        assert_eq!(
            keys,
            vec![
                Some("https://p3m.dev/__api__/repos/all/vulns".to_string()),
                Some(
                    "https://p3m.dev/__api__/repos/bioconductor/vulns?bioc_version=3.22"
                        .to_string()
                ),
                Some("https://p3m.dev/__api__/repos/cran/vulns".to_string()),
                Some("https://p3m.dev/__api__/repos/internal/vulns".to_string()),
            ]
        );
    }

    #[test]
    fn test_vuln_sources() {
        let key = |repos: Vec<PkgRepo>| -> Vec<Option<String>> {
            repos.iter().map(|r| r.vulns().map(|s| s.key())).collect()
        };
        let public_cran = Some("https://p3m.dev/__api__/repos/cran/vulns".to_string());

        // A CRAN mirror uses the public P3M instance, with or without the
        // extended metadata.
        let d = detected("https://cran.acme.com", RepoType::Cran);
        assert_eq!(
            key(repos_for("acme", &d, true, None)),
            vec![public_cran.clone()]
        );
        assert_eq!(
            key(repos_for("acme", &d, false, None)),
            vec![public_cran.clone()]
        );

        // A private PPM repository uses its own repository, also for a
        // snapshot and for other repositories.
        for rtype in [
            RepoType::PpmCran,
            RepoType::PpmCranExtendedOffline,
            RepoType::PpmCuratedCranExternal,
            RepoType::PpmOther,
            RepoType::PpmSnapshot,
        ] {
            let mut d = detected("https://ppm.acme.com/cran/2026-01-01", rtype);
            d.ppm_base = Some("https://ppm.acme.com".to_string());
            d.ppm_repo = Some("cran".to_string());
            d.snapshot = Some("2026-01-01".to_string());
            assert_eq!(
                key(repos_for("acme", &d, true, None)),
                vec![Some(
                    "https://ppm.acme.com/__api__/repos/cran/vulns".to_string()
                )],
                "{:?}",
                rtype
            );
        }

        // A PPM Bioconductor repository needs the Bioconductor release.
        let mut d = detected("https://ppm.acme.com/bioc/latest", RepoType::PpmBioc);
        d.ppm_base = Some("https://ppm.acme.com".to_string());
        d.ppm_repo = Some("bioc".to_string());
        assert_eq!(
            key(repos_for("bioc", &d, true, Some("3.22"))),
            vec![Some(
                "https://ppm.acme.com/__api__/repos/bioc/vulns?bioc_version=3.22".to_string()
            )]
        );

        // A Bioconductor mirror uses the public P3M instance.
        let d = detected("https://bioconductor.org", RepoType::Bioc);
        let bioc = key(repos_for("bioc", &d, false, Some("3.22")));
        assert_eq!(bioc.len(), BIOC_SUBREPOS.len());
        assert!(bioc.iter().all(|k| k.as_deref()
            == Some("https://p3m.dev/__api__/repos/bioconductor/vulns?bioc_version=3.22")));

        // Git and local PPM repositories and r-universe have none.
        let mut d = detected("https://ppm.acme.com/git/latest", RepoType::PpmGit);
        d.ppm_base = Some("https://ppm.acme.com".to_string());
        d.ppm_repo = Some("git".to_string());
        d.snapshot = Some("latest".to_string());
        assert_eq!(key(repos_for("git", &d, true, None)), vec![None]);
        let d = detected("https://r-lib.r-universe.dev", RepoType::RUniverse);
        assert_eq!(key(repos_for("rlib", &d, true, None)), vec![None]);

        // A default feed, not from `repos_for`, uses the public instance.
        assert_eq!(
            key(vec![PkgRepo::Extended(MetadataFeed::cran())]),
            vec![public_cran]
        );
    }

    #[test]
    fn test_block_sources() {
        let key = |repos: Vec<PkgRepo>| -> Vec<Option<String>> {
            repos.iter().map(|r| r.blocks().map(|s| s.key())).collect()
        };
        let ppm = |url: &str, rtype: RepoType, name: &str| {
            let mut d = detected(url, rtype);
            d.ppm_base = Some("https://ppm.acme.com".to_string());
            d.ppm_repo = Some(name.to_string());
            d.snapshot = Some("latest".to_string());
            d
        };

        // Every repository of a private PPM instance, also Git and local
        // ones.
        for rtype in [
            RepoType::PpmCran,
            RepoType::PpmCranExtendedOffline,
            RepoType::PpmCuratedCranExternal,
            RepoType::PpmCuratedCranExtendedOffline,
            RepoType::PpmOther,
            RepoType::PpmSnapshot,
            RepoType::PpmGit,
            RepoType::PpmLocal,
        ] {
            let d = ppm("https://ppm.acme.com/r/latest", rtype, "r");
            assert_eq!(
                key(repos_for("acme", &d, true, None)),
                vec![Some(
                    "https://ppm.acme.com/__api__/repos/r/blocks".to_string()
                )],
                "{:?}",
                rtype
            );
        }

        // A Bioconductor repository needs the Bioconductor release.
        let d = ppm(
            "https://ppm.acme.com/bioc/latest",
            RepoType::PpmBioc,
            "bioc",
        );
        assert_eq!(
            key(repos_for("bioc", &d, true, Some("3.22"))),
            vec![Some(
                "https://ppm.acme.com/__api__/repos/bioc/blocks?bioc_version=3.22".to_string()
            )]
        );

        // A CRAN repository with its own extended metadata has its blocks
        // there.
        let mut d = ppm(
            "https://ppm.acme.com/cran/latest",
            RepoType::PpmCran,
            "cran",
        );
        d.metadata = Some("https://ppm.acme.com/cran".to_string());
        assert_eq!(key(repos_for("acme", &d, true, None)), vec![None]);

        // The public P3M instance, mirrors and r-universe have none.
        let mut d = detected("https://p3m.dev/cran/latest", RepoType::PpmCran);
        d.ppm_base = Some("https://p3m.dev".to_string());
        d.ppm_repo = Some("cran".to_string());
        assert_eq!(key(repos_for("p3m", &d, true, None)), vec![None]);
        let d = detected("https://cran.acme.com", RepoType::Cran);
        assert_eq!(key(repos_for("acme", &d, true, None)), vec![None]);
        let d = detected("https://r-lib.r-universe.dev", RepoType::RUniverse);
        assert_eq!(key(repos_for("rlib", &d, true, None)), vec![None]);
        assert_eq!(
            key(vec![PkgRepo::Extended(MetadataFeed::cran())]),
            vec![None]
        );
    }
}
