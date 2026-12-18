Put the binary directory on the PATH

## Description

Add the binary directory, where rig links the commands of the tools, to the
`PATH`. On macOS and Linux rig updates the startup files of your shells, on
Windows it updates the user's `PATH` in the registry. New shell sessions will
find the commands.

`rig tool install` does this automatically, unless you use `--without-path`.

## Examples

```sh
rig tool update-shell
```
