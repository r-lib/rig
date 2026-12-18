List the installed or the available tools [alias: ls]

## Description

List the installed tools, with their versions and commands, and the R
version of R package tools. `--show-paths` also shows the tool directories
and the links of the commands.

`--available` lists the tools that rig can install on this platform instead,
with a short description and the tool's homepage. Tools that need a newer
system, e.g. a newer glibc on Linux, are left out. This works in admin mode
as well. R packages are not listed: any package with commands can be a
tool, and the repository metadata does not say which packages have
commands.

`--available-versions <tool>` lists the released versions of a tool, newest
first, and marks the installed version and the versions in the cache. Add a
version requirement to list only the matching versions, e.g.
`bin:quarto@~1.7`. rig does not check that every version has a build for this
platform. This works in admin mode as well. It only works for `bin:` tools:
whether an R package has commands can change from version to version, and
the repository metadata does not say which versions have them.

With `--json`, rig prints a JSON array to the standard output, with one entry
for each installed tool. The fields are `name`, `backend`, `id` (e.g.
`bin:pandoc`), `version`, `requirement` (empty if none), `path` and `entrypoints`.
Each entry point has `name`, `path` (the executable) and `install_path` (its link
in the binary directory). R package tools also have `r_version`, `with` and
`source` (the `--from` reference, empty for a repository package). With
`--available` the fields are `name`, `backend`, `id`, `description` and `homepage`.
With `--available-versions` they are `version`, `installed` and `cached`.

## Examples

```sh
rig tool list
rig tool list --show-paths
rig tool list --json
rig tool list --available
rig tool list --available-versions bin:pandoc
rig tool list --available-versions "bin:quarto@>=1.7"
```
