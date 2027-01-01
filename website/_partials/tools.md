Some R packages come with command line apps: commands that you run from a
terminal, without starting R first. `rig tool` installs these commands, keeps
them up to date, and can also run them without installing them.

For example, the [btw](https://github.com/posit-dev/btw) package has a `btw`
command, which prints R documentation and information about R packages:

```sh
rig tool install btw
btw docs --help
```

Each tool has its own package library and its own R version. Installing or
upgrading a tool does not change the packages you use in R, and updating
those packages does not break the tool.

`rig tool` can also install some programs that are not R packages, but are
often needed for R development, like Quarto, Pandoc and Air. Their names start
with `bin:`, see [External tools](#external-tools) below.

`rig tool` works in both [user mode and admin mode](admin-vs-user-mode.qmd).
In user mode it installs the tools into your home directory, in admin mode
it installs them for all users of the machine.

## Installing tools

Give the name of the package to `rig tool install`:

```sh
rig tool install btw
```

rig installs the package and its dependencies into a new library, which only
this tool uses, and puts all commands of the package into the binary
directory. You need to have an R version installed, rig does not install R
for a tool.

`rig tool list` shows the installed tools, the R version they use, and their
commands:

```sh
rig tool list
```
```
tool  version  requirement  R      source  commands
---------------------------------------------------
btw   1.5.1                 4.6.1          btw
```

If the package has no commands, `rig tool install` fails. rig cannot list the
packages that have commands, because the package repositories do not have this
information. Look for it in the documentation of the package.

### Where the tools are

| Mode, platform         | Tools                          | Commands                   |
|------------------------|--------------------------------|----------------------------|
| user, macOS and Linux  | `~/.local/share/rig/tools`     | `~/.local/bin`             |
| user, Windows          | `%APPDATA%\rig\data\tools`     | `%USERPROFILE%\.local\bin` |
| admin, macOS and Linux | `/opt/rig/tools`               | `/usr/local/bin`           |
| admin, Windows         | `C:\Program Files\R\rig-tools` | `C:\Program Files\R\bin`   |

`rig tool dir` prints the directory of the tools, and `rig tool dir --bin`
prints the directory of the commands, which is also where rig puts the quick
links of R.

In user mode the directory of the commands is probably on your `PATH`
already. If it is not, `rig tool install` adds it, and new terminals will find
the commands. You can also add it with `rig tool update-shell`.

In admin mode `rig tool install`, `rig tool upgrade` and `rig tool uninstall`
need administrator rights, and rig asks for them with `sudo` (an administrator
prompt on Windows). rig downloads and installs the packages as the calling user, and only
uses the administrator rights to copy the finished tool into place. The other
`rig tool` commands do not need administrator rights.

### Choosing a version

Each tool has one installed version. To install a specific version, add it
after an `@`:

```sh
rig tool install btw@1.5.1
```

You can also give a version requirement, in the same form as in
`rig proj add`. Quote it in the shell:

```sh
rig tool install 'btw@~1.5'
rig tool install 'btw@>= 1.4, < 2.0'
```

rig keeps the version or the requirement, and `rig tool upgrade` stays within
it. `rig tool install btw@latest` installs the newest version, and drops the
requirement.

To ignore package versions published after a date, for the package and also
for its dependencies, use `--exclude-newer`:

```sh
rig tool install --exclude-newer 2026-12-01 btw
```

### Packages from GitHub and other places

Use `--from` to install a package that is not in a package repository. The
argument after it is then the name of a command in the package:

```sh
rig tool install --from posit-dev/btw btw
rig tool install --from ./mypkg mycommand
```

`--from` takes the same references as `rig proj add`: `<owner>/<repo>` for
GitHub, `url::<url>`, a local path, and so on. rig still installs all commands
of the package, but it fails if the package does not have the one you named.

### Extra packages

A command might use a package that its own package does not depend on. Add
such packages to the library of the tool with `--with`. You can use it
several times:

```sh
rig tool install --with ggplot2 --with dplyr btw
```

### If the command already exists

rig does not replace a file in the binary directory that it did not install,
or that belongs to another tool. Use `--force` to replace it. This includes
the commands that `Rapp::install_pkg_cli_apps()` installed.

## Running tools without installing them

`rig tool run` runs a command without installing it. Everything after the name
of the tool goes to the command:

```sh
rig tool run btw docs --help
```

If the tool is installed, and it has the version you ask for, rig runs the
installed tool. Otherwise rig installs the package into its cache, and runs it
from there. The first run takes longer, but later runs with the same options
use the cache, and do not need the network.

You can use this to try another version of an installed tool. It does not
change the installed version:

```sh
rig tool run 'btw@~1.4' docs --help
```

`rig tool run btw` runs the `btw` command of the btw package. If the command
is not named like the package, or the package is not in a repository, name the
package with `--from`:

```sh
rig tool run --from mypkg mycommand
rig tool run --from posit-dev/btw btw docs --help
```

Give the options of `rig tool run`, e.g. `--from`, `--with`, `--r-version` or
`--exclude-newer`, before the name of the tool. If you want to mark the end of
these options, add `--` after the name of the tool.

## Upgrading and uninstalling tools

```sh
rig tool upgrade btw
rig tool upgrade --all
```

This upgrades the package and its dependencies to their newest versions, within
the version requirement of the tool, if it has one. The tool keeps its R
version, and its `--from`, `--with` and `--exclude-newer` settings.

```sh
rig tool uninstall btw
rig tool uninstall --all
```

This removes the tool and its commands. The downloaded packages stay in rig's
cache. `rig cache clean --category tools` removes the cached tools, e.g. the
ones that `rig tool run` put there. It does not change the installed tools.

## The R version of a tool

A tool always runs with the R version that it was installed for. This is the
default R version at the time of the installation, or the one you choose with
`--r-version`:

```sh
rig tool install --r-version 4.5 btw
```

Changing the default R version later does not change the tool. To move a
tool to the current default R version, or to another one, install it again:

```sh
rig tool install --reinstall btw
rig tool install --reinstall --r-version 4.6 btw
```

If you remove an R version that some tools use, `rig rm` warns you, and lists
the tools. They do not work until you install them again for another R
version.

## Tools and R projects

A tool works the same way in every directory, including R projects. It only
uses the packages in its own library, and it does not read `~/.Rprofile`, or
the `.Rprofile` and `.Renviron` files of the current directory. It does read
`~/.Renviron`, because that file often has tokens, like `GITHUB_PAT`.

Some tools need these files, e.g. because you set options for them in your
`.Rprofile`. Use `--startup-files` for these, and R reads its startup files as
usual:

```sh
rig tool install --startup-files btw
```

To change it back, install the tool again with `--no-startup-files`.

## Adding commands to your own package

A command is an R script in the `exec` directory of the package that

- has a file name ending in `.R` (or `.r`), and
- has a first line that starts with `#!/` and names `Rscript` or `Rapp`.

For example, this `exec/hello.R` file adds a `hello` command to the package:

```r
#!/usr/bin/env Rscript
args <- commandArgs(trailingOnly = TRUE)
cat("Hello ", args[1], "!\n", sep = "")
```

To try it before you publish the package, install the package from its
directory:

```sh
rig tool install --from "$PWD" hello
hello world
```

If you change the package, install it again with `--reinstall`:

```sh
rig tool install --reinstall --from "$PWD" hello
```

With `Rapp` in the first line, the [Rapp](https://github.com/r-lib/Rapp)
package runs the script. Rapp handles the command line arguments and
creates the `--help` output for you. rig finds and runs the commands the same
way as `Rapp::install_pkg_cli_apps()`, so a package that works with Rapp works
with `rig tool` too.

The name of the command is the name of the file, without `.R`. To use another
name, set it in `#|` comments after the first line:

```r
#!/usr/bin/env Rapp
#| name: todo
#| description: Manage a simple todo list.
```

## External tools

External tools are programs that are not R packages. Their names start with
`bin:`, because some of them, e.g. `quarto` and `pandoc`, are also names of R
packages: `rig tool install bin:quarto` installs Quarto itself, and
`quarto` without the prefix means the quarto R package.

rig has a fixed list of external tools. To see the ones that work on your
platform:

```sh
rig tool list --available
```

All `rig tool` commands work with external tools as well:

```sh
rig tool install bin:quarto bin:pandoc
rig tool install 'bin:pandoc@~3.8'
rig tool run bin:air --version
rig tool upgrade bin:quarto
rig tool uninstall bin:pandoc
```

There are some differences from the tools in R packages:

- External tools do not use R, so the `--with`, `--r-version`,
  `--exclude-newer` and `--startup-files` options do not work with them.
- rig can list the released versions of an external tool, newest first. Add a
  version requirement to see only the matching versions:

  ```sh
  rig tool list --available-versions bin:pandoc
  rig tool list --available-versions 'bin:quarto@>=1.7'
  ```

- rig downloads them from their GitHub releases, or from the
  [r-hub/r-tools](https://github.com/r-hub/r-tools) releases, and keeps every
  downloaded version in its cache. Switching back to a version you used
  before needs no download, and works offline.

### Tool groups

A tool group is a name for several external tools, and starts with `@`. The
`@check` group has the tools that `R CMD check` uses: `bin:checkbashisms`,
`bin:tidy`, `bin:qpdf` and `bin:ghostscript`:

```sh
rig tool install @check
rig tool upgrade @check
rig tool uninstall @check
```

rig skips the tools of the group that do not run on your system.
