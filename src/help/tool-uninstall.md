Uninstall command line tools [alias: rm]

## Description

Uninstall tools, and remove their commands from the binary directory. `--all`
uninstalls every tool.

The downloaded versions stay in the cache. Use `rig cache clean tools` to
remove them.

## Examples

```sh
rig tool uninstall bin:jarl
rig tool uninstall --all
```
