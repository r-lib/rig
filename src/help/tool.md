Install and run command line tools

## Description

Install and run command line tools that are often needed for R development,
e.g. Quarto, Pandoc or Air. `rig tool` works like `uv tool`, the tool manager
of the uv Python package manager.

External tools have a `bin:` prefix, e.g. `bin:pandoc`, because some of them
have the same name as an R package. Later `rig tool` will also install tools
from R packages, these will have no prefix.

`rig tool list --available` lists the tools that rig can install.

Tool groups have an `@` prefix. A group stands for several tools in `rig tool
install`, `rig tool upgrade` and `rig tool uninstall`, see [Tool groups](#tool-groups) below.

Each tool has one installed version, in its own directory in the tool
directory (see `rig tool dir`). rig links its commands into the binary
directory, next to the quick links of R. rig keeps every version it
downloads in its cache, so switching to another version, or running another
version with `rig tool run`, does not need to download it again.

`rig tool` works in both [user mode and admin mode](../admin-vs-user-mode.qmd):

- In user mode the tools go into your home directory,
  `~/.local/share/rig/tools` (`%APPDATA%\rig\data\tools` on Windows), and their
  commands into `~/.local/bin` (`%USERPROFILE%\.local\bin` on Windows).
- In admin mode the tools are installed for all users, into `/opt/rig/tools`
  (`C:\Program Files\R\rig-tools` on Windows), and their commands go into
  `/usr/local/bin` (`C:\Program Files\R\bin` on Windows). rig downloads the
  tools as you, into your cache, then uses `sudo` (an administrator prompt on
  Windows) to install them. `rig tool install`, `rig tool upgrade` and `rig tool
  uninstall` need this, the other commands do not.

To pick a version, add it after an `@`: `bin:pandoc@3.8` is exactly version
3.8, `bin:pandoc@latest` is the newest version. You can also use a
requirement, as in `rig proj add`, e.g. `bin:pandoc@~3.8` or `bin:pandoc@>= 3, <
4`. Note that a bare version means exactly that version here, not the newest
compatible one. Quote requirements with spaces or `<` and `>` in the shell.

## Tool groups

- `@check`: the tools that `R CMD check` uses: `bin:checkbashisms`, `bin:tidy`,
  `bin:qpdf` and `bin:ghostscript`.

`rig tool list --available` lists the groups as well.

## Examples

```sh
rig tool list --available
rig tool install bin:quarto bin:pandoc
rig tool install @check
rig tool list
rig tool run bin:air --version
rig tool upgrade --all
```
