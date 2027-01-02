Manage rig configuration

## Description

Manage the rig configuration file.

rig reads a number of settings from a configuration file. The configuration
file is a JSON file, `rig config config-file-path` prints its path, and `rig
system dirs` shows it together with the other directories rig uses.

Most settings can also be overridden with an environment variable. The
environment variable takes precedence over the configuration file, and the
configuration file takes precedence over rig's built-in default.

## Configuration entries

- `mode` (`RIG_MODE`): the installation mode, either `user` or `admin`, see [user
  and admin mode](../admin-vs-user-mode.qmd) . Defaults to `admin`.

- `binary-dir` (`RIG_BINARY_DIR`): the directory rig puts the quick links
  (`R-4.5.1`, `R-release`, etc.) into. Defaults to `/usr/local/bin` in admin mode
  and `~/.local/bin` in user mode. On Windows the defaults are `C:\Program
  Files\R\bin` and `%USERPROFILE%\.local\bin`.

- `data-dir` (`RIG_DATA_DIR`): rig's data directory. It holds the R
  installations (in `r`, unless `r-install-dir` is set), the tools of `rig tool`
  (in `tools`, unless `tool-dir` is set) and on Linux the files that the
  portable R builds share. On Windows it holds the Rtools installations as
  well (in `rtools`, unless `rtools-install-dir` is set). Defaults to
  `~/.local/share/rig` (`%APPDATA%\rig\data` on Windows) in user mode. In admin
  mode there is no data directory by default: R goes into the platform's
  system-wide location, and the shared files on Linux into `/opt/rig`. On
  Windows this entry only applies in user mode. This is not the directory
  of the configuration file, see `rig config config-file-path`.

- `r-install-dir` (`RIG_R_INSTALL_DIR`): the root directory of the R
  installations, i.e. the directory that holds the directories of the
  individual R versions. Defaults to the platform's system-wide location in
  admin mode (`/opt/R` on Linux, `/Library/Frameworks/R.framework` on macOS,
  `C:\Program Files\R` on Windows), and to `r` in the data directory, i.e.
  `~/.local/share/rig/r` (`%APPDATA%\rig\data\r` on Windows) in user mode.
  Setting it moves only the R installations: the other files rig keeps in
  the data directory stay there. Use `data-dir` to move all of them. On
  Windows this entry only applies in user mode; the admin-mode root is
  fixed, because it also depends on the architecture.

