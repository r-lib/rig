Uninstall command line tools [alias: rm]

## Description

Uninstall tools, and remove their commands from the binary directory. `--all`
uninstalls every tool. A [tool group](#tool-groups) uninstalls the installed tools of the
group.

The downloaded R packages and external tools stay in the cache. Use `rig
cache clean --category tools` to remove the cached tools.

## Examples

```sh
rig tool uninstall btw
rig tool uninstall bin:jarl
rig tool uninstall @check
rig tool uninstall --all
```
