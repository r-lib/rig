//! The type of a repository, declared or detected.
//!
//! A declared type (`type = "..."` in the configuration) is used as is, with
//! the details that follow from the URL, see [`describe`]. Otherwise rig
//! detects the type, see [`detect_repo_type`], and caches the result in
//! `repo-types.json` in the cache directory, for [`CACHE_TTL`].

use std::collections::HashMap;
use std::error::Error;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use log::debug;
use serde::{Deserialize, Serialize};

use crate::output::OUTPUT;

use super::detect::{describe, detect_repo_type, DetectedRepo, RepoType};

/// How long a detected type is used before it is detected again.
pub const CACHE_TTL: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// How long a `ppm-cran-extended-offline`, `ppm-bioc-extended-offline`,
/// `ppm-curated-cran-extended-offline` or
/// `ppm-curated-bioc-extended-offline` type is used. Shorter than
/// [`CACHE_TTL`], so that rig goes back to the extended metadata soon after
/// it can be reached again.
pub const OFFLINE_CACHE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Version 2 knows about the own extended metadata of PPM CRAN repositories.
/// Version 3 has the format 1.x extended metadata URLs, e.g.
/// `https://ppm.r-pkg.org/v1`. Version 4 knows that a PPM repository with
/// CRAN and other sources, with its own extended metadata, is a CRAN
/// repository. Version 5 has the `ppm-cran-extended-offline` type.
/// Version 6 knows about PPM Git repositories, version 7 about PPM local
/// repositories. Version 8 has the `ppm-bioc-extended-offline` type.
/// Version 9 has the curated types, `ppm-curated-cran-external`,
/// `ppm-curated-bioc-external` and their offline versions. Version 10 keeps
/// curated repositories at a fixed transaction curated, and has their
/// `curated_mode`.
const CACHE_FILE: &str = "repo-types-10.json";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheEntry {
    /// Seconds since the epoch.
    detected_at: u64,
    repo: DetectedRepo,
}

type Cache = HashMap<String, CacheEntry>;

/// The repository at `url`, of type `declared` if that is given, detected
/// otherwise.
pub fn resolve_repo(url: &str, declared: Option<RepoType>) -> DetectedRepo {
    if let Some(rtype) = declared.filter(|t| !needs_detection(*t)) {
        return describe(url.trim().trim_end_matches('/'), rtype);
    }
    let path = match crate::cache::get_cache_dir() {
        Ok(dir) => Some(dir.join(CACHE_FILE)),
        Err(e) => {
            debug!("No cache directory for repository types: {}", e);
            None
        }
    };
    resolve_repo_with(url, declared, path.as_deref(), now(), |u| {
        detect_repo_type(u)
    })
}

