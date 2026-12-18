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

Give the options of `rig tool run` before the tool. All arguments after the
tool go to the command. rig exits with the exit status of the command.

## Examples

```sh
rig tool run bin:pandoc --version
rig tool run bin:pandoc@3.7 -- --version
rig tool run --isolated bin:quarto@latest check
```
