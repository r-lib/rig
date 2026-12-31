Show the tool directory

## Description

Print the directory of the installed tools. In user mode this is
`~/.local/share/rig/tools` on macOS and Linux, and `%APPDATA%\rig\data\tools`
on Windows. In admin mode it is `/opt/rig/tools` on macOS and Linux, and
`C:\Program Files\R\rig-tools` on Windows. Set the `RIG_TOOL_DIR` environment
variable or the `tool-dir` config setting to use another directory.

With `--bin`, print the binary directory, where rig links the commands of the
tools. This is the directory of R's quick links: `~/.local/bin`
(`%USERPROFILE%\.local\bin` on Windows) in user mode, `/usr/local/bin`
(`C:\Program Files\R\bin` on Windows) in admin mode.

## Examples

```sh
rig tool dir
rig tool dir --bin
```
