Run a command of a tool

## Description

Run a tool's command, with the given arguments, without installing it.

If the tool is installed, and the installed version matches the version you
ask for, rig runs the installed version. Otherwise rig runs the newest
matching version from the cache, and downloads it first if needed. This
does not change the installed version, and does not link any commands.
`--isolated` always uses the cache, even if the tool is installed.

By default rig runs the command named like the tool. Use `--from` to run
another command, e.g. `rig tool run --from bin:quarto quarto`.

For an R package that is not installed, rig builds an environment for it in
the cache, with the package, its dependencies and the `--with` packages, for
the default R version, or the one `--r-version` names. Later runs with the
same arguments use the same environment, without the network, except for
`@latest`, which looks for new versions first. `--from` takes the same
references as `rig tool install --from`, e.g. `rig tool run --from r-lib/mypkg
mycommand`. `--startup-files` lets R read its startup files as usual, see `rig
tool install`. Without it, an installed tool uses the setting it was
installed with.

Give the options of `rig tool run` before the tool. All arguments after the
tool go to the command. rig exits with the exit status of the command.

## Examples

```sh
rig tool run bin:pandoc --version
rig tool run bin:pandoc@3.7 -- --version
rig tool run --isolated bin:quarto@latest check
rig tool run --from lintr lintr --help
rig tool run --from r-lib/mypkg --with cli mycommand
```
