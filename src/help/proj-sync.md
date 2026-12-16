Install the dependencies `rproj.lock` resolved

## Description

Bring an R project's environment in line with its `rproj.lock`: install the
resolved dependencies, and write the rest of the `.rvenv` layout.

rig looks for the project in the current directory and its parents, reads
its `rproj.lock` and installs the packages into the project library. If the
project has no `rproj.lock` yet, rig runs [`rig proj lock`](#rig-proj-lock) with its default
options first. Pass `--frozen` to fail instead, without touching `rproj.toml`
at all: every package `rproj.lock` lists already carries its own download
URL, and the lock file also records the repositories it was solved with, so
nothing but the lock file is needed to install from it. The one exception
is the project's own package, see below.

If `rproj.lock` exists, `rig proj sync` installs from it, even if `rproj.toml`
changed since. Pass `--locked` to fail instead if `rproj.lock` is missing or
out of date, see "Checking the lock file" in [`rig proj lock`](#rig-proj-lock). This is useful
in CI. `--locked` reads `rproj.toml`, so it does not work with `--frozen`.

A package of an r-universe repository is downloaded from r-universe, and
rig checks its sha256. If the file is gone, or r-universe built the package
again since the lock, rig builds the package from git, at the commit
`rproj.lock` records, see "Repositories" in [`rig proj lock`](#rig-proj-lock). This needs `git`,
and the tools to build the package from source.

`--with-repos` (`--index`) and `--without-repos` (`--no-index`) lock again first,
with the project's repositories changed, see "Repositories" in [`rig proj
lock`](#rig-proj-lock). They do not work with `--locked`.

With `--frozen`, `--with-repos` does not lock again, it only changes where
packages are downloaded from. Each item is `name=URL`, for a repository of
`rproj.lock`, e.g. `cran` or `bioc`. The packages of that repository are
downloaded from the new server, and not from the one in `rproj.lock`, e.g. on
a machine that can only reach an internal Package Manager:

```sh
rig proj sync --frozen --with-repos cran=https://ppm.example.com/cran/latest
```

The new server must serve the same kind of packages, as for `rig proj lock
--with-repos`, see "Repositories" in [`rig proj lock`](#rig-proj-lock), and it must have the
same files. A Posit Package Manager repository serves the same paths as the
public Package Manager, including dated snapshots and Linux binaries. A
CRAN or Bioconductor mirror has no snapshots, so source packages are
downloaded from its current and `Archive` directories, and macOS and Windows
binaries from its `bin` directory. A mirror has no Linux binaries, so a lock
file with Linux binaries needs a Package Manager URL. `rproj.lock` does not
change. `--without-repos` does not work with `--frozen`.

By default sync installs `[dependencies]` (`main`) plus the `dev` [dependency
group](#rig-proj-lock), and nothing else: no other `[dependency-groups.*]` table, and no
`[optional-dependencies.*]` extra. `--no-dev` leaves the `dev` group out too,
installing only `main`. Pass `--group <name>` (repeatable, or comma-separated)
to also install a specific named group, or `--all-groups` for every group the
project declares.

`--extra <name>` / `--all-extras` do the same for optional-dependency extras,
none of which are installed unless asked for.

Naming a group always wins over `--no-dev`, which only skips the `dev` group
that would otherwise be added automatically: `--no-dev --group dev` still
installs `dev`, and `--group dev` on its own is equivalent to the default. The
lock file records every group and extra each package belongs to, so this
selection works the same with or without `--frozen`.

`--max-concurrent` limits the number of simultaneous installations. It
defaults to the `concurrent-installs` [config](config.qmd) entry (`RIG_CONCURRENT_INSTALLS`),
which itself defaults to the number of CPU cores.

By default, sync also removes any package that is in the project library
but not selected for install by the flags above, e.g. one dropped from
`rproj.toml`, or a group/extra left out. This only ever removes packages that
are still in `rproj.lock` but not currently wanted -- nothing is removed just
because a group/extra selection changed since the last sync. Pass `--inexact`
to leave those packages alone instead.

Pass `--dry-run` to print what sync would install, remove or write, without
touching the R installation, the project library or `.rvenv`.

Pass `--check` to check that the project environment is in sync with
`rproj.lock`, without changing anything. It prints the same report as
`--dry-run`, and then exits with status 1 if sync would install, update or
remove a package, refresh `.rvenv`, or create `rproj.lock`. It exits with
status 0 if the environment is in sync, and with status 2 on any other
error, e.g. if there is no project in the current directory. Unlike [`rig
proj status`](#rig-proj-status), it looks at the packages that are actually in the project
library, so it also notices packages that were installed or removed by
hand. This is useful in CI, or to check that a project's installation is
still intact:

```sh
rig proj sync --frozen --check
```

`--check` does not work with `--exclude-newer`, `--with-repos` or
`--without-repos`, which would lock again first.

`--exclude-newer` runs [`rig proj lock`](#rig-proj-lock) with the same option first, even if
there is an `rproj.lock` already, to ignore CRAN package versions published
after a date. The existing lock is kept if it was solved with the same
cutoff. It cannot be combined with `--frozen`.

## System requirements

On Linux, many R packages need system libraries and tools, e.g. `libcurl` for
the curl package, and a source package needs their development files to
compile. A package lists these in the `SystemRequirements` field of its
`DESCRIPTION`. Before installing, rig matches this field against the
[r-system-requirements](https://github.com/r-hub/r-system-requirements) rules for your Linux distribution, checks which of
the needed OS packages are installed already, and installs the missing ones
with the distribution's package manager (`apt-get`, `dnf`, `yum`, `zypper` or `apk`).

This is only needed for source packages and for binaries built for one
distribution. A `manylinux` binary has its libraries built in, so rig does
not look at its system requirements. On macOS and Windows there are no
system requirements to install.

rig installs the OS packages itself if it runs as `root`, or if `sudo` works
without a password. Otherwise it prints the commands that would install
them, and carries on: the R packages may still install, and if one fails,
rig names the system packages it was missing. This is the same in [admin
mode and in user mode](../admin-vs-user-mode.qmd): OS packages always need administrator rights, even
if rig does not need them for anything else.

`--no-sysreqs` turns this off for one run, and `--sysreqs` turns it on even if
the `sysreqs` [config](config.qmd) entry turns it off. With `--dry-run`, rig shows the
missing OS packages and the commands, and installs nothing. Set the `sysreqs`
[config](config.qmd) entry to `print` to always only show them. See [`rig config`](config.qmd) for the
`sysreqs`, `sysreqs-sudo`, `sysreqs-update` and `sysreqs-rules-url` entries.

## The project's own package

If the project's `type` is `"package"`, [`rig proj lock`](#rig-proj-lock) records the project
itself in `rproj.lock`, and sync installs it into the project library from
the project directory, the same way it installs a `path` dependency. Sync
updates an automatically generated `DESCRIPTION` at the project root from
`rproj.toml` first, same as [`rig proj export`](#rig-proj-export) would.

Pass `--no-install-project` (or its alias, `--no-install-self`) to leave it
out. It still gets installed if another package in the wanted set actually
depends on it by name.

## Centralizing the project library

The project library defaults to `.rvenv/lib`, inside the project. Set the
`RIG_PROJ_LIBRARY_ROOT` environment variable, or the `proj-library-root`
[configuration entry](config.qmd), to a directory to centralize every project's library
under it instead, one subdirectory per project. `rig system dirs
--library-root` reports the effective root, or that none is set.

When the library is centralized, sync still leaves a symlink at `.rvenv/lib`
pointing at the real location, so anything that expects a library there
keeps working.

## The R version

The lock file records the R version its solve is valid for, and that is the
R rig installs the packages with. It has to be that very version: another
patch release of the same minor version would run the packages, but it is
not the R the project was solved for, so rig does not quietly use it.

If that R version is not installed, rig installs it first, the way [`rig add`](add.qmd)
would. Pass `--no-install-r` to fail instead, e.g. in CI. rig never rewrites
`rproj.lock` to an R version that is already installed. Run [`rig proj lock`](#rig-proj-lock) to
change the R version a project is locked for.

## Several targets in one lock file

If `rproj.lock` has multiple platforms, then `rig proj sync` picks the target
whose platform matches the OS it runs on. A target for a different OS is
simply inert, which is what makes locking for a Linux deployment target
from a macOS laptop work: each machine's `rig proj sync` picks its own entry
from the same file.

On Linux the distro has to match, too: a target for a specific distro and
release, e.g. `x86_64-unknown-linux-gnu-ubuntu-22.04`, is only used on that
distro and release. The generic glibc target, `x86_64-unknown-linux-gnu`,
fits any glibc Linux, but rig prefers the target for this distro if the
lock file has both. glibc and musl (Alpine) targets do not mix.

If more than one target matches this machine's OS (typically because the
project locks for several R versions), rig picks the highest R version
among them, with no need for extra flags. Pass `--r-version` and/or
`--platform` to pick a different one of the matching targets instead.
`--platform` takes any spelling of the platform, e.g. `macos` picks the
`aarch64-apple-darwin` target on an arm64 Mac. `rig proj sync` fails if none of
the lock file's targets match this machine at all.

## What sync writes

Everything below `.rvenv` is machine-specific and is not committed. The
project library is filled in from the lock file (see above for where it
lives, by default or centralized), and the rest is rewritten on every sync:

- `.rvenv/bin/R` and `.rvenv/bin/Rscript`, wrapper scripts that set the
  project's environment and then hand over to the real R. Run them
  directly, or put `.rvenv/bin` on your `PATH`.
- `.rvenv/bin/activate` and its `activate.csh` / `activate.fish` / `activate.bat` /
  `Activate.ps1` siblings, for the shells that prefer to be activated. Source
  the one for your shell, and call `deactivate` when you are done. Activation
  is a convenience, not a requirement: the wrappers work without it, and an
  R session started by an IDE picks the project up through the project's
  `.Renviron`.
- `.rvenv/rvenv.cfg`, which records the R version, the platform and the
  architecture the environment was built for. rig warns when it syncs an
  environment that was built for a different R.
- `.rvenv/etc/repositories`, which the wrappers point `R_REPOSITORIES` at. The
  repositories `rproj.lock` was solved with, in the same order: Posit Package
  Manager's CRAN for the lock file's target first, unless `cran` was off,
  then the `[[repository]]` entries, and the Bioconductor release of the
  target. A curated Posit Package Manager repository is at the transaction
  `rproj.lock` was solved at (its `snapshot-url`), so `install.packages()` in the
  project sees the same curated packages.

After a successful sync rig records the lock file it installed from in
`.synced`, inside the project library (`.rvenv/lib` by default, or the
centralized location). The `rvenv` package in `.rvenvlib` compares the two, and
warns in every R session while the project library does not match
`rproj.lock`.

## Workspaces

In a workspace (see [`rig proj lock`](#rig-proj-lock) ) every member shares one `rproj.lock` and
one package library, both at the workspace root. `rig proj sync` from a
member directory therefore syncs the whole workspace, and installs the
union of every member's dependencies into the root's `.rvenv/lib`.
