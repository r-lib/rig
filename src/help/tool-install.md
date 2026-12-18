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

Some tools need a newer system than others. E.g. the Linux builds of
`bin:qpdf` need glibc 2.34 or newer, so rig does not install it on RHEL 8,
Debian 11, Ubuntu 20.04 or musl-based systems.

rig downloads the tools from their GitHub releases, over HTTPS. It does not
use the GitHub API, so it needs no GitHub token. Pre-releases are never
installed.

## Examples

```sh
rig tool install bin:quarto
rig tool install bin:pandoc@3.8.3
rig tool install 'bin:pandoc@>= 3.7, < 3.9'
rig tool install bin:air bin:jarl
```