- `rtools-install-dir` (`RIG_RTOOLS_INSTALL_DIR`): Windows only, the directory
  that holds the Rtools installations. Defaults to `C:\` in admin mode (so
  Rtools 4.5 goes into `C:\rtools45`) and to `rtools` in the data directory,
  i.e. `%APPDATA%\rig\data\rtools`, in user mode.

- `tool-dir` (`RIG_TOOL_DIR`): the directory of the tools that [`rig tool`](tool.qmd)
  installs. Defaults to `tools` in the data directory, i.e.
  `~/.local/share/rig/tools` (`%APPDATA%\rig\data\tools` on Windows), in user
  mode, and to `/opt/rig/tools` (`C:\Program Files\R\rig-tools` on Windows) in
  admin mode.

- `download-dir` (`RIG_DOWNLOAD_DIR`): the directory rig downloads the R (and
  on Windows the Rtools) installers into, before installing them. Defaults
  to `rig-<uid>` in the system temporary directory, e.g. `/tmp/rig-1000`, and
  to `rig` under `%TEMP%` on Windows. The user id is part of the default name
  on purpose: in [admin mode](../admin-vs-user-mode.qmd) rig downloads as `root`, in user mode as the
  calling user, and a directory shared between them would only be writable
  by whoever created it first. For the same reason rig refuses to use the
  default directory if it is a symbolic link, or if it is owned by another
  user, or if other users can write into it. A directory you configure here
  is created but not checked.

- `no-cache` (`RIG_NO_CACHE`): set it to `true` to stop rig from using its cache,
  the same as passing `--no-cache`. rig then neither reads nor writes cached
  files: it downloads the repository metadata, the binary package indices
  and the package files again, compiles a source package instead of
  unpacking a build it made earlier, and downloads an R or Rtools installer
  again instead of reusing the one in the download directory. What it
  downloads and builds goes into a temporary directory that is removed when
  rig exits, so the cached files are left exactly as they were. Log files
  are the exception, see `cache-dir`. Defaults to `false`. This is meant for
  debugging and for the occasional run that must not trust anything cached;
  it makes rig considerably slower, so it is a poor thing to turn on
  permanently.

- `cache-dir` (`RIG_CACHE_DIR`, `--cache-dir`): the directory rig keeps its cache
  in: the downloaded repository metadata and package files, packages rig
  built from source, git mirrors and the environments of scripts. Defaults
  to the platform's per-user cache location, e.g. `~/.cache/rig` on Linux (or
  `$XDG_CACHE_HOME/rig`), `~/Library/Caches/com.gaborcsardi.rig` on macOS and
  `%LOCALAPPDATA%\gaborcsardi\rig\cache` on Windows. On Linux and Windows the
  rig log files are also written into a `logs` directory inside it, even if
  `no-cache` / `--no-cache` is in effect. The log file gets the debug messages
  of every run. To see them on the screen, use `-v`, or set the `RIG_LOG`
  environment variable to a filter, e.g. `RIG_LOG=rig=debug`.

- `concurrent-downloads` (`RIG_CONCURRENT_DOWNLOADS`): the maximum number of
  downloads rig performs at the same time, e.g. when downloading package
  files for a project. Defaults to `50`.

- `concurrent-installs` (`RIG_CONCURRENT_INSTALLS`): the maximum number of
  packages [`rig proj sync`](proj.qmd#rig-proj-sync) installs at the same time, unless overridden with
  its own `--max-concurrent` flag. Defaults to the number of CPU cores.

- `metadata-lock-timeout` (`RIG_METADATA_LOCK_TIMEOUT`): when several rig
  processes share a cache, only one of them updates the metadata of a
  repository at a time, and the others wait for it to finish. This entry is
  the longest time, in seconds, that rig waits. After that it updates the
  metadata itself, without waiting any longer. Defaults to `600`, i.e. 10
  minutes.

- `prefer-binary` (`RIG_PREFER_BINARY`): the default for `--prefer-binary` in [`rig
  pkg install`](pkg.qmd#rig-pkg-install) and the [`rig proj`](proj.qmd) commands: `true` looks back through the three
  newest versions of a package for one with a binary build, a number gives
  how many versions to look back through, and `false` or `0` turns it off. The
  command line flag and `prefer-binary` in a project's `rproj.toml` take
  precedence. Defaults to `false`.

- `exclude-newer` (`RIG_EXCLUDE_NEWER`): the default for `--exclude-newer` in [`rig
  pkg install`](pkg.qmd#rig-pkg-install) and the [`rig proj`](proj.qmd) commands: a date, e.g. `2025-06-01`, or a span
  back from today, e.g. `7 days`. Package versions published after it are
  ignored. The command line flag and `exclude-newer` in a project's
  `rproj.toml` take precedence. Not set by default.

- `sysreqs` (`RIG_SYSREQS`): Linux only. What [`rig pkg install`](pkg.qmd#rig-pkg-install) and [`rig proj sync`](proj.qmd#rig-proj-sync)
  do with the OS packages that the R packages need, see their help:
  - `auto`, the default: install them on the Linux distributions that the
    system requirements rules know, and quietly skip them on others.
  - `true`: the same, but also warn on other distributions.
  - `print`: show the missing OS packages and the commands that install them,
    but do not run the commands.
  - `false`: do nothing.

  If neither this entry nor `RIG_SYSREQS` is set, rig also respects pak's
  `PKG_SYSREQS=false` environment variable.

- `sysreqs-sudo` (`RIG_SYSREQS_SUDO`): how rig installs OS packages when it
  does not run as `root`. `auto`, the default, uses `sudo` if it works without a
  password, and otherwise prints the commands for you to run; `true` always
  uses `sudo`, even if it asks for a password; `false` never uses it.

- `sysreqs-update` (`RIG_SYSREQS_UPDATE`): whether to update the package index
  (`apt-get update`, `zypper refresh`, `apk update`) before installing OS
  packages. Defaults to `true`.

- `sysreqs-rules-url` (`RIG_SYSREQS_RULES_URL`): where rig downloads the [system
  requirements rules](https://github.com/r-hub/r-system-requirements) from, a gzipped tarball of the repository. rig
  downloads them at most once a day, and uses the copy built into rig if it
  cannot download them.

- `vulns` (`RIG_VULNS`): whether rig looks up the known vulnerabilities of
  packages from the vulnerabilities API of Posit Package Manager, for the
  warnings of [`rig proj lock`](proj.qmd#rig-proj-lock) and [`rig pkg install`](pkg.qmd#rig-pkg-install), and for [`rig audit`](audit.qmd).
  Defaults to `true`. Vulnerabilities in the extended metadata of a
  repository are reported either way.

- `ppm-blocks` (`RIG_PPM_BLOCKS`): whether rig asks a Posit Package Manager
  instance of your own which package versions it blocks, so that [`rig proj
  lock`](proj.qmd#rig-proj-lock) and [`rig pkg install`](pkg.qmd#rig-pkg-install) do not pick them, and [`rig audit`](audit.qmd) reports them.
  Defaults to `true`. Blocked versions in the extended metadata of a
  repository are used either way.

- `ppm-address` (`PACKAGEMANAGER_ADDRESS`): the base URL of a Posit Package
  Manager instance, e.g. `https://ppm.acme.com`. The [`rig ppm`](ppm.qmd) commands query
  it, and new R installations use its repositories instead of the public
  ones, see ["Your own Package Manager" in `rig repos --help`](repos.qmd#rig-repos). Defaults to the
  public P3M, `https://p3m.dev`. Unlike the environment variable, the
  configuration entry also works when rig runs through `sudo`, or from the
  macOS menu bar app.

- `sandbox` (`RIG_SANDBOX`, `--sandbox`): Linux only. Whether rig builds source
  packages in a lightweight sandbox, restricting writes outside the build
  directory (in keeping with CRAN policy). Builds can still read everything
  the user can and use the network.

  The sandbox is best effort. Newer kernels give more protection, e.g. from
  Linux 7.1 the sandbox also stops builds from connecting to Unix sockets
  outside the sandbox.

  - `off`, the default: no sandbox.
  - `auto`: use the sandbox if the host machine supports it (which generally
    requires Linux 6.2 or later), and warn if it does not.
  - `required`: require use of the sandbox and fail otherwise.

- `positron-setup`: [user mode](../admin-vs-user-mode.qmd) only. Set it to `false` to stop rig from updating
  Positron's settings: adding its R installation root to
  `positron.r.customRootFolders`, and pointing
  `positron.r.interpreters.default` at the [default](default.qmd) R version. Any other
  value, and the default, keep the Positron setup on.

- `userlibrary`: a JSON object that maps R versions to user library paths.
  rig maintains this entry itself, as a cache for the `rig library` commands;
  you don't normally need to edit or set it.

`rig config list` lists the entries that are currently in the configuration
file, which is typically fewer than the entries above, because rig only
writes an entry once you set it. `rig config delete` removes an entry from
the configuration file, so rig uses its built-in default for it again,
unless the corresponding environment variable is set.
