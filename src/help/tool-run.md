Run a command of a tool

## Description

Run a tool's command, with the given arguments, without installing it.

If the tool is installed, and the installed version matches the version you
ask for, rig runs the installed version. Otherwise rig runs the tool from
the cache, and downloads it first if needed. This does not change the
installed version, and does not link any commands. `--isolated` always uses
the cache, even if the tool is installed.

By default rig runs the command named like the tool, e.g. `rig tool run btw`
runs the `btw` command of the btw package. Use `--from` to run another command,
e.g. `rig tool run --from mypkg mycommand`. `--from` takes the same references
as `rig tool install --from`, so it can also name a package on GitHub or in a
local directory.

If the package is not installed as a tool, rig builds an environment for it
in the cache, with the package, its dependencies and the `--with` packages,
for the default R version, or the one `--r-version` names. Later runs with
the same options use the same environment, without the network, except for
`@latest`, which looks for new versions first.

`--startup-files` lets R read its startup files as usual, see `rig tool
install`. Without it, an installed tool uses the setting it was installed
with.

For an [external tool](#external-tools) that is not installed, rig runs the newest version
that matches the one you ask for.

Give the options of `rig tool run` before the tool. All arguments after the
tool go to the command. rig exits with the exit status of the command.

## Examples

```sh
rig tool run btw --help
rig tool run 'btw@~1.4' --help
rig tool run --isolated btw@latest --help
rig tool run --from posit-dev/btw btw --help
rig tool run --from ./mypkg --with cli mycommand

rig tool run bin:pandoc --version
rig tool run bin:pandoc@3.8.3 -- --version
```
