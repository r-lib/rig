# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

**rig** is "The R Installation Manager" - a cross-platform CLI tool written in Rust that manages multiple R installations on macOS, Windows, and Linux. It allows users to install, remove, configure, and switch between different R versions.

## Installation Modes (user vs admin)

rig operates in one of two modes on all platforms, represented by the `Mode`
enum in `src/utils.rs`:

- **Admin mode** (the current default): R is installed system-wide and most
  operations need `sudo` / an administrator account. R goes into platform
  locations (`/opt/R` on Linux, `/Library/Frameworks/R.framework` on macOS,
  `C:\Program Files\R` on Windows) and quick links into `/usr/local/bin`
  (`C:\Program Files\R\bin` on Windows).
- **User mode**: rig installs everything into the user's home directory and
  never needs elevated privileges. R goes into `~/.local/share/rig/r`
  (`%APPDATA%\rig\data\r` on Windows) and quick links into `~/.local/bin`
  (`%USERPROFILE%\.local\bin` on Windows).

Mode resolution (`get_mode()` in `src/utils.rs`) checks, in order: the
`--user`/`--admin` global flags, the `RIG_MODE` environment variable, the
`mode` key in the rig config file, then defaults to admin. The mode is cached
after the first lookup.

Never hard-code mode-specific paths. Resolve directories through the helpers
in `src/utils.rs`, which are mode-aware and also honor override env vars /
config keys:

- `get_binary_dir()` — quick-link directory (`RIG_BINARY_DIR` / `binary-dir`).
- `get_r_install_dir()` — R installation root (`RIG_R_INSTALL_DIR` /
  `r-install-dir`).

`rig system user-mode` (`sc_system_user_mode` in `src/macos.rs`,
`src/linux.rs` and `src/windows/mod.rs`) switches an existing admin-mode setup
to user mode, reinstalls the R versions, and cleans up the admin-mode files.
The actual removal of the system-wide installations and links is delegated to
the hidden `rig system clean-admin-r` command, which self-escalates (`sudo` on
Unix, gsudo/UAC on Windows).

When editing docs or help text (`src/help/*.md`, the website under `website/`,
`README.md`), describe both modes; do not present admin-mode directories or the
`/usr/local/bin` binary location as the only behavior.

## CLI help text

Each command's help lives in one Markdown file, `src/help/<command-path>.md`
(e.g. `system-add-pak.md` for `rig system add-pak`). Within a file, the **lead
paragraph** before the first heading is the short summary (clap's `about`, shown
in `-h` and the parent command's subcommand list) and everything from the
`## Description` heading onward is the long help (`long_about`, shown in
`--help`). At build time, the build script of the `rig-help` workspace crate
(`rig-help/build.rs`, renderer in `rig-help/build/render.rs`) renders both
parts to colored ANSI `ABOUT_*` / `HELP_*` `&str` constants, which
`src/args.rs` imports (`use rig_help::*`) and passes to `.about(...)` /
`.long_about(...)`. rig depends on `rig-help` both as a normal and as a build
dependency, because `build.rs` includes `src/args.rs` to generate the shell
completions. Edit the Markdown, then run `make help`, which rewraps the prose
(`cargo xtask fmt-help`); the next `cargo build` picks up the change. The
renderer keeps the source line breaks, so
`fmt-help` fills paragraphs and list items to 75 visible columns (backticks,
link brackets and targets, and emphasis markers do not count; list
indentation does), and leaves headings, code blocks and tables alone. CI runs
`cargo xtask fmt-help --check` to catch unwrapped files. The same Markdown
files are consumed by `website/gen-cli-reference.sh` for the web reference.

You may use **Markdown links** in help files, e.g. to point at a guide page or
another command. The web CLI reference renders them as real links, while
`--help` shows only the link *text* (the ANSI renderer drops the URL). So
wrapping words that are already in the prose, e.g. `[user mode](...)`, adds a
link on the website without changing the terminal output at all —
the rendered help constants stay byte-for-byte identical. Because all help prose is
rendered inside `website/reference/`, write link targets relative to that
directory: `../<page>.qmd` for a guide page (e.g.
`../admin-vs-user-mode.qmd`, `../faq.qmd`, `../install.qmd`), `<cmd>.qmd` for a
sibling reference page, `#rig-<cmd>-<sub>` for an on-page anchor. (This does not
apply to clap flag/option help in `src/args.rs`, which is plain text on both the
terminal and the web.)

## Documentation website

The full user documentation is a Quarto website under `website/` (see
`website/_quarto.yml`). Prose lives in `website/_partials/*.md` (one markdown
file per section: `intro`, `features`, `known-issues`, `install`,
`macos-app`, `docker`, `faq`, `feedback`); the `.qmd` pages are thin wrappers
that `{{< include >}}` a partial. Edit the partials, not the rendered HTML.

- The site is **one level deep**: `index.qmd` (Get started — intro, quick
  start, features, known issues) plus the flat Guide pages
  (`install.qmd`, the tutorials — `tutorial.qmd` (hub), `tutorial-admin.qmd`,
  `tutorial-user.qmd`, `tutorial-migrate.qmd` —, `admin-vs-user-mode.qmd`,
  `pkg-guide.qmd`, `proj-guide.qmd`, `auth.qmd`, `scripts.qmd`,
  `macos-app.qmd`, `docker.qmd`,
  `faq.qmd`), `reference/index.qmd` and `news.qmd`. Do **not** add a
  further level of sub-pages. The one exception is the **generated** CLI
  reference: `reference/` holds one page per top-level rig command
  (`reference/<cmd>.qmd`, e.g. `add.qmd`, `system.qmd`), each with its
  subcommands as sections. These pages — and the `reference/_overview.md` /
  `reference/_toc.md` includes used by `reference/index.qmd` — are produced by
  `website/gen-cli-reference.sh` (run via `make cli-reference`, which `make
  docs` runs automatically). They carry a "Do not edit by hand" marker and are
  regenerated from the built `rig` binary's `--help` output; never hand-edit
  them, and don't list them individually in `_quarto.yml` (the sidebar picks
  them up with `auto: "reference/*.qmd"`).
