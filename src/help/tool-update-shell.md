Put the binary directory on the PATH

## Description

Add the binary directory, where rig links the commands of the tools, to the
`PATH`. On macOS and Linux rig updates the startup files of your shells, on
Windows it updates the user's `PATH` in the registry. New shell sessions will
find the commands.

`rig tool install` does this automatically, unless you use `--without-path`.

In admin mode the binary directory is the directory of R's quick links,
`/usr/local/bin` (`C:\Program Files\R\bin` on Windows), which is already on the
`PATH`, so this does nothing.

## Examples

```sh
rig tool update-shell
```
