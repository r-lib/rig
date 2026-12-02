//! A frozen copy of the ALLPACKAGES metadata of CRAN and of the
//! Bioconductor releases from 3.10, embedded in the rig binary.
//!
//! The plan is to only download the records that are newer than the embedded
//! data, instead of the full ALLPACKAGES files. rig does not use the data
//! yet.
//!
//! Compared to the downloaded ALLPACKAGES files, the embedded data has no
//! `SHA256` field, and it only has the `Id` field for packages that another
//! CRAN or Bioconductor package names in `LinkingTo`. `DownloadURL` is
//! rebuilt from the other fields, except for the few records where this is
//! not possible.
//!
//! The data also stores the last `# <timestamp>` comment of each
//! ALLPACKAGES file (`Embedded::timestamp`, and for Bioconductor
//! `Embedded::release_timestamps`), which says exactly which records are
//! embedded. Files without a timestamp comment get the time they were
//! downloaded.
//!
//! The build script (`build.rs`) downloads the current ALLPACKAGES files
//! and builds the data at build time, see `generate.rs`; `codec.rs` has the
//! format.

#![allow(dead_code)]

mod codec;
#[allow(unused_imports)]
pub use codec::{Embedded, Record};

static CRAN: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/allpackages-cran.bin"));
static BIOC: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/allpackages-bioc.bin"));

/// The embedded CRAN ALLPACKAGES data.
pub fn cran() -> Result<Embedded, String> {
    codec::decode(CRAN)
}

/// The embedded Bioconductor ALLPACKAGES data, all releases.
pub fn bioc() -> Result<Embedded, String> {
    codec::decode(BIOC)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find<'a>(data: &'a Embedded, pkg: &str, ver: &str) -> Vec<&'a Record> {
        data.records
            .iter()
            .filter(|r| r.package == pkg && r.version == ver)
            .collect()
    }

    #[test]
    fn embedded_cran() {
        let cran = cran().unwrap();
        assert!(cran.records.len() > 200_000);
        assert!(cran.cutoff.as_str() > "2026-01-01");
        let ts = cran.timestamp.as_deref().unwrap();
        assert_eq!(ts.len(), 19);
        assert!(ts.starts_with(cran.cutoff.as_str()));
        assert!(cran.release_timestamps.is_empty());

        let r = find(&cran, "AlgDesign", "1.0-1");
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].snapshot, "2017-10-10");
        assert_eq!(
            r[0].download_url,
            "2017-10-10/src/contrib/Archive/AlgDesign/AlgDesign_1.0-1.tar.gz"
        );
        assert_eq!(r[0].release, None);
        assert_eq!(r[0].id, None);
        assert!(r[0]
            .fields
            .iter()
            .any(|(k, v)| k == "License" && !v.is_empty()));

        let boot = find(&cran, "boot", "1.3-20");
        assert!(boot.iter().any(
            |r| r.download_url == "2017-12-06/src/contrib/3.5.0/Recommended/boot_1.3-20.tar.gz"
        ));

        let rcpp: Vec<_> = cran
            .records
            .iter()
            .filter(|r| r.package == "Rcpp")
            .collect();
        assert!(!rcpp.is_empty());
        assert!(rcpp
            .iter()
            .all(|r| r.id.as_ref().is_some_and(|id| id.len() == 64)));
    }

    #[test]
    fn embedded_bioc() {
        let bioc = bioc().unwrap();
        assert!(bioc.records.len() > 100_000);
        let releases: std::collections::BTreeSet<_> = bioc
            .records
            .iter()
            .map(|r| r.release.clone().unwrap())
            .collect();
        assert!(releases.contains("3.10"));
        assert!(releases.contains("3.24"));
        assert!(!releases.contains("3.9"));
        assert_eq!(bioc.timestamp, None);
        let stamped: std::collections::BTreeSet<_> =
            bioc.release_timestamps.keys().cloned().collect();
        assert_eq!(stamped, releases);
        let limma = bioc
            .records
            .iter()
            .find(|r| r.package == "limma" && r.release.as_deref() == Some("3.22"))
            .unwrap();
        assert!(limma
            .download_url
            .contains("/packages/3.22/bioc/src/contrib/limma_"));
    }
}
