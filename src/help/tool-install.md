Install command line tools [alias: add]

## Description

Install one or more tools, and link their commands into the binary
directory.

A tool is an R package that has commands, e.g. `btw` or `btw@>=1.4`. rig
installs the package, with its dependencies, into a private library in the
tool's directory, with a lock file, and links all commands of the package.
Tools with a `bin:` prefix are [external tools](#external-tools), and a [tool group](#tool-groups) installs
every external tool of the group. rig skips, with a warning, the tools of
the group that do not run on this system.

If the tool is already installed and the installed version matches the
requested version, rig does nothing, unless you use `--reinstall`, or change
the options of the tool. If you ask for another version, it replaces the
installed one.

rig keeps the version requirement you give, and `rig tool upgrade` stays
within it. E.g. after `rig tool install 'btw@~1.5'`, `rig tool upgrade btw`
installs the newest 1.5.x version.

rig does not replace a file in the binary directory that it did not
install, or that belongs to another tool, or a launcher that
`Rapp::install_pkg_cli_apps()` wrote. Use `--force` to replace it.

In [admin mode](../admin-vs-user-mode.qmd) rig downloads and builds the tools as the calling user, in
their cache, then uses `sudo` (an administrator prompt on Windows) to copy
them into place, for all users.

## Package sources

`--from` names the package if it is not a package of a repository, or if the
command is not named like the package. It takes the same references as `rig
proj add`, e.g. `posit-dev/btw`, `posit-dev/btw@v1.5.1`, `url::<url>` or a local
path like `./mypkg`. The argument after the options is then a command of the
package.

`--with` adds more packages to the tool's library, e.g. ones that a command
needs, but the package does not depend on. `--exclude-newer` ignores package
versions published after a date.

rig keeps the `--from`, `--with`, `--exclude-newer` and `--startup-files` settings
for `--reinstall` and `rig tool upgrade`.

## R version

Each tool uses the R version it was installed for: the default R version,
or the one `--r-version` names. The R version must be installed already.
Changing the default R version does not change the tools. `--reinstall` moves
a tool to the current default R version, or to the one `--r-version` names.

## Startup files

The commands do not read the `.Rprofile` and `.Renviron` files of the current
directory, or `~/.Rprofile`, so a tool works the same way in every R project.
They do read `~/.Renviron`. With `--startup-files` R reads all its startup
files as usual, including the ones of the current directory, and
`--no-startup-files` switches back.

## Installing external tools

rig downloads external tools from their GitHub releases, or from
https://github.com/r-hub/r-tools/releases. Versions that rig downloaded
before come from the cache, so switching back and forth is fast and works
offline. `--with`, `--r-version`, `--exclude-newer` and `--startup-files` do not
work with external tools.

## Examples

```sh
rig tool install btw
rig tool install btw@1.5.1
rig tool install 'btw@>= 1.4, < 2'
rig tool install --r-version 4.5 btw
rig tool install --from posit-dev/btw btw
rig tool install --from ./mypkg mycommand
rig tool install --with cli mypkg

rig tool install bin:quarto
rig tool install 'bin:pandoc@~3.8'
rig tool install @check
```
