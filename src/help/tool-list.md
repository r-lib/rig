List the installed or the available tools [alias: ls]

## Description

List the installed tools, with their versions and commands. `--show-paths`
also shows the tool directories and the links of the commands.

`--available` lists the tools that rig can install on this platform instead,
with a short description and the tool's homepage. Tools that need a newer
system, e.g. a newer glibc on Linux, are left out. This works in admin mode
as well.

`--available-versions <tool>` lists the released versions of a tool, newest
first, and marks the installed version and the versions in the cache. Add a
version requirement to list only the matching versions, e.g.
`bin:quarto@~1.7`. rig does not check that every version has a build for this
platform. This works in admin mode as well.

With `--json`, rig prints a JSON array to the standard output, with one entry
for each installed tool. The fields are `name`, `backend`, `id` (e.g.
`bin:pandoc`), `version`, `requirement` (empty if none), `path` and `entrypoints`.
Each entry point has `name`, `path` (the executable) and `install_path` (its link
in the binary directory). With `--available` the fields are `name`, `backend`,
`id`, `description` and `homepage`. With `--available-versions` they are `version`,
`installed` and `cached`.

## Examples

```sh
rig tool list
rig tool list --show-paths
rig tool list --json
rig tool list --available
rig tool list --available-versions bin:pandoc
rig tool list --available-versions "bin:quarto@>=1.7"
```