- The layout is the uv-style three-column docs layout: a **permanent docked
  left sidebar** holds all navigation (a `Getting started` section that
  links to the `tutorial.qmd` hub and lists `Installing rig`, `As an R user`
  (`tutorial-user.qmd`), `As an R admin` (`tutorial-admin.qmd`) and
  `Migrating to user mode`; a `Guides` section with the other Guide pages;
  Reference; Changelog — see the
  `sidebar:` block in `_quarto.yml`), the content is in the middle, and the
  right-hand on-page TOC (`toc: true`) lists the current page's sections. The
  main navigation lives in the sidebar only; the top `navbar` is kept thin
  (search, GitHub link) so nav is not duplicated.
- The site has a light/dark theme toggle (`theme: { light: cosmo, dark:
  darkly }`). Shared cross-theme style overrides live in `website/theme.scss`
  (applied to both themes), e.g. pinning the navbar height.
- Cross-links between pages are `.qmd` links (e.g. `[FAQ](faq.qmd)`,
  `[list below](install.qmd#id-supported-linux-distributions)`).

- `README.md` is now an **ultra-minimal landing page** generated from
  `README.qmd` (which includes `website/_partials/intro.md` and
  `feedback.md`). It just describes rig and links to the website. Do **not**
  put full docs back in the README. Regenerate with `make readme`
  (`quarto render README.qmd --to gfm`).
- Build/preview the site with `make docs` / `make docs-preview` (or
  `quarto render website` / `quarto preview website`). No R or `cargo build`
  is needed — the content is static markdown.
- The site is deployed to the root of the GitHub Pages `gh-pages` branch on
  every push to the default branch, handled by `.github/workflows/docs.yml`.
- `website/news.qmd` includes the repo's `NEWS.md`; keep the changelog in
  `NEWS.md`. `website/reference/` holds the generated CLI reference.

## Build Commands

```bash
# Development build
cargo build

# Release build
cargo build --release

# Run tests
cargo test

# Format code
cargo fmt

# Lint code
cargo clippy
```

## Platform-Specific Builds (Makefile)

```bash
make macos                  # Build macOS packages (arm64 and x86_64)
make win                    # Build Windows installer
make linux                  # Build Linux packages (tar.gz, .deb, .rpm)
make linux-in-docker        # Build Linux packages in Docker
make clean                  # Clean build artifacts
```

## Testing

```bash
# Rust integration tests
cargo test

# Platform-specific shell tests (BATS)
bats tests/test-macos.sh
bats tests/test-linux.sh
bats tests/test-windows.sh

# Docker-based Linux tests
make linux-test-all
make linux-test-ubuntu-22.04  # or other distro names
```

## Architecture

### Platform Modules (Conditional Compilation)
The codebase uses `#[cfg(target_os = "...")]` for platform-specific code:
- `src/macos.rs` - macOS implementation
- `src/windows.rs` - Windows implementation
- `src/linux.rs` - Linux implementation

### Core Components
- `src/main.rs` - CLI entry point
- `src/lib.rs` - C API for macOS menu bar app (builds as `libriglib.a`)
- `src/args.rs` - Command-line argument parsing (clap)
- `src/common.rs` - Shared functionality across platforms

### Feature Modules
- `src/resolve.rs` - R version resolution (symbolic names like "release", "devel")
- `src/rversion.rs` - R version parsing
- `src/library.rs` - Package library management
- `src/repos.rs` - CRAN/PPM repository handling
- `src/download.rs` - HTTP downloads
- `src/alias.rs` - R version alias management
- `src/proj.rs` - Project dependency management
- `src/solver.rs` - Dependency solver (pubgrub algorithm)
- `src/dcf.rs` - DCF (DESCRIPTION) file parsing

### Utilities
- `src/escalate.rs` - Privilege escalation (sudo/admin)
- `src/config.rs` - Configuration management
- `src/run.rs` - Running R scripts
- `src/renv.rs` - renv integration

## Build Artifacts

The project produces two artifacts:
1. `rig` binary - the main CLI tool
2. `libriglib.a` static library - used by the macOS menu bar app

Shell completions (bash, zsh, fish, elvish, PowerShell) are auto-generated during build via `build.rs`.

`build.rs` also downloads the current CRAN and Bioconductor (3.10 and later)
`ALLPACKAGES.zst` metadata with `curl` and builds the compressed copy that
rig embeds (`src/repos/allpackages_embed/`), so a build needs network
access the first time. The downloads are cached in
`target/allpackages-download/`, shared by all builds, so later builds work
offline; set `RIG_ALLPACKAGES_REFRESH=1` (and touch a source file) or
`cargo clean` to download them again.

## Key Dependencies

- **clap** - CLI argument parsing
- **reqwest** - HTTP client (with rustls-tls)
- **tokio** - Async runtime
- **pubgrub** - Dependency solver algorithm
- **deb822-fast** - DCF/DESCRIPTION file parsing
- **duct** - External command execution
