Upgrade command line tools

## Description

Upgrade tools to their newest version. If you installed a tool with a
version requirement, the new version will also match it. Use `rig tool
install` to change the requirement. `--all` upgrades every tool. A [tool group](#tool-groups)
upgrades the installed tools of the group.

For an R package tool, rig locks the tool's environment again, with all
packages allowed to upgrade, then installs the new versions and updates the
commands. The tool keeps its R version, `--with` packages and `--exclude-newer`
date.

## Examples

```sh
rig tool upgrade bin:quarto
rig tool upgrade lintr
rig tool upgrade @check
rig tool upgrade --all
```