/// Whether a declared type still needs detection, for the details that do
/// not follow from the URL: the repositories of a PPM root, whether a PPM
/// CRAN repository serves its own extended metadata, and whether the
/// extended metadata of a PPM CRAN, Bioconductor, curated or mixed repository
/// can be reached.
fn needs_detection(rtype: RepoType) -> bool {
    matches!(
        rtype,
        RepoType::Ppm
            | RepoType::PpmCran
            | RepoType::PpmBioc
            | RepoType::PpmCuratedCranExternal
            | RepoType::PpmCuratedBiocExternal
            | RepoType::PpmMixedCranExternal
    )
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// [`resolve_repo`] with the cache file at `cache` (none if `None`), the time
/// `now`, and the detection `detect`, for testing.
fn resolve_repo_with<F>(
    url: &str,
    declared: Option<RepoType>,
    cache: Option<&Path>,
    now: u64,
    detect: F,
) -> DetectedRepo
where
    F: Fn(&str) -> Result<DetectedRepo, Box<dyn Error>>,
{
    let url = url.trim().trim_end_matches('/');
    match declared {
        // The repositories of a PPM root are only known from its API.
        Some(RepoType::Ppm) => {
            let detected = cached_or_detect(url, cache, now, &detect, true);
            if detected.repo_type == RepoType::Ppm {
                detected
            } else {
                OUTPUT.warn(&format!(
                    "Repository {} is not the root of a Posit Package Manager instance",
                    url
                ));
                describe(url, RepoType::Ppm)
            }
        }
        // A declared type is not checked, but the detection may find the
        // repository's own extended metadata, or that CRAN's extended
        // metadata cannot be reached.
        Some(RepoType::PpmCran) => {
            let detected = cached_or_detect(url, cache, now, &detect, false);
            if matches!(
                detected.repo_type,
                RepoType::PpmCran | RepoType::PpmCranExtendedOffline
            ) {
                detected
            } else {
                describe(url, RepoType::PpmCran)
            }
        }
        // The same for Bioconductor's extended metadata.
        Some(RepoType::PpmBioc) => {
            let detected = cached_or_detect(url, cache, now, &detect, false);
            if matches!(
                detected.repo_type,
                RepoType::PpmBioc | RepoType::PpmBiocExtendedOffline
            ) {
                detected
            } else {
                describe(url, RepoType::PpmBioc)
            }
        }
        // And for a curated or mixed repository, which needs one of them.
        Some(
            declared @ (RepoType::PpmCuratedCranExternal
            | RepoType::PpmCuratedBiocExternal
            | RepoType::PpmMixedCranExternal),
        ) => {
            let offline = match declared {
                RepoType::PpmCuratedCranExternal => RepoType::PpmCuratedCranExtendedOffline,
                RepoType::PpmMixedCranExternal => RepoType::PpmMixedCranExtendedOffline,
                _ => RepoType::PpmCuratedBiocExtendedOffline,
            };
            let detected = cached_or_detect(url, cache, now, &detect, false);
            if detected.repo_type == offline {
                detected
            } else {
                describe(url, declared)
            }
        }
        Some(rtype) => describe(url, rtype),
        None => cached_or_detect(url, cache, now, &detect, true),
    }
}

/// The cached or detected type of the repository at `url`. If the detection
/// fails, it is a CRAN-like repository, with a warning if `warn` is true.
fn cached_or_detect<F>(
    url: &str,
    cache: Option<&Path>,
    now: u64,
    detect: &F,
    warn: bool,
) -> DetectedRepo
where
    F: Fn(&str) -> Result<DetectedRepo, Box<dyn Error>>,
{
    let mut entries = cache.map(read_cache).unwrap_or_default();
    if let Some(entry) = entries.get(url) {
        if now.saturating_sub(entry.detected_at) < cache_ttl(&entry.repo).as_secs() {
            debug!("Type of repository {} from the cache", url);
            return entry.repo.clone();
        }
    }

    let repo = match detect(url) {
        Ok(repo) => repo,
        Err(e) => {
            if warn {
                OUTPUT.warn(&format!(
                    "Cannot detect the type of repository {}, using it as a CRAN-like \
                     repository: {}",
                    url, e
                ));
            } else {
                debug!("Cannot detect the type of repository {}: {}", url, e);
            }
            return DetectedRepo::new(url, RepoType::CranLike);
        }
    };

    // A repository that did not respond is not remembered, so it is detected
    // again next time.
    let unreachable = repo.repo_type == RepoType::CranLike && !repo.notes.is_empty();
    if let (Some(path), false) = (cache, unreachable) {
        entries.insert(
            url.to_string(),
            CacheEntry {
                detected_at: now,
                repo: repo.clone(),
            },
        );
        if let Err(e) = write_cache(path, &entries) {
            debug!("Cannot write {}: {}", path.display(), e);
        }
    }
    repo
}

/// How long the detected type of `repo` is used, see [`OFFLINE_CACHE_TTL`].
fn cache_ttl(repo: &DetectedRepo) -> Duration {
    let is_offline = |t: RepoType| {
        matches!(
            t,
            RepoType::PpmCranExtendedOffline
                | RepoType::PpmBiocExtendedOffline
                | RepoType::PpmCuratedCranExtendedOffline
                | RepoType::PpmCuratedBiocExtendedOffline
                | RepoType::PpmMixedCranExtendedOffline
        )
    };
    let offline =
        is_offline(repo.repo_type) || repo.ppm_repos.iter().any(|r| is_offline(r.repo_type));
    if offline {
        OFFLINE_CACHE_TTL
    } else {
        CACHE_TTL
    }
}

fn read_cache(path: &Path) -> Cache {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            debug!("Ignoring invalid {}: {}", path.display(), e);
            HashMap::new()
        }),
        Err(_) => HashMap::new(),
    }
}

