List the installed tools [alias: ls]

## Description

List the installed tools, with their versions and commands. `--show-paths`
also shows the tool directories and the links of the commands.

With `--json`, rig prints a JSON array to the standard output, with one entry
for each installed tool. The fields are `name`, `backend`, `id` (e.g.
`bin:pandoc`), `version`, `requirement` (empty if none), `path` and `entrypoints`.
Each entry point has `name`, `path` (the executable) and `install_path` (its link
in the binary directory).

## Examples

```sh
rig tool list
rig tool list --show-paths
rig tool list --json
```
