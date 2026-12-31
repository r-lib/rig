R development often needs programs besides R: Quarto and Pandoc to render
documents, Air to format R code, Jarl to lint it. Some R packages also come
with command line apps.
`rig tool` installs these programs, keeps them up
to date, and runs any version of them on demand.

`rig tool` works in both [user mode and admin mode](admin-vs-user-mode.qmd).
In user mode it installs the tools into your home directory, in admin mode
it installs them for all users of the machine, next to R.

## Available tools

`rig tool list --available` lists the tools that rig can install on your
platform:

```sh
rig tool list --available
```

`rig tool list --available-versions` lists the released versions of a tool,
newest first. Add a version requirement to see only the matching versions:

```sh
rig tool list --available-versions bin:pandoc
rig tool list --available-versions "bin:quarto@>=1.7"
```

rig downloads external tools from their GitHub releases, or from
[r-hub/r-tools](https://github.com/r-hub/r-tools).

External tools have the `bin:` prefix, because some of them, e.g. `quarto`
and `pandoc`, are also names of R packages. The command line apps of R
packages have no prefix, see [R package tools](#r-package-tools) below.

## Installing tools

```sh
rig tool install bin:quarto bin:pandoc
```

rig puts each tool into its own directory (`rig tool dir` shows where), and
links its commands into the binary directory, next to the quick links of R:

| Mode, platform        | Tools                           | Commands                     |
|-----------------------|---------------------------------|------------------------------|
| user, macOS and Linux | `~/.local/share/rig/tools`      | `~/.local/bin`               |
| user, Windows         | `%APPDATA%\rig\data\tools`      | `%USERPROFILE%\.local\bin`   |
| admin, macOS and Linux | `/opt/rig/tools`                | `/usr/local/bin`             |
| admin, Windows        | `C:\Program Files\R\rig-tools`  | `C:\Program Files\R\bin`     |

In user mode the binary directory is probably on your `PATH` already. If it
is not, `rig tool install` adds it, or you can run `rig tool update-shell`.

In admin mode rig downloads the tools as you, into your cache, then uses
`sudo` (an administrator prompt on Windows) to copy them into place. R
package tools work the same way: rig installs the packages as you, into a
staging folder in your cache, then copies the finished tool into place. Only
`rig tool install`, `rig tool upgrade` and `rig tool uninstall` need an
administrator shell. `rig tool run` never needs it: it uses an installed tool
where it is, and builds other tools in your own cache.

`rig tool list` shows the installed tools and their commands:

```sh
rig tool list
```
```
bin:pandoc v3.8.3
- pandoc
bin:quarto v1.8.25
- quarto
```

## Versions

Each tool has one installed version. To install a specific version, add it
after an `@`:

```sh
rig tool install bin:pandoc@3.7.0.2
```

A bare version means exactly that version. `@latest` asks for the newest
version, even if another version is installed. You can also give a version
requirement, in the same form as in `rig proj add`. Quote it in the shell:

```sh
rig tool install 'bin:pandoc@~3.8'
rig tool install 'bin:pandoc@>= 3.7, < 3.9'
```

rig keeps the requirement, and `rig tool upgrade` only installs versions
that match it:

```sh
rig tool upgrade bin:pandoc
rig tool upgrade --all
```

To change the requirement, install the tool again with a new one.

rig keeps every version it downloads in its cache, unpacked. Switching back
to a version you used before takes no download, and works offline. The
installed tools do not depend on the cache, so `rig cache clean` does not
break them. `rig cache clean --category tools` deletes only the cached
tools.

## Running tools

`rig tool run` runs a tool without installing it, or runs another version
than the installed one:

```sh
rig tool run bin:air --version
rig tool run bin:pandoc@3.7.0.2 -- --version
```

If the tool is installed and the installed version matches, rig runs that.
Otherwise it runs the newest matching version from the cache, and downloads
it first if needed. This does not change the installed version.

Give the options of `rig tool run` before the tool. Everything after the
tool goes to the tool's command. Use `--` if you want to make this
explicit.

## R package tools

A tool name without a prefix is an R package. rig installs the package and
its dependencies into a separate, locked library for the tool, and links a
launcher for each of the package's commands into the binary directory.
They work in both user mode and admin mode:

```sh
rig tool install mypkg
rig tool install --from r-lib/mypkg mypkg
rig tool install --from ./mypkg mycommand
```

The commands of a package are the `.R` (or `.r`) files in its `exec`
directory whose first line is an `Rapp` or `Rscript` shebang, e.g.
`#!/usr/bin/env Rscript`. rig finds them and runs them the same way as
[Rapp](https://github.com/r-lib/Rapp)'s `install_pkg_cli_apps()`, so a
package that works with Rapp works with `rig tool` too. The name of a
command is the file name without `.R`, unless the script's front matter
sets another one:

```r
#!/usr/bin/env Rapp
#| name: todo
#| description: Manage a simple todo list.
```

`--from` names the package if it is not a package of a repository, or if
the command is not named like the package. It takes the same references as
`rig proj add`: `<owner>/<repo>` for GitHub, `url::<url>`, a local path, and
so on. The argument after it is then a command of the package. `--with`
adds packages that a command needs, but the package does not depend on.
`--exclude-newer` ignores package versions published after a date.

Each R package tool is pinned to an R version: the default R version when
you install it, or the one `--r-version` names. That R version must be
installed. Changing the default R version does not change the tools.
`rig tool install --reinstall <tool>` moves a tool to the current default R
version. `rig rm` warns you if you remove an R version that tools use.

The launchers use the tool's own library only, and they do not read
`~/.Rprofile`, or the `.Rprofile` and `.Renviron` files of the current
directory, so a tool works the same way in every R project. They do read
`~/.Renviron`, which often has tokens like `GITHUB_PAT`. If a tool needs the
usual R startup, e.g. a `.Rprofile` that sets options, install it with
`--startup-files`. Then R reads all its startup files, as with plain
`Rscript`. `--no-startup-files` switches back.

`rig tool upgrade` locks the tool's library again, with all packages
allowed to upgrade, within the version requirement. `rig tool run` builds
an environment in the cache for a package that is not installed, and uses
it again for later runs with the same arguments, without the network:

```sh
rig tool run --from r-lib/mypkg mycommand --help
```

`rig tool list --available` does not list R packages: any package with
commands can be a tool, and the repository metadata does not say which
packages have commands. For the same reason
`rig tool list --available-versions` only works for `bin:` tools.

## Uninstalling tools

```sh
rig tool uninstall bin:jarl
rig tool uninstall --all
```

This removes the tool and its commands from the binary directory. The
downloaded versions stay in the cache, and so do the R packages of R
package tools.
