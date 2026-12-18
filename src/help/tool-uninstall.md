Uninstall command line tools [alias: rm]

## Description

Uninstall tools, and remove their commands from the binary directory. `--all`
uninstalls every tool.

The downloaded versions stay in the cache, and so do the R packages of R
package tools. Use `rig cache clean tools` to remove the cached tools.

## Examples

```sh
rig tool uninstall bin:jarl
rig tool uninstall lintr
rig tool uninstall --all
```
