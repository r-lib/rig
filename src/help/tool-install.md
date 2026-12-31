Install command line tools [alias: add]

## Description

Install one or more tools, and link their commands into the binary
directory.

If the tool is already installed and the installed version matches the
requested version, rig does nothing, unless you use `--reinstall`. If you ask
for another version, it replaces the installed one. Versions that rig
downloaded before come from the cache, so switching back and forth is fast
and works offline.

rig keeps the version requirement you give, and `rig tool upgrade` stays
within it. E.g. after `rig tool install 'bin:pandoc@~3.8'`, `rig tool upgrade
bin:pandoc` installs the newest 3.8.x version.

rig does not replace a file in the binary directory that it did not
install, or that belongs to another tool. Use `--force` to replace it.

rig downloads tools from their GitHub releases, or from
https://github.com/r-hub/rtools/releases.

A [tool group](#tool-groups) installs every tool of the group. rig skips, with a warning,
the tools of the group that do not run on this system.

## Examples

```sh
rig tool install bin:quarto
rig tool install bin:pandoc@3.8.3
rig tool install 'bin:pandoc@>= 3.7, < 3.9'
rig tool install bin:air bin:jarl
rig tool install @check
```
