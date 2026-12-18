Install and run command line tools

## Description

Install and run command line tools that are often needed for R development,
e.g. Quarto, Pandoc or Air, and the command line apps of R packages. `rig
tool` works like `uv tool`, the tool manager of the uv Python package manager.

There are two kinds of tools. External tools have a `bin:` prefix, e.g.
`bin:pandoc`, because some of them have the same name as an R package. `rig
tool list --available` lists them. A name without a prefix, e.g. `lintr`, is
an R package. rig installs the package and its dependencies into a
separate, locked library for the tool, pins the R version, and links the
package's commands into the binary directory. The commands are the `.R` files
in the package's `exec` directory that start with an `Rapp` or `Rscript` shebang,
the same as for Rapp's `install_pkg_cli_apps()`.

Each tool has one installed version, in its own directory in the tool
directory (see `rig tool dir`). rig links its commands into the binary
directory, `~/.local/bin` (`%USERPROFILE%\.local\bin` on Windows), next to the
quick links of R. rig keeps every version it downloads in its cache, so
switching to another version, or running another version with `rig tool run`,
does not need to download it again.

`rig tool` only works in [user mode](../admin-vs-user-mode.qmd) for now. Switch to user mode with `rig
system user-mode`, or use the `--user` flag. Admin mode support will come
later.

To pick a version, add it after an `@`: `bin:pandoc@3.8` is exactly version
3.8, `bin:pandoc@latest` is the newest version. You can also use a
requirement, as in `rig proj add`, e.g. `bin:pandoc@~3.8` or `bin:pandoc@>= 3, <
4`. Note that a bare version means exactly that version here, not the newest
compatible one. Quote requirements with spaces or `<` and `>` in the shell.

## Examples

```sh
rig tool list --available
rig tool install bin:quarto bin:pandoc
rig tool list
rig tool run bin:air --version
rig tool install lintr
rig tool install --from r-lib/lintr lintr
rig tool upgrade --all
```
