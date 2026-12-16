//! The `--help` text of rig, rendered from `src/help/*.md` at build time by
//! `build.rs`. For each help file, `ABOUT_<NAME>` is the short summary (the
//! lead paragraph before the first heading) and `HELP_<NAME>` is the long
//! help (everything from the first heading on).

include!(concat!(env!("OUT_DIR"), "/help-generated.in"));

// The renderer runs in the build script, where its tests cannot run, so
// compile it here for `cargo test -p rig-help`.
#[cfg(test)]
#[allow(dead_code)]
#[path = "../build/render.rs"]
mod render;
