Install packages from the repositories

## Description

Install one or more R packages, and everything they need, into an R package
library.

rig resolves the whole dependency tree first, the same way [`rig proj lock`](proj.qmd)
does for a project, so a package is only installed if every package it
needs can be installed with it, at versions that work together. `--dry-run`
runs the resolution and reports what it would install, without installing
anything.

## Package versions

A package from the repositories is given as `<package>` or
`<package>@<version>`. The version is a version requirement, the same as for
[`rig proj add`](proj.qmd#rig-proj-add), and rig installs the newest version that satisfies it:

```
rig pkg install dplyr
rig pkg install dplyr@1.1.0
rig pkg install 'dplyr@= 1.1.0'
rig pkg install 'cli@>= 3.6' 'rlang@>= 1.0, < 2.0'
```

* `^1.2.3` is *compatible with* 1.2.3, i.e. `>= 1.2.3, < 2.0.0`.
* `1.2.3`, a bare version, means the same as `^1.2.3`. It is *not* an exact
  version: `dplyr@1.1.0` may install dplyr 1.1.4.
* `= 1.2.3` (or `== 1.2.3`) is exactly version 1.2.3.
* `~1.2.3` is `>= 1.2.3, < 1.3.0`.
* `>= 1.2`, `> 1.2`, `<= 2.0` and `< 2.0` are a single bound.
* `>= 1.0, < 2.0`: a comma means *and*, so both bounds hold.

Quote a requirement that contains a space or a `>`, `<` or `=` character, because
these are meaningful to most shells.

## Repositories

rig installs from the repositories configured for the R version, i.e. the
[`rig repos list`](repos.qmd#rig-repos-list) output for the default R version, or for the one selected
with `--r-version`. If two repositories have the same version of a package,
the one listed first wins.

`--with-repos` (or `--index`) and `--without-repos` (or `--no-index`) change the
repositories for this command only, the setup of the R version stays the
same. Both take a comma-separated list and can be repeated. `--with-repos`
adds repositories, by name, like [`rig repos enable`](repos.qmd#rig-repos-enable), by URL, or as `name=URL`,
e.g. `--index=rlib=https://r-lib.r-universe.dev`. A repository given by URL
comes before the others. `--without-repos=<names>` leaves out repositories,
and `--without-repos` without names leaves out all configured repositories,
so only the ones in `--with-repos` are used, e.g. `--no-index
--index=https://r-lib.r-universe.dev`. URLs cannot contain commas.

How rig reads a repository depends on its type. The repositories built into
rig have a type, a repository added with [`rig repos add`](repos.qmd#rig-repos-add) gets one when you
add it, and rig finds out the type of any other repository from the server,
and remembers it for a week.

For CRAN, a CRAN mirror, P3M, and Bioconductor's software repository rig
reads their full package history, from <https://ppm.r-pkg.org/v1>
and <https://ppm-bioc.r-pkg.org/v1>, so older and archived versions are
available, too. The CRAN package history also has the known vulnerabilities
of each version. A source package of CRAN is downloaded from the CRAN
mirror first, if there is one. Any other repository, e.g. an r-universe, a
P3M snapshot, or your own CRAN-like repository, is read from its `PACKAGES`
files, so only its current packages are available. `rig repos add
--no-extend` makes rig read a CRAN mirror from its `PACKAGES` files, too.

A CRAN repository of Posit Package Manager may serve its own full package
history. Then rig reads that instead of <https://ppm.r-pkg.org/v1>. It also
says which versions the repository blocks, and their known vulnerabilities.
rig never installs a blocked version, and it warns about a version with
known vulnerabilities. See [`rig audit`](audit.qmd). For the other repositories of a
Package Manager instance of your own, rig asks the instance which versions
it blocks, see [`rig proj lock`](proj.qmd#rig-proj-lock).

For a package of an r-universe, rig also looks up the git commit it was
built from. If r-universe replaced the package file since rig read its
`PACKAGES` file, rig builds the package from git, at that commit.

A CRAN-like repository has binary packages for macOS and Windows, if it has
`PACKAGES` files for them in the standard place, e.g.
`bin/macosx/big-sur-arm64/contrib/4.5`. On Linux it has source packages only.

## Bioconductor packages

rig installs Bioconductor packages if the Bioconductor repositories are
enabled for the R version, see [`rig repos enable`](repos.qmd#rig-repos-enable), from the Bioconductor
release of the R version, e.g. Bioconductor 3.23 for R 4.6. Then `rig pkg
install limma` works like `rig pkg install dplyr`. `R_BIOC_VERSION` selects
another Bioconductor release. See "Bioconductor packages" in [`rig proj lock`](proj.qmd#rig-proj-lock).

## Git, GitHub, GitLab and URL sources

A package can also be given straight from a git repository, [pak's package
reference](https://pak.r-lib.org/reference/pak_package_sources.html) syntax, the same one [`rig proj add`](proj.qmd) accepts:

```
rig pkg install r-lib/crayon
rig pkg install r-lib/crayon@84be6207
rig pkg install r-lib/crayon@some-branch
rig pkg install r-lib/crayon#41
rig pkg install r-lib/crayon@*release
rig pkg install gitlab::group/project@main
rig pkg install 'git::https://gitlab.com/example/pkg.git@main'
rig pkg install https://cran.rstudio.com/src/contrib/processx_3.9.0.tar.gz
```

A bare `<owner>/<repo>` (optionally `github::<owner>/<repo>`) is a GitHub
reference; `<owner>/<repo>/<subdir>` points at a package in a subdirectory of
the repository. After the path, `@<ref>` pins a branch, tag or commit, `#<pr>`
a pull request, and `@*release` the latest release.

`gitlab::<group>/<project>` is the same idea for GitLab, including nested
subgroups (`gitlab::<group>/<subgroup>/<project>`); `@<ref>` pins a branch, tag
or commit, and `/-/<subdir>` points at a subdirectory. Merge requests and
`@*release` are not supported for GitLab. A self-hosted instance is
`gitlab::<https-url-of-group-and-project>`, e.g.
`gitlab::https://gitlab.example.com/group/project`.

A `git::<url>` reference works with any git host, not only GitHub or GitLab.

`url::<https-url>` (or a bare `<https-url>`) points straight at a package
source archive.

The package name is read from the fetched repository's (or archive's) own
`DESCRIPTION` (which may differ from the repository name); the dependency is
pinned to an exact commit, or to the archive's sha256 for a `url::` source,
resolved right away, not to a version range.

rig fetches a git/GitHub/GitLab source with the system `git`, which must be
installed and on `PATH`. A private repository authenticates exactly the way a
plain `git clone` would on your machine: a configured credential helper
(Keychain, Windows Credential Manager, `git credential-store`, etc.), `.netrc`,
an SSH agent, or credentials already embedded in the URL. There is no
separate rig-specific token setting. A `url::` source is a plain HTTP(S)
download and needs no such authentication.

## Local paths

A package that is already on this machine is installed from where it is:

```
rig pkg install .
rig pkg install ./mypkg
rig pkg install ../mypkg
rig pkg install ~/works/mypkg
rig pkg install /opt/src/mypkg
rig pkg install mypkg_1.0.0.tar.gz
rig pkg install local::mypkg
```

A path can be a package source directory or a package file: a source
tarball (`.tar.gz`), or a binary package built by `R CMD INSTALL --build` (`.tgz`
on macOS and Linux, `.zip` on Windows). A source directory or tarball is
installed with `R CMD INSTALL`, a binary is unpacked into the library
directly.

An argument counts as a path when it is `.` or `..`, starts with `./`, `../`, `~/` or
`/` (on Windows also `.\`, `..\`, `\` or a drive letter), or is the name of a
package file that exists. The `local::` prefix forces a path, whatever it
looks like.

## Installing only the dependencies

`--no-install-self` installs the dependencies of the local packages (paths)
named on the command line, but not the local packages themselves, e.g. to
set up a library for working on a package from its source directory:

```
rig pkg install --no-install-self --dev .
```

`--no-install-project` is an alias of `--no-install-self`, for consistency with
`rig proj sync`.

A local package is still installed if another package that is being
installed depends on it.

## Dev dependencies

By default rig installs the hard dependencies only: `Depends`, `Imports` and
`LinkingTo`, i.e. the packages that need to be installed to use the package.
`--dev` also installs the soft dependencies, `Suggests` and `Enhances`, which are
typically only needed to run the tests, build the vignettes or use some
optional feature.

A package sometimes has dev dependencies that are not in the repositories
rig installs from. Those cannot be installed, and by default rig reports
them and errors. See `--ignore-unavailable` to ignore them.

## Binary and source packages

A binary package is a package that has already been built for your platform
and R version. Installing one is unpacking it into the library, so rig does
that itself and never starts R.

A package with no binary build is installed from its source tarball, with `R
CMD INSTALL`, which does start R, and needs whatever that package needs to
compile. The output of the compilation goes into a log file per package, in
a `_logs` directory inside the library, and rig points at the log when an
installation fails.

`--platform` installs for a platform other than this machine's, e.g.
`--platform x86_64-unknown-linux-gnu-ubuntu-24.04` (see [`rig system
detect-platform`](system.qmd#rig-system-detect-platform) for the platform strings rig takes), and `--platform source`
installs source packages only.

`--prefer-binary` trades a newer version for an older one that has a binary
build, which is useful when compiling is expensive; it takes the number of
versions to look back through, e.g. `--prefer-binary=5`, and defaults to 3.
To turn it on by default, set the `prefer-binary` [config](config.qmd) entry;
`--prefer-binary=0` turns it off for one run.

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

## Excluding newer package versions

`--exclude-newer` ignores CRAN and Bioconductor package versions published
after a date, e.g. `--exclude-newer 2025-06-01`, or after a span back from
today, e.g. `--exclude-newer "7 days"`. See [`rig proj lock`](proj.qmd#rig-proj-lock) for the accepted
formats and details. The `PACKAGES` files of other repositories have no
publication dates, so their versions are never excluded. To use a cutoff by
default, set the `exclude-newer` [config](config.qmd) entry.

## Caching package builds

rig caches the packages that it compiles and uses it in subsequent
installations to avoid recompiling the same package. A locally build cached
binary belongs to a specific platform, minor R version, source package, set
of versions of the packages it is compiled against, and set of
`~/.R/Makevars` files. Change any of those and the package is compiled again.

`--no-cache` turns all of this off for one run: rig then downloads the
repository metadata and the package files again, compiles every source
package rather than unpacking one it built earlier, and adds nothing to the
cache. See [`rig config`](config.qmd) .

## Skipping already installed packages

rig does not install a package that is already installed and up to date, so
running the same command twice does nothing the second time.

rig makes sure that installed packages are ABI compatible and reinstalls
packages as needed to make sure that a package with `LinkingTo` dependencies
is build against the installed version of those dependencies.

rig may reinstall more packages than needed if cannot determine `LinkingTo`
compatibility of an installed package, typically this happens if that
package was not installed with rig.

Use `--reinstall` to installs everything in the resolution.

## Which library

By default rig installs into the default library of the default R version,
i.e. the library that [`rig library default`](library.qmd) reports, and the one R installs
packages into.

`--library` (`-l`) selects another library. It takes either the name of a
library of the R version, as [`rig library list`](library.qmd) prints them, or the path of a
library directory. A library name is tried first, so prefix a relative path
with `./` (or use an absolute path) if it happens to share a name with a
library:

```
rig pkg install --library myproject cli
rig pkg install --library /usr/lib/R/site-library cli
```

`--r-version` (`-r`) selects the library of another R version, instead of the
default one, as it does for the [`rig library`](library.qmd) commands.

In [admin mode](../admin-vs-user-mode.qmd) the site and system libraries of an R installation belong to
the administrator, so installing into them needs `sudo` (an administrator
account on Windows). Your own user library never does.
