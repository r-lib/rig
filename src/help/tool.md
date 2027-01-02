Install and run command line tools from R packages

## Description

Install and run the command line apps of R packages, and other command line
tools that are often needed for R development, e.g. Quarto, Pandoc or Air.

A tool is the name of an R package that has commands, e.g. `btw`. rig
installs the package and its dependencies into a separate library that only
this tool uses, and puts the package's commands into the binary directory.
The tool always runs with the R version it was installed for. See [Commands
of a package](#commands-of-a-package) below for which files are commands.

Tools with a `bin:` prefix, e.g. `bin:pandoc`, are not R packages, see [External
tools](#external-tools) below.

Each tool has one installed version. To pick a version, add it after an `@`:
`btw@1.5.1` is exactly version 1.5.1, `btw@latest` is the newest version. You
can also use a requirement, as in `rig proj add`, e.g. `btw@~1.5` or `btw@>=
1.4, < 2`. Note that a bare version means exactly that version here, not the
newest compatible one. Quote requirements with spaces or `<` and `>` in the
shell.

`rig tool run` runs a tool without installing it, or runs another version
than the installed one, from rig's cache.

`rig tool` works in both [user mode and admin mode](../admin-vs-user-mode.qmd):

- In user mode the tools go into your home directory,
  `~/.local/share/rig/tools` (`%APPDATA%\rig\data\tools` on Windows), and their
  commands into `~/.local/bin` (`%USERPROFILE%\.local\bin` on Windows).
- In admin mode the tools are installed for all users, into `/opt/rig/tools`
  (`C:\Program Files\R\rig-tools` on Windows), and their commands go into
  `/usr/local/bin` (`C:\Program Files\R\bin` on Windows). rig downloads and
  builds the tools as the calling user, in their cache, then uses `sudo` (an
  administrator prompt on Windows) to copy them into place. Only `rig tool
  install`, `rig tool upgrade` and `rig tool uninstall` need administrator
  rights.

## Commands of a package

The commands of a package are the `.R` files in its `exec` directory that have
a first line that starts with `#!/` and names `Rscript` or `Rapp`, e.g.
`#!/usr/bin/env Rscript`. These are the same files that
`Rapp::install_pkg_cli_apps()` uses. The name of the command is the file name
without `.R`, unless the script sets another name in its `#|` comments.

## External tools

External tools are programs that are not R packages. They have a `bin:`
prefix, because some of them have the same name as an R package. `rig tool
list --available` lists them. They do not use R, so the options for R
versions and R packages do not work with them.

rig keeps every version of an external tool that it downloads in its cache,
so switching to another version does not need to download it again.

## Tool groups

A tool group has an `@` prefix, and stands for several external tools in `rig
tool install`, `rig tool upgrade` and `rig tool uninstall`:

- `@check`: the tools that `R CMD check` uses: `bin:checkbashisms`, `bin:tidy`,
  `bin:qpdf` and `bin:ghostscript`.

`rig tool list --available` lists the groups as well.

## Examples

```sh
rig tool install btw
rig tool install 'btw@~1.5'
rig tool install --from posit-dev/btw btw
rig tool run btw --help
rig tool list
rig tool upgrade --all

rig tool list --available
rig tool install bin:quarto bin:pandoc
rig tool install @check
rig tool run bin:air --version
```
