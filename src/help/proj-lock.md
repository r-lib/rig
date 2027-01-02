Resolve project dependencies and write `rproj.lock`

## Description

Resolve the dependencies of an R project to a concrete set of package
versions, and write the result to `rproj.lock`.

rig reads the project manifest, `rproj.toml`, in the current directory, and
uses its built-in solver to find a compatible set of package versions from
the project's repositories: CRAN and Bioconductor by default, see
"Repositories" below.

`rig proj solve` does not run R.

Use `--r-version` to solve for a specific R version.

## Optional dependencies and dependency groups

Every `[dependency-groups.*]` table (`dev`, `enhances`, or any other name) and
every `[optional-dependencies.*]` extra are optional dependencies: packages
the project suggests or can take advantage of, but does not need to run.
`rig proj lock` always solves all of them together with the project's hard
dependencies, in one solve, so `rproj.lock` is complete -- a version picked
for a shared package is the same whether it got pulled in as a hard or an
optional dependency, and every group and extra is available to install
without a new solve. A `[dependency-groups.*]` table can also
`include-groups = [...]` other groups, pulling in their packages too; `rig
proj lock` follows this when solving, and rejects a cycle (a group that
includes itself, directly or through others).

[`rig proj sync`](#rig-proj-sync) is where a subset of this is picked for installation -- by
default `main` plus the `dev` group, more with
`--group`/`--all-groups`/`--extra`/`--all-extras`.

## The R version

Without `--r-version` rig solves for the default R version, provided the
manifest's own `R` requirement allows it. If it does not, rig takes the
newest installed R version that does, and failing that the current R
release. The version it picks does not have to be installed: `rig proj lock`
never runs R, and [`rig proj sync`](#rig-proj-sync) installs the R version the lock file names.

To always solve for the same R versions, list them in `rproj.toml`. rig
solves for each of them, for every platform, and `--r-version` replaces the
list:

```toml
[tool.rig]
r-versions = ["4.5", "4.6"]
```

Each entry takes the same values as `--r-version`. A minor version, e.g. `4.5`,
matches any patch release of it.

## Repositories

By default a project solves from two built-in repositories: CRAN, with the
metadata of Posit Package Manager, which has every version ever published,
and Bioconductor, see below. rig does not use the repositories of your R
installations, or the ones you set up with `rig repos`: a project only uses
the repositories in its `rproj.toml`, so it locks the same way on every
machine. If your organization runs its own Posit Package Manager, see
"Posit Package Manager repositories" below.

Add a repository with a `[[repository]]` entry:

```toml
[[repository]]
name = "rlib"
url = "https://r-lib.r-universe.dev"
```

How rig reads a repository depends on its type. rig finds out the type from
the server the first time it locks, and records it in `rproj.lock`, so it
does not ask again while the URL stays the same. `type` sets the type
instead:

```toml
[[repository]]
name = "internal"
url = "https://cran.example.com"
type = "cran"
```

* A CRAN mirror (`cran`) and the root of a Bioconductor mirror (`bioc`) have
  the same packages as the built-in CRAN and Bioconductor repositories. rig
  reads the full package history of these from <https://ppm.r-pkg.org/v1>
  and <https://ppm-bioc.r-pkg.org/v1>, so older versions are available, too.
  The CRAN history also has the known vulnerabilities of each version. A
  source package of CRAN is downloaded from the mirror first, and from
  Posit Package Manager (`p3m.dev`) if the mirror does not have it. A binary
  package is always downloaded from `p3m.dev`. `extend = false` turns this off,
  and rig only reads the `PACKAGES` files of the repository.
* An r-universe (`r-universe`). rig reads its `PACKAGES` files, and records the
  git commit of each package in `rproj.lock`, from the r-universe API.
  r-universe replaces the files of a package when its git repository
  changes. If the locked file is gone, [`rig proj sync`](#rig-proj-sync) builds the package
  from git, at the locked commit.
* Anything else: a single Bioconductor repository, e.g.
  `https://bioconductor.org/packages/3.22/bioc` (`bioc`), or another CRAN-like
  repository (`cran-like`). rig only sees the package versions in the
  `PACKAGES` files, usually the current version of each package.

Repositories of Posit Package Manager have their own types, see "Posit
Package Manager repositories" below.

`extend = false` works for the built-in `cran` and `bioc` entries, too. CRAN is
then the `PACKAGES` files of <https://cloud.r-project.org>, and Bioconductor
the repositories of the Bioconductor mirror: `BioCsoft`, `BioCann`, `BioCexp`,
`BioCworkflows` and `BioCbooks`. The order of the entries is the order of
precedence: if two repositories have the same version of a package, the
first one wins. The built-in repositories come after the entries of
`rproj.toml`, Bioconductor first, unless they have an entry of their own. A
`cran` or `bioc` entry puts the repository at its place in the order, and
`enabled = false` turns it off:

```toml
[[repository]]
name = "cran"
enabled = false
```

A `cran` or `bioc` entry can also have a `url`, and a `type`, to use another server
instead of the public one, e.g. an internal Posit Package Manager or a CRAN
mirror. The repository keeps its name, so pins to it, `--without-repos=cran`
and the `cran` entry of `rproj.lock` still refer to it, and `rproj.lock` records
its URL:

```toml
[[repository]]
name = "cran"
url = "https://ppm.example.com/cran/latest"
```

Pin a dependency to a repository with `repository`, and rig only takes the
package from there:

```toml
[dependencies]
cli = { version = ">= 3.6", repository = "rlib" }
```

A pin can name any repository of the project, `cran` and `bioc` included. It
applies to the package itself, not to its dependencies. [`rig proj add
--with-repos`](#rig-proj-add) adds the repository and the pin in one step.

`explicit = true` makes a repository serve only the packages pinned to it,
e.g. a private repository that must not replace CRAN packages of the same
name:

```toml
[[repository]]
name = "internal"
url = "https://cran.example.com"
explicit = true
```

`--with-repos` (`--index`) and `--without-repos` (`--no-index`) change the
repositories for one `rig proj lock` run, without editing `rproj.toml`. Both
take a comma-separated list, and can be repeated. An item of `--with-repos`
is the name of a repository, which turns it on if `rproj.toml` turns it off,
or a URL or `name=URL`: an extra repository that comes before all the others.
If the project already has a repository of that name, `cran` and `bioc`
included, `name=URL` gives it the new URL instead, and keeps its place and
settings. The new URL must serve the same kind of packages: `cran` can be a
CRAN mirror, or a CRAN or curated CRAN repository of Package Manager, `bioc`
a Bioconductor mirror, or a Bioconductor or curated Bioconductor repository
of Package Manager. Any other repository can only be replaced by one of the
same type, e.g. an r-universe repository by another r-universe repository.
`--without-repos=cran,bioc` turns those two off, and a bare `--without-repos`
turns off all repositories of the project, so only the ones in `--with-repos`
are used. E.g. to solve from one repository instead of CRAN and
Bioconductor, and keep the project's own repositories:

```sh
rig proj lock --without-repos=cran,bioc --with-repos https://cran.example.com
```

Or to solve from an internal Package Manager instead of the public CRAN:

```sh
rig proj lock --with-repos cran=https://ppm.example.com/cran/latest
```

`rproj.lock` records the repositories that are on in its `[tool.rig]` table, in
order of precedence, with the URL of the extended metadata for CRAN and
Bioconductor, the type of the others, and `repository = "<name>"` for each
package of a repository that is read from its `PACKAGES` files. A package
from the full history of CRAN has no `repository`, also if it came from a
CRAN mirror of the project. A lock solved with other repositories is solved
again, and so is a lock with a package from another repository than its pin
says. Both keep the pinned versions where they fit, see "Sticky lock files"
below.

## Bioconductor packages

rig solves from CRAN and from the Bioconductor release that belongs to the
target's R version, e.g. Bioconductor 3.24 for R 4.6. You do not need to
set up anything: `rig proj add limma` works like `rig proj add dplyr`. Some R
versions have two Bioconductor releases, e.g. 3.21 and 3.22 for R 4.5, and
rig uses the newer one. With `--exclude-newer` it uses the release that was
current on the cutoff day, see below.

rig knows the Bioconductor releases that came out before rig itself, and
looks up newer ones in the status of Posit Package Manager.

A `bioc` entry in `[[repository]]` pins the Bioconductor release, e.g. to stay
on an older release or to use the development version, or turns
Bioconductor off:

```toml
[[repository]]
name = "bioc"
version = "3.23"
```

```toml
[[repository]]
name = "bioc"
enabled = false
```

Turning off the `bioc` entry keeps the Bioconductor release, if another
repository needs one, e.g. a (curated) Bioconductor repository of Posit
Package Manager in its place:

```toml
[[repository]]
name = "curated-bioc"
url = "https://ppm.example.com/curated-bioc/latest"

[[repository]]
name = "bioc"
enabled = false
```

The `R_BIOC_VERSION` environment variable also pins the release, and
`RIG_BIOCONDUCTOR=false` turns Bioconductor off for every project.

`rproj.lock` records the Bioconductor release of each target as `bioc-version`,
and `repository = "bioc/<version>"` for each Bioconductor package. A target
solved with another release is solved again. [`rig proj sync`](#rig-proj-sync) also adds the
Bioconductor repositories of that release to the project environment, so
`install.packages()` finds Bioconductor packages, too.

## Source and binary packages

The solver considers binary packages as well as source packages, and
prefers a binary build when one is available for the same version. By
default a binary build never changes *which version* rig picks: the newest
suitable version wins, and a binary of it is used if there is one. Use
`--prefer-binary` to let an older version win instead, when the newest one
has no binary but an older one does, typically because a version was
released so recently that it has not been built yet. Only the three newest
versions of a package are considered; `--prefer-binary=5` considers five.
Versions held back this way are marked in the output.

To make it part of the project, set it in `rproj.toml`. `true` means the
default of three versions, a number gives the number of versions:

```toml
[tool.rig]
prefer-binary = true
```

`--prefer-binary` overrides it, and `--prefer-binary=0` turns it off. If
`rproj.toml` does not set it, rig uses the `prefer-binary` [config](config.qmd) entry, if
any. `rproj.lock` records the setting in its `[tool.rig]` table, and a lock
solved with a different one is solved again, keeping the pinned versions
where they fit, see "Sticky lock files" below.

By default rig solves for this machine plus the three other common
platforms (`aarch64-apple-darwin`, `x86_64-w64-mingw32` and
`x86_64-unknown-linux-gnu`, which is any glibc Linux), and for source
packages only (`source`), so the lock file also works on platforms without
binary packages. `rig proj sync` only uses the source target if no other
target matches the machine.

To use a different set of platforms for a project, list them in `rproj.toml`.
This replaces the default set, so include this machine's platform if you
want it:

```toml
[tool.rig]
platforms = [
  "aarch64-apple-darwin",
  "x86_64-w64-mingw32",
  "x86_64-unknown-linux-gnu-ubuntu-24.04",
  "source",
]
```

Use `--platform` to solve for a different set instead of the manifest's list
or the default set, e.g. a single specific distro:

```sh
rig proj lock --platform ubuntu-24.04
```

Use `--add-platform` to add a platform to the manifest's list or the default
set rather than replacing it. `--add-platform` can be repeated:

```sh
rig proj lock --add-platform ubuntu-24.04 --add-platform linux-fedora-42
```

`rproj.lock` writes each platform as a target triple, e.g.
`aarch64-apple-darwin`, `x86_64-w64-mingw32`, `x86_64-unknown-linux-gnu` or
`x86_64-unknown-linux-gnu-ubuntu-24.04`, or `source`. `platforms`, `--platform` and
`--add-platform` take the same strings, and shorter forms too:

- `macos`, `windows`, `linux`, or with an arch: `macos-arm64`, `windows-x86_64`,
  `linux-aarch64`.
- `ubuntu-24.04`, `fedora-42`, `opensuse-15.6` -- a Linux distro and version,
  matched against P3M's build list.
- `manylinux_2_28-arm64`, `jammy-x86_64` -- a P3M platform name and arch.
- `source` -- source packages only, for any platform.

Without an arch, the platform has this machine's arch if it runs the same
OS, otherwise `aarch64` for macOS and `x86_64` for Windows and Linux. See [`rig
system detect-platform`](system.qmd#rig-system-detect-platform) for more about platform strings.

A Linux distro/version or platform name P3M has no specific build for falls
back to its generic manylinux build for the given arch, rather than
failing.

rig also falls back to source packages when there are no binaries for a
platform at all.

rig keeps the repository metadata and the binary package indices it solves
from in its cache, and refreshes them once a day. Use `--no-cache` to ignore
the cache, or clean the cache with `rig cached clean`.

## Sticky lock files

A `rig proj lock` run that finds an existing `rproj.lock` already satisfying
`rproj.toml` reuses it as-is, for every package, instead of re-resolving
anything. This applies to ordinary dependencies, an existing pin that still
satisfies the manifest's version requirement is kept, even if a newer
version has since been published, as well as to git/GitHub dependencies
(see below).

If `rproj.toml` changed, e.g. after `rig proj add`, rig solves the dependencies
again, but it still keeps the versions `rproj.lock` pins, as long as they
fit. So adding a package only changes the versions it needs changed, and
does not upgrade the rest of the project. If a pinned version does not fit
any more, rig picks the closest version that does, the smallest newer one
if there is one, instead of the latest.

Adding a platform (`--add-platform`) or an R version (`--r-version`) keeps the
targets already in the lock file as they are. The new target gets the
versions of the most similar target of the lock file, where they fit: the
same OS and Linux distro first, e.g. the closest Ubuntu release for a new
Ubuntu release, then the closest R version. E.g. to move to a new Ubuntu
release, keeping the versions of the current one:

```sh
rig proj lock --add-platform ubuntu-26.04
```

Use `rig proj lock --upgrade` to ignore the existing lock file and re-resolve
every dependency instead, picking the latest version that still satisfies
`rproj.toml`.

Use `--upgrade-package` to upgrade only some packages, and keep the rest:

```sh
rig proj lock --upgrade-package cli
rig proj lock -P cli,glue
```

The packages they depend on are only upgraded if they need to be. You can
also give a version requirement, with the same `<package>@<version>` syntax
as `rig proj add`, e.g. to upgrade or downgrade to a specific version:

```sh
rig proj lock -P 'cli@>= 3.6.4'
rig proj lock -P 'cli@=3.6.2'
```

The requirement only applies to this run, it is not written to `rproj.toml`.
Later `rig proj lock` runs keep the version it picked, as long as it fits
`rproj.toml`. A git/GitHub dependency named in `--upgrade-package` is checked
against its remote again, like with `--upgrade`.

## Checking the lock file

`rig proj lock --check` checks that `rproj.lock` is up to date, i.e. that `rig
proj lock` would keep it as it is, without writing anything. It exits with
status 1 if there is no `rproj.lock`, or if it does not fit `rproj.toml` any
more, e.g. because someone edited `rproj.toml` and forgot to lock again. It
exits with status 0 if `rproj.lock` is up to date, and with status 2 on any
other error, e.g. if there is no `rproj.toml`. This is useful in CI:

```sh
rig proj lock --check
```

It does not check for newer package versions, a lock that pins older
versions that still satisfy `rproj.toml` is up to date. Likewise, if
`rproj.toml` does not set `prefer-binary` or `exclude-newer`, then the lock is up
to date whatever these were when it was made, e.g. from the `--prefer-binary`
flag, or the [config](config.qmd) of whoever locked it. `--check` works with `--script`, to
check `script.R.lock`, but not with the options that change the solve, e.g.
`--r-version` or `--upgrade`.

[`rig proj sync --locked`](#rig-proj-sync) does the same check, before it installs anything.

## Excluding newer package versions

`--exclude-newer` makes the solver ignore CRAN and Bioconductor package
versions published after a date, so you can lock the project as the
repositories were on that day, or skip versions released in the last few
days:

```sh
rig proj lock --exclude-newer 2025-06-01
rig proj lock --exclude-newer "7 days"
```

It takes a date (`2025-06-01`), an RFC 3339 timestamp (only its UTC date is
used), or a span back from today, e.g. `7 days`, `2 weeks` or `P1M`. A version's
publication date is the day it first appeared in a Posit Package Manager
snapshot, so the cutoff is a day, and it cannot be earlier than 2017-10-10,
the first snapshot. It only applies to CRAN and Bioconductor packages, not
to git, GitHub, URL or local dependencies, and binary builds of a version
are used no matter when they were built. If the target's R version has two
Bioconductor releases, the cutoff also chooses between them: the newer one
if it was released by the cutoff day, otherwise the older one.

To make it part of the project, set it in `rproj.toml`; `--exclude-newer`
overrides it. If `rproj.toml` does not set it, rig uses the `exclude-newer`
[config](config.qmd) entry, if any:

```toml
[tool.rig]
exclude-newer = "2025-06-01"
```

`rproj.lock` records the cutoff in its own `[tool.rig]` table, and a lock
solved with a different one is solved again. This keeps the pinned versions
that are not newer than the new cutoff, see "Sticky lock files" above. For
a span, the lock records the span as well, and the lock is reused as long
as the span stays the same, so the cutoff does not move every day. Use
`--upgrade` to solve again with a fresh cutoff.

## Git, GitHub and URL dependencies

A `git::`/`github::` dependency pinned to a branch, a pull request, or no ref
at all (the default branch's tip) is only resolved against its remote the
first time it's locked. Once `rproj.lock` records a commit for it, later `rig
proj lock` runs reuse that commit as-is rather than re-checking whether the
branch moved on every lock. `rig proj lock --upgrade` re-checks every
git/GitHub dependency's ref and moves the pin forward if it changed. A
`rev`/`tag` pins an exact commit already, so there's nothing for `--upgrade` to
move. `release = true` is sticky the same way: once locked, later runs keep
the release it pinned instead of asking GitHub which release is latest
every time. `rig proj lock --upgrade` re-checks and moves the pin forward if
a newer release exists.

A `url::` dependency names one exact archive rather than a movable ref, so
there's nothing for `--upgrade` to move either: every `rig proj lock` run
downloads it (the download itself is cached) and records its sha256 in
`rproj.lock`, which then changes only if the archive's contents change. Set
`hash` on a `url` dependency to pin the expected sha256 and catch that.

The `rproj.lock` file records, for every package, whether it is a source or a
binary package and the URL it is downloaded from. It also records where the
file is cached, which is per *build* rather than per version: a repository
can offer several binaries of one version for one platform and R version,
and they are cached side by side.

## Scripts

`rig proj lock --script script.R` locks the dependencies in the `# /// script`
block of an R script, instead of a project, and writes them to
`script.R.lock`, next to the script. It takes the same options as for a
project, and an existing `script.R.lock` is sticky in the same way. `rig run
script.R` then installs the versions the lock file names, see [`rig run`](run.qmd).

## Workspaces

A manifest with a `[workspace]` table is the root of a workspace: a monorepo
of several projects or packages, listed as path patterns in `members`, that
share one `rproj.lock` and one package library. `exclude` drops directories a
`members` pattern would otherwise match, and the root manifest is always a
member of its own workspace.

`rig proj lock` in a workspace (from the root or from any member directory)
reads every member and resolves them all in one solve, so that every member
ends up with the same version of every shared dependency, and writes one
`rproj.lock` at the workspace root. A member that depends on a sibling member
is resolved against that sibling's own dependencies. The members themselves
are directories rather than packages to download, so they are not recorded
in the lock file.

The R version rig solves for has to satisfy every member's `R` requirement,
not just the root's.

`[workspace.dependencies]` declares shared version requirements. A member
inherits one by name, instead of spelling out its own requirement:

```toml
# rproj.toml, the workspace root
[workspace]
members = ["packages/*"]

[workspace.dependencies]
cli = ">= 3.6.0"
```

```toml
# packages/mypkg/rproj.toml, a member
[dependencies]
cli = { workspace = true }
```

An entry no member inherits has no effect on the solve; it is a
declaration, not a request. Whether a member attaches a package (`attach`) is
still the member's own business, and is kept when the rest of the entry is
inherited.

## Posit Package Manager repositories

This section is only relevant if your organization runs its own Posit
Package Manager instance, or you add repositories of Posit Package Manager
to `rproj.toml` by hand.

If you use your own Posit Package Manager instance, set with the
`PACKAGEMANAGER_ADDRESS` environment variable or the `ppm-address` config key,
then a project uses all R and Bioconductor repositories of that instance by
default, instead of the public ones. The first repository with a CRAN or
curated CRAN source is the built-in `cran` entry, the first Bioconductor
repository is the built-in `bioc` entry, and the other repositories are added
under their own names. A repository called `cran` or `bioc` that is not the
main one is called `ppm-cran` or `ppm-bioc`. `rproj.lock` records the URLs of
these repositories, so `rig proj sync` installs from the same instance on a
machine that does not have it configured. `--without-repos` turns off
repositories for one command, e.g. `rig proj lock
--without-repos=curated-cran`.

rig finds out the type of a Posit Package Manager repository from the
server, like for other repositories, and `type` in `[[repository]]` sets it
instead. The types are:

* The CRAN and Bioconductor repositories of Posit Package Manager
  (`ppm-cran`, `ppm-bioc`) work like a CRAN or Bioconductor mirror, see
  "Repositories" above. For a repository of your own Package Manager
  instance, older versions and binary packages come from that repository,
  for the public Package Manager they come from `p3m.dev`. A CRAN repository
  of Posit Package Manager may serve its own full package history, and then
  rig reads that instead of <https://ppm.r-pkg.org/v1>. It also says which
  versions the repository blocks, and their known vulnerabilities. rig
  never locks a blocked version, and it warns about a version with known
  vulnerabilities, see [`rig audit`](audit.qmd). A Posit Package Manager repository with
  CRAN and other sources, e.g. GitHub, is a CRAN repository (`ppm-cran`) if
  it serves its own package history, otherwise it is a mixed repository,
  see below. `rproj.lock` records the name of the repository for its packages
  that do not come from CRAN.
* A Posit Package Manager repository whose sources are all Git repositories
  (`ppm-git`), or whose sources are local, possibly with Git sources
  (`ppm-local`). rig uses the PPM API to learn about all package versions and
  binaries in these repositories, and `rproj.lock` records the files of each
  version in the snapshot that added it.
* A CRAN repository of Posit Package Manager, when rig cannot
  reach <https://ppm.r-pkg.org/v1> (`ppm-cran-extended-offline`). rig finds
  this out when it detects the type, and checks again after a day. Older
  versions are still available: rig takes the versions from the
  repository's `src/contrib/Meta/archive.rds` and `PACKAGES` files, the
  dependencies of the older versions from a copy of the CRAN package
  history that is built into rig, and the dependencies of versions that are
  newer than that copy from the snapshots of the repository. For binary
  packages rig works out which builds Posit Package Manager has for each
  version, and the `LinkingTo` versions each build was compiled with, and
  asks the repository whether it has them. It keeps the answers, so this is
  slower only the first time.
* A Bioconductor repository of Posit Package Manager, when rig cannot
  reach <https://ppm-bioc.r-pkg.org/v1> (`ppm-bioc-extended-offline`). This
  works the same way, for the Bioconductor release of the R version: rig
  takes the versions from the `PACKAGES` and `src/contrib/Meta/archive.rds`
  files of the release's repositories (`bioc`, `data/annotation`, etc.), the
  versions from before the release and the dependencies of the older
  versions from a copy of the Bioconductor package history that is built
  into rig, and the dependencies of versions that are newer than that copy
  from the snapshots of the repository. Binary packages work as for CRAN,
  for the packages of the `bioc` repository from Bioconductor 3.23. Posit
  Package Manager has no binaries of the data packages and of older
  releases.
* A curated CRAN repository of Posit Package Manager
  (`ppm-curated-cran-external`), or a curated Bioconductor repository
  (`ppm-curated-bioc-external`). The package metadata comes from an external
  source, <https://ppm.r-pkg.org/v1> or <https://ppm-bioc.r-pkg.org/v1>, so rig
  needs to reach it. rig only uses the package versions that the curated
  repository has: the current ones in its `PACKAGES` file, and the older ones
  in its `src/contrib/Meta/archive.rds`, at the repository's last
  transaction. All package files come from the curated repository. It has
  binaries of the current versions, and Linux binaries of older CRAN
  versions; rig installs other older versions from source.

  Posit Package Manager has three kinds of curated CRAN sources: the
  default, one without archived versions (`no_archived`), and the older
  strict kind (`strict`). They differ in which older versions they keep, and
  the curated repository's own `archive.rds` already says that, so rig
  handles all three the same way. A default source keeps every older CRAN
  version that fits its requirements, a source without archived versions
  keeps none, and a strict source keeps the versions it served earlier,
  even after a package was removed from it. `rproj.lock` records the kind in
  `curated-mode`.

  The URL may be at `latest`, at a transaction, e.g.
  `https://ppm.example.com/curated/63`, or at a pinned snapshot from the
  Setup page of Package Manager, e.g.
  `https://ppm.example.com/curated/2026-12-11+MTY6Njk7NTQxQTdDNTk`. A
  transaction id `N` means the last transaction of the repository up to `N`.
  `rproj.lock` records the transaction it was solved at in `transaction`, and
  the repository's URL at that transaction in `snapshot-url`. A repository at
  `latest` stays at the transaction of the lock file, as long as its name and
  URL do not change, and `rig proj lock` says when the repository has a newer
  one. `rig proj lock --upgrade` moves it to the newest transaction.
  `--upgrade-package` does not.

  The same goes for a curated Bioconductor repository, which has a separate
  source for each Bioconductor release, each with its own transactions.
  Transaction ids are shared by all repositories of a Package Manager
  instance, so `rproj.lock` records one `transaction` for all releases, the
  newest of their transactions, and each release is at its own last
  transaction up to it. A curated Bioconductor repository at a pinned
  snapshot keeps the snapshot of its URL, it has no single transaction.
* A curated CRAN or Bioconductor repository of Posit Package Manager, when
  rig cannot reach the external metadata
  (`ppm-curated-cran-extended-offline`, `ppm-curated-bioc-extended-offline`).
  rig finds this out when it detects the type, and checks again after a
  day. This works like `ppm-cran-extended-offline` and
  `ppm-bioc-extended-offline`, with the `PACKAGES` and
  `src/contrib/Meta/archive.rds` files of the curated repository at its
  transaction, so rig only uses the curated package versions. The
  dependencies of the versions that are newer than the copy of the package
  history built into rig come from the `PACKAGES` files of the earlier
  transactions of the repository. Binary packages are the same as for the
  external metadata: binaries of the current versions, and Linux binaries
  of older CRAN versions.
* A mixed Posit Package Manager repository, with one CRAN or curated CRAN
  source and Git or local sources, e.g. CRAN and GitHub
  (`ppm-mixed-cran-external`). Package Manager serves each package from one
  source only: if a Git source has a package, its CRAN versions are not in
  the repository. rig only uses the package versions that the repository
  has, from its `PACKAGES` and `src/contrib/Meta/archive.rds` files. The
  metadata of the CRAN packages comes from <https://ppm.r-pkg.org/v1>, like
  for a curated repository. For the other packages rig uses the PPM API,
  like for `ppm-git`: it only asks about the packages whose versions are not
  CRAN versions, and keeps the answers. All package files come from the
  repository. `rproj.lock` has every file at a snapshot of the repository,
  not at `latest` or in `src/contrib/Archive`, so the locked file stays the
  same after a new release. A binary of a CRAN package is at the snapshot
  of the day it was built, because Package Manager may have several builds
  of a version, against different `LinkingTo` versions. Any other file is at
  the snapshot where its version was added, from the package history of the
  PPM API. `rproj.lock` also records the name of the repository for the
  packages that do not come from CRAN.
* A mixed Posit Package Manager repository, when rig cannot
  reach <https://ppm.r-pkg.org/v1> (`ppm-mixed-cran-extended-offline`). This
  works like `ppm-curated-cran-extended-offline`, but with the files of the
  repository at `latest`: a transaction of a mixed repository only has the
  packages of its Git and local sources. The dependencies of the versions
  that are newer than the copy of the package history built into rig come
  from the `PACKAGES` files of their snapshots, from the PPM API. The
  binaries of CRAN packages are looked up at the snapshots of the days when
  a version, or a version of a package that it links to, was published.
  These are the same snapshots that `ppm-mixed-cran-external` uses, so the
  lock file is the same, except that it does not have the hashes of the
  binary builds.
* The root of a Posit Package Manager server (`ppm`) is all of its R
  repositories, each according to its own type.
* A snapshot of a Posit Package Manager repository that is not curated
  (`ppm-snapshot`), or another Posit Package Manager repository (`ppm-other`).
  rig only sees the package versions in the `PACKAGES` files, usually the
  current version of each package.

A Posit Package Manager instance of your own may block package versions,
e.g. by name, license, age or known vulnerability. Its `PACKAGES` files still
list them, but it refuses to serve their files. So rig asks the instance
about the packages it picks, and solves again without the blocked versions,
for every repository type of the instance, except a CRAN repository that
serves its own package history, which already says which versions it
blocks. rig keeps the answers for a day. The public instance, `p3m.dev`,
blocks nothing. Set the `ppm-blocks` [config](config.qmd) entry or `RIG_PPM_BLOCKS` to `false`
to turn this off.
