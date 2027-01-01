Upgrade command line tools

## Description

Upgrade tools to their newest version. If you installed a tool with a
version requirement, the new version will also match it. Use `rig tool
install` to change the requirement. `--all` upgrades every tool. A [tool group](#tool-groups)
upgrades the installed tools of the group.

For a tool from an R package, rig upgrades the package and all its
dependencies, and updates the commands. The tool keeps its R version, and
its `--from`, `--with`, `--exclude-newer` and `--startup-files` settings.

## Examples

```sh
rig tool upgrade btw
rig tool upgrade bin:quarto
rig tool upgrade @check
rig tool upgrade --all
```
