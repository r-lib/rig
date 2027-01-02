Install one or more R versions [alias: install]

## Description

Download and install an R version, from the official sources. It keeps the
already installed R versions, except on macOS in [admin mode](../admin-vs-user-mode.qmd), where patch
versions of the same minor overwrite each other.

On macOS and Windows rig uses the R builds at <https://cran.r-project.org>.
On Linux rig uses the Posit R builds
from <https://github.com/rstudio/r-builds>.

On Linux, in user mode rig always installs a portable build, selected for
your C library (glibc or musl): `manylinux_2_34` for glibc 2.34 or newer,
`manylinux_2_28` for glibc 2.28 to 2.33, and `musllinux_1_2` for musl. In admin
mode rig installs a distro-specific build by default, but you can install a
portable build instead with `--platform linux-portable` (or a specific
portable platform, e.g. `--platform linux-manylinux-2.28` or `--platform
linux-manylinux-2.34`; `manylinux_2_28` and `manylinux-2_28` work, too). If
there is no distro-specific build for your platform, rig falls back to a
portable build automatically. Admin-mode portable builds are installed into
`/opt/R/<version>`, just like distro-specific builds. The portable builds are
newer and less tested than the distro-specific ones, so please report
problems at <https://github.com/r-lib/rig/issues>.

The portable builds bundle the fontconfig library, but no fontconfig
configuration and no fonts, so on a minimal system R cannot render text at
all. After installing a portable build rig therefore writes a `fonts.conf`
and downloads a small set of fallback fonts, next to the R installations
(see `rig system dirs --fonts`), and points R at them. The configuration also
lists the standard system font directories, so your own fonts keep working.
Use `--without-fonts` to skip the font download and use only the fonts that
are already installed on the system. Setting `FONTCONFIG_FILE` yourself
overrides all of this. Set `RIG_FONTS_URL` (and optionally `RIG_FONTS_SHA256`)
to download the fonts from a mirror instead.

The desired R version can be specified in various ways:

- `rig add devel` adds the latest available development version,
- `rig add next` is the next version (patched, alpha, beta, rc, etc.),
- `rig add release` adds the latest release.
- `rig add x.y.z` adds a specific version.
- `rig add x.y` adds the latest release within the `x.y` minor branch.
- `rig add oldrel/n` adds the latest release within the `n`th previous minor
  branch (`oldrel` is the same as `oldrel/1`, and `oldrel-n` is the same as
  `oldrel/n`).
- `rig add <url>` uses a build from `<url>`.
- `rig add renv.lock` (or a path to one, e.g. `rig add path/to/renv.lock`) adds
  the R version recorded in an [renv](https://rstudio.github.io/renv/) lock file.

You can add several R versions at once, e.g. `rig add 4.5 release devel`.
Requests that mean the same R version, e.g. `4.6` and `release`, or `4.4` and
`4.4.3`, install it only once. If some versions fail to install, rig still
installs the others, and then exits with an error.

On macOS and Windows you can add an architecture suffix to a version number
or a symbolic version, to select the build to install: `-x86_64`, or `-arm64`
(`-aarch64` is the same). E.g. on an arm64 machine `rig add 4.5 4.5-x86_64`
installs both the arm64 and the x86_64 build of the latest R 4.5.x. The
suffix overrides `--arch`, which still applies to the versions without a
suffix. There are no arm64 builds for R versions before 4.1.0 on macOS, and
before 4.4.0 on Windows.

In user mode rig installs R into your home directory and never needs `sudo`.
In admin mode you usually need to run this command with `sudo`: `sudo rig add
...`, otherwise rig will need to ask for your password.

In admin mode on macOS rig cannot add multiple R versions from the same
minor branch. E.g. it is not possible to have R 4.6.0 and R 4.6.1 installed
at the same time. Adding one of them will automatically remove the other.
In user mode there is no such restriction.

If no default R version is set yet, `rig add` makes the new version (the
first one, if you add several) the default, as `rig default` would. In user
mode that creates the `R` and `Rscript` quick links, and registers the version
with RStudio and Positron: on macOS rig installs a LaunchAgent that sets
`RSTUDIO_WHICH_R` at login. In admin mode it creates the `R` and `Rscript` quick
links in `/usr/local/bin` (`C:\Program Files\R\bin` on Windows), updates the
`Current` link of the R framework on macOS, and records the default R version
in the registry on Windows. Use `--no-default` to leave the default alone and
only install R, e.g. when another tool runs rig and manages the R versions
itself.

In user mode rig also puts its quick-link directory (`~/.local/bin`,
`%USERPROFILE%\.local\bin` on Windows) on the PATH when it is missing: it
adds a line to the shell startup files on macOS and Linux, and prepends the
directory to the user PATH in the registry on Windows. `--without-path` skips
that as well.

If the requested version is already installed, `rig add` does nothing (other
than making sure any implied alias, e.g. `release`, still points at it)
instead of reinstalling it. Use `--reinstall` to reinstall anyway. R-devel
and R-next are rebuilt daily under the same version number, so `rig add
devel` and `rig add next` reinstall them, unless the installer has not changed
(has the same HTTP ETag) since rig last installed it.

With `--json`, `rig add` prints a JSON object to the standard output about the
R version it installed, or about the already installed version it kept. The
fields are the same as in `rig list --json` (`name`, `default`, `version`, `aliases`,
`path`, `binary`), plus `new-install`, which is `true` if rig installed R now and
`false` if it kept an existing installation. `default` tells whether this
version is the default one after `rig add` finished. If you add several R
versions, it prints an array of these objects, one for each R version. All
other messages go to the standard error.

You can use `rig add` to install Rtools:

```sh
rig add rtools
```

will install all Rtools versions that are needed for the currently
installed R versions. You can also request a specific Rtools version, e.g.
`rig add rtools45`. `rig add rtools` does not support `--json`, use `rig rtools
add --json` instead.

In user mode rig installs R and Rtools into your user profile, without
administrator rights. In admin mode you need an administrator account to
run this command.

## Examples

```sh
# Add the latest development snapshot
rig add devel

# Add the latest release
rig add release

# Install specific version
rig add 4.6.1

# Install a version and print information about it as JSON
rig add --json release

# Install latest version within a minor branch
rig add 4.6

# Install several versions at once
rig add 4.5 release devel

# Install the R version an renv.lock file requires
rig add renv.lock

# Install arm64 build of R (default on arm64 machines)
rig add -a arm64 release

# Install x86_64 build of R (default on x86_64 machines)
rig add -a x86_64 release

# Install both the arm64 and x86_64 builds on an arm64 machine
rig add release release-x86_64

# Install all needed Rtools versions (Windows only)
rig add rtools
```
