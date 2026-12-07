//! A frozen copy of the ALLPACKAGES metadata of CRAN and of the
//! Bioconductor releases from 3.10, embedded in the rig binary.
//!
//! The data is used by `ppm-cran-extended-offline` and
//! `ppm-bioc-extended-offline` repositories, see [`crate::repos::offline`]. The plan is to also only download the records
//! that are newer than the embedded data, instead of the full ALLPACKAGES
//! files.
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
// Only part of the build script, but compiled here for its tests.
#[cfg(test)]
mod generate;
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

// The parsing and encoding are tested with a small fixture in `generate.rs`
// and `codec.rs`. These tests only check that the data embedded from the
// live download decodes, and is not empty or very old.
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_cran() {
        let cran = cran().unwrap();
        assert!(cran.records.len() > 200_000);
        assert!(cran.cutoff.as_str() > "2026-01-01");
        assert!(cran.timestamp.is_some());
    }

    #[test]
    fn embedded_bioc() {
        let bioc = bioc().unwrap();
        assert!(bioc.records.len() > 100_000);
        assert!(bioc
            .records
            .iter()
            .any(|r| r.release.as_deref() == Some("3.10")));
        assert!(!bioc.release_timestamps.is_empty());
    }
}