fn write_cache(path: &Path, entries: &Cache) -> Result<(), Box<dyn Error>> {
    let bytes = serde_json::to_vec_pretty(entries)?;
    crate::utils::write_atomically(path, &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn detector(
        rtype: RepoType,
        calls: &Cell<u32>,
    ) -> impl Fn(&str) -> Result<DetectedRepo, Box<dyn Error>> + '_ {
        move |url| {
            calls.set(calls.get() + 1);
            Ok(DetectedRepo::new(url, rtype))
        }
    }

    #[test]
    fn declared_type_needs_no_detection() {
        let calls = Cell::new(0);
        let d = resolve_repo_with(
            "https://p3m.dev/all/latest/",
            Some(RepoType::PpmOther),
            None,
            0,
            detector(RepoType::CranLike, &calls),
        );
        assert_eq!(calls.get(), 0);
        assert_eq!(d.repo_type, RepoType::PpmOther);
        assert_eq!(d.ppm_repo.as_deref(), Some("all"));
    }

    #[test]
    fn declared_ppm_cran_is_detected_for_its_metadata() {
        let calls = Cell::new(0);
        let det = |url: &str| -> Result<DetectedRepo, Box<dyn Error>> {
            calls.set(calls.get() + 1);
            let mut d = describe(url, RepoType::PpmCran);
            d.metadata = Some("https://ppm.acme.com/cran".to_string());
            Ok(d)
        };
        let d = resolve_repo_with(
            "https://ppm.acme.com/cran/latest/",
            Some(RepoType::PpmCran),
            None,
            0,
            det,
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(d.metadata.as_deref(), Some("https://ppm.acme.com/cran"));

        // The declared type wins if the detection does not agree.
        let d = resolve_repo_with(
            "https://p3m.dev/cran/latest/",
            Some(RepoType::PpmCran),
            None,
            0,
            |_| Err("down".into()),
        );
        assert_eq!(d.repo_type, RepoType::PpmCran);
        assert_eq!(d.ppm_repo.as_deref(), Some("cran"));
    }

    #[test]
    fn offline_type_is_cached_for_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("types.json");
        let calls = Cell::new(0);
        let url = "https://ppm.acme.com/cran/latest";
        let det = detector(RepoType::PpmCranExtendedOffline, &calls);
        resolve_repo_with(url, None, Some(&path), 1000, &det);
        resolve_repo_with(url, None, Some(&path), 1000 + 23 * 3600, &det);
        assert_eq!(calls.get(), 1);
        // After a day it is detected again, CRAN's metadata may be back.
        resolve_repo_with(url, None, Some(&path), 1000 + 25 * 3600, &det);
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn declared_ppm_cran_may_be_offline() {
        let det = |url: &str| -> Result<DetectedRepo, Box<dyn Error>> {
            Ok(describe(url, RepoType::PpmCranExtendedOffline))
        };
        let d = resolve_repo_with(
            "https://ppm.acme.com/cran/latest",
            Some(RepoType::PpmCran),
            None,
            0,
            det,
        );
        assert_eq!(d.repo_type, RepoType::PpmCranExtendedOffline);
    }

    #[test]
    fn declared_ppm_bioc_may_be_offline() {
        let det = |url: &str| -> Result<DetectedRepo, Box<dyn Error>> {
            Ok(describe(url, RepoType::PpmBiocExtendedOffline))
        };
        let url = "https://ppm.acme.com/bioconductor/latest";
        let d = resolve_repo_with(url, Some(RepoType::PpmBioc), None, 0, det);
        assert_eq!(d.repo_type, RepoType::PpmBiocExtendedOffline);

        // Anything else detected keeps the declared type.
        let det = |url: &str| -> Result<DetectedRepo, Box<dyn Error>> {
            Ok(describe(url, RepoType::CranLike))
        };
        let d = resolve_repo_with(url, Some(RepoType::PpmBioc), None, 0, det);
        assert_eq!(d.repo_type, RepoType::PpmBioc);
    }

    #[test]
    fn declared_curated_may_be_offline() {
        for (declared, offline, url) in [
            (
                RepoType::PpmCuratedCranExternal,
                RepoType::PpmCuratedCranExtendedOffline,
                "https://ppm.acme.com/curated-cran/latest",
            ),
            (
                RepoType::PpmCuratedBiocExternal,
                RepoType::PpmCuratedBiocExtendedOffline,
                "https://ppm.acme.com/curated-bioc/latest",
            ),
            (
                RepoType::PpmMixedCranExternal,
                RepoType::PpmMixedCranExtendedOffline,
                "https://ppm.acme.com/all/latest",
            ),
        ] {
            let det = move |url: &str| -> Result<DetectedRepo, Box<dyn Error>> {
                Ok(describe(url, offline))
            };
            let d = resolve_repo_with(url, Some(declared), None, 0, det);
            assert_eq!(d.repo_type, offline);
            assert_eq!(d.ppm_repo.as_deref(), url.split('/').nth(3));

            // The online type, or anything else, keeps the declared type.
            let det = |url: &str| -> Result<DetectedRepo, Box<dyn Error>> {
                Ok(describe(url, RepoType::PpmOther))
            };
            let d = resolve_repo_with(url, Some(declared), None, 0, det);
            assert_eq!(d.repo_type, declared);
        }
    }

    #[test]
    fn curated_offline_type_is_cached_for_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("types.json");
        let calls = Cell::new(0);
        let url = "https://ppm.acme.com/curated-cran/latest";
        let det = detector(RepoType::PpmCuratedCranExtendedOffline, &calls);
        resolve_repo_with(url, None, Some(&path), 1000, &det);
        resolve_repo_with(url, None, Some(&path), 1000 + 23 * 3600, &det);
        assert_eq!(calls.get(), 1);
        resolve_repo_with(url, None, Some(&path), 1000 + 25 * 3600, &det);
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn bioc_offline_type_is_cached_for_a_day() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("types.json");
        let calls = Cell::new(0);
        let url = "https://ppm.acme.com/bioconductor/latest";
        let det = detector(RepoType::PpmBiocExtendedOffline, &calls);
        resolve_repo_with(url, None, Some(&path), 1000, &det);
        resolve_repo_with(url, None, Some(&path), 1000 + 23 * 3600, &det);
        assert_eq!(calls.get(), 1);
        resolve_repo_with(url, None, Some(&path), 1000 + 25 * 3600, &det);
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn detected_type_is_cached() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE_FILE);
        let calls = Cell::new(0);
        let det = detector(RepoType::Cran, &calls);

        let url = "https://cloud.r-project.org";
        let d = resolve_repo_with(url, None, Some(&path), 1000, &det);
        assert_eq!(d.repo_type, RepoType::Cran);
        assert_eq!(calls.get(), 1);
        assert!(path.exists());

        // From the cache, also with a trailing slash.
        let d = resolve_repo_with(
            "https://cloud.r-project.org/",
            None,
            Some(&path),
            2000,
            &det,
        );
        assert_eq!(d.repo_type, RepoType::Cran);
        assert_eq!(calls.get(), 1);

        // Too old.
        let later = 1000 + CACHE_TTL.as_secs();
        resolve_repo_with(url, None, Some(&path), later, &det);
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn unreachable_repos_are_not_cached() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE_FILE);
        let calls = Cell::new(0);
        let det = |url: &str| -> Result<DetectedRepo, Box<dyn Error>> {
            calls.set(calls.get() + 1);
            let mut d = DetectedRepo::new(url, RepoType::CranLike);
            d.notes
                .push("src/contrib/PACKAGES did not respond".to_string());
            Ok(d)
        };
        resolve_repo_with("https://down.org", None, Some(&path), 0, det);
        resolve_repo_with("https://down.org", None, Some(&path), 0, det);
        assert_eq!(calls.get(), 2);
    }

    #[test]
    fn detection_errors_give_cranlike() {
        let d = resolve_repo_with("https://p3m.dev/nope/latest", None, None, 0, |_| {
            Err("PPM has no repository called 'nope'".into())
        });
        assert_eq!(d.repo_type, RepoType::CranLike);
    }

    #[test]
    fn invalid_cache_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CACHE_FILE);
        std::fs::write(&path, "not json").unwrap();
        let calls = Cell::new(0);
        let d = resolve_repo_with(
            "https://x.org",
            None,
            Some(&path),
            0,
            detector(RepoType::Cran, &calls),
        );
        assert_eq!(d.repo_type, RepoType::Cran);
        assert_eq!(read_cache(&path).len(), 1);
    }

    #[test]
    fn declared_ppm_root_is_detected_for_its_repos() {
        let calls = Cell::new(0);
        let d = resolve_repo_with(
            "https://p3m.dev",
            Some(RepoType::Ppm),
            None,
            0,
            detector(RepoType::Ppm, &calls),
        );
        assert_eq!(calls.get(), 1);
        assert_eq!(d.repo_type, RepoType::Ppm);
    }
}
