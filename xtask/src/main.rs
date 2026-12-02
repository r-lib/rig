//! Dev-only build tasks for rig. Run with `cargo xtask <task>`.
//!
//! Tasks:
//!   fmt-help                  Rewrap the prose in src/help/*.md to 75 visible
//!                             columns (see `fmt_help.rs`)
//!   fmt-help --check          Verify src/help/*.md are wrapped (CI guard)
//!   gen-rvenv-shim            Rebuild the committed shim R packages in
//!                             src/data/rvenv-shim from src/data/rvenv-pkg
//!   gen-rvenv-shim --check    Verify they match the source (CI guard)
//!   gen-sysreqs-rules <dir>   Regenerate src/data/sysreqs-rules.json from an
//!                             r-system-requirements checkout
//!
//! The help prose for each command lives in `src/help/*.md`. `fmt-help`
//! rewraps it; the `rig-help` crate renders it to ANSI at build time.
//!
//! This crate is never part of the `rig` binary; it only runs when invoked
//! explicitly via `cargo xtask`.

mod fmt_help;
mod rvenv_shim;
mod sysreqs_rules;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("xtask crate has a parent directory")
        .to_path_buf()
}

fn help_dir() -> PathBuf {
    workspace_root().join("src/help")
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("fmt-help") => {
            let check = args[1..].iter().any(|a| a == "--check");
            fmt_help::fmt_help(&help_dir(), check)
        }
        Some("gen-rvenv-shim") => {
            let check = args[1..].iter().any(|a| a == "--check");
            rvenv_shim::gen_rvenv_shim(&workspace_root(), check)
        }
        Some("gen-sysreqs-rules") => match args.get(1) {
            Some(dir) => sysreqs_rules::gen_sysreqs_rules(&workspace_root(), Path::new(dir)),
            None => {
                eprintln!("Usage: cargo xtask gen-sysreqs-rules <r-system-requirements dir>");
                ExitCode::FAILURE
            }
        },
        other => {
            eprintln!(
                "unknown task: {}\n\nUsage:\n  cargo xtask fmt-help [--check]\n  \
                 cargo xtask gen-rvenv-shim [--check]\n  \
                 cargo xtask gen-sysreqs-rules <dir>",
                other.unwrap_or("(none)")
            );
            ExitCode::FAILURE
        }
    }
}
