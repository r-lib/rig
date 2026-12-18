# Spec: R packages as `rig tool` tools

Status: implemented on `feature/rig-tool-packages`, except admin mode
(section 10). Branch: `feature/rig-tool`.

## 1. Summary

`rig tool` installs and runs command line tools, the same way `uv tool` does
for Python. Today it only handles external programs, like Quarto or Pandoc,
which have a `bin:` prefix (`bin:quarto`). This spec adds the second kind of
tool: command line apps that ship inside R packages.

```sh
rig tool install lintr            # install the commands of the lintr package
rig tool run Rapp --version       # run a command without installing it
rig tool install --from r-lib/foo foo
rig tool upgrade --all
```

An R package tool is a package name without a prefix. rig installs the
package and its dependencies into a private, locked library for the tool,
pins the R version, and puts a launcher for each of the package's commands
into the binary directory.

rig finds the commands the same way as
[Rapp](https://github.com/r-lib/Rapp)'s `Rapp::install_pkg_cli_apps()` does,
and runs them with the same `Rscript` arguments, so a package that works
with Rapp works with `rig tool` too. Compared to Rapp, rig adds a separate,
locked library for each tool, a pinned R version, and isolation from the
user's profile and from the R project in the current directory.

The rules about Rapp in this spec were checked against Rapp 0.4.1.

## 2. Tool names and versions

### 2.1 Names

- A tool without a prefix is an R package: `lintr`, `Rapp`.
- The `bin:` prefix stays for external tools. Both kinds can be installed at
  the same time, even with the same name (`bin:quarto` and `quarto`),
  because each backend has its own directory.
- In the code this is a new `Backend::R` in `src/tool/spec.rs`, with the key
  `r` and an empty prefix. The tool id is the package name.
- R package names are case sensitive, and some have capital letters, e.g.
  `Rapp`. rig matches the name the user gives against the repository
  metadata without regard to case, and uses the package's real name from
  then on, in directory names, the receipt and the output. External tool
  names stay lower case.

### 2.2 Versions

Same syntax as for `bin:` tools, using `VersionReq` from `src/tool/spec.rs`:

| Spec               | Meaning                                        |
|--------------------|------------------------------------------------|
| `lintr`            | any version, the newest one on first install   |
| `lintr@3.2.0`      | exactly 3.2.0 (a bare version is exact)        |
| `lintr@latest`     | the newest version, even if another is installed |
| `'lintr@>=3.1'`    | a requirement, as in `rig proj add`            |
| `'lintr@~3.1'`     | 3.1.x                                          |

rig keeps the requirement in the receipt, and `rig tool upgrade` stays
within it, as for `bin:` tools.

### 2.3 `--from`

`--from <ref>` names the package to install or run when it is not a plain
repository package, or when the command name is not the package name.
`<ref>` is anything `pkgsource::parse_pkg_source` accepts, the same
references as `rig proj add`:

```sh
rig tool install --from r-lib/lintr lintr          # GitHub
rig tool install --from r-lib/lintr@v3.2.0 lintr   # GitHub tag
rig tool install --from url::https://…/foo_1.0.tar.gz foo
rig tool install --from ./path/to/pkg hello        # local package
rig tool run --from mypkg other-command -- --help  # command name differs
```

With `--from`, the positional argument is the command name (for `run`) or
is ignored except for checking that the package has a command of that name
(for `install`). This is how `uv tool` uses `--from`.

For a git or URL reference, rig fetches the package first to learn its
real name, as `rig proj add` does (`parse_add_arg` in `src/proj.rs`).

### 2.4 `--with`

`--with <pkg>` (repeatable) adds more packages to the tool's library, with
the same syntax as `--from`. Use it for packages that a command needs but
the package does not depend on, e.g. an optional backend. rig keeps the
list in the receipt, so `upgrade` and `--reinstall` keep them.

## 3. Commands of a package

rig uses Rapp's rules, so a package has the same commands for both.

### 3.1 Which files are commands

A command is a file in the installed package's `exec/` directory
(`<lib>/<pkg>/exec/`) that:

- has a name ending in `.R` or `.r`, and
- has a first line that is a `#!` shebang naming `Rapp` or `Rscript` as a
  whole word, e.g. `#!/usr/bin/env Rapp` or `#!/usr/bin/env Rscript`.

All other files in `exec/` are skipped. The shebang decides the kind of the
command: `rapp` or `rscript`.

A package with no such file has no commands, and `rig tool install` fails
with "`<pkg>` has no commands". If the package has an `exec/` directory with
other files, the message says that rig only uses `.R` files with an Rapp or
Rscript shebang.

### 3.2 Command names

The name of a command comes from the script's front matter, then from the
file name:

1. `launcher: name:` in the front matter,
2. `name:` in the front matter,
3. the file name without the `.R` or `.r` ending.

The front matter is the first block of `#|` comment lines, at the start of
the file or right after the shebang. Without the `#| ` prefix, the lines
are YAML. For example:

```r
#!/usr/bin/env Rapp
#| name: todo
#| description: Manage a simple todo list.
#| launcher:
#|   default_packages: [base, todo, utils]
```

Command names follow the same rules as for `bin:` tools: rig refuses names
it uses for R itself (`links::check_name`, e.g. `R`, `Rscript`, `R-4.5`),
and does not replace a file in the binary directory that belongs to another
tool or to something else, unless the user gives `--force`
(`links::owner`).

### 3.3 Which command `rig tool run` runs

`rig tool run foo` runs the command `foo` of the package `foo`, as
`uvx foo` does. If the package has no command called `foo`, rig fails, and
lists the package's commands:

```
Error: package `foo` has no command `foo`. Its commands: foo-check, foo-fix.
Run one with e.g. `rig tool run --from foo foo-check`.
```

## 4. The tool's environment

### 4.1 Layout

An installed R package tool is a directory `<tool-dir>/r/<pkg>/`. It is a
rig project that rig generates and manages, built with the same code as the
environments of scripts with inline metadata (`src/script_meta.rs`) and
`rig proj lock` / `rig proj sync` (`proj_lock_host`, `proj_sync` in
`src/proj.rs`):

```
<tool-dir>/r/<pkg>/
  rproj.toml          # generated: the package, --with packages, R version,
                      #   exclude-newer
  rproj.lock          # the tool's lock file
  .rvenv/
    lib/              # the package and its dependencies
    rvenv.cfg
    etc/repositories
  bin/<command>       # launchers, see section 5
  rig-receipt.toml
```

The generated `rproj.toml` looks like this:

```toml
[dependencies]
R = "4.5"
lintr = ">= 3.1"      # the requirement, if any
cli = "*"             # from --with

[tool.rig]
exclude-newer = "2026-06-01"   # only with --exclude-newer
```

The tool's library is always inside the tool directory. rig ignores
`RIG_PROJ_LIBRARY_ROOT` and the `proj-library-root` config key for tools,
so `rvenv::project_library()` needs a way to turn the override off.

### 4.2 Installing

1. Resolve the R version (section 6).
2. Write the generated project into a new temporary directory next to
   `<tool-dir>/r/<pkg>` (`store::temp_sibling`).
3. Lock it, then sync it. Packages come from rig's package cache, so
   installing a second tool that shares dependencies is fast.
4. Find the commands (section 3), write the launchers and the receipt.
5. Check that the links can be made (no clashes, or `--force`).
6. Swap the new directory in (`store::replace_dir`), then update the links
   in the binary directory. Links of commands that the new version no
   longer has are removed, as for `bin:` tools.

If any step fails, the temporary directory is removed and the installed
version, if any, keeps working.

### 4.3 Running without installing

`rig tool run` without an installed matching tool, or with `--isolated`,
uses an environment in the cache: `<cache>/tools/r/<key>/`, with the same
layout as an installed tool, minus the links. The key is a hash of the
package reference, the version requirement, the `--with` packages, the R
version (major.minor) and `exclude-newer`, like `script_env_dir` in
`src/script_meta.rs`. Later runs with the same arguments reuse the
environment. `rig cache clean --category tools` removes these as well.

If the requirement is `@latest`, rig locks the environment again before the
run, to pick up new versions. Otherwise it uses the existing lock file, so
repeated runs do not touch the network. This is how `uvx` treats its cached
environments.

## 5. Launchers

### 5.1 Command line

The launcher runs the pinned R's `Rscript`, with the same arguments that
Rapp's launchers use (`launcher_contents()` in Rapp):

```
<R home>/bin/Rscript [options] [-e 'Rapp::run()'] <lib>/<pkg>/exec/<file> "$@"
```

- `-e 'Rapp::run()'` is only there for commands of kind `rapp`.
- `[options]` come from the `launcher:` table of the front matter: each of
  `vanilla`, `no_environ`, `no_site_file`, `no_init_file`, `restore`,
  `save` and `verbose` that is `true` adds the matching `--vanilla`,
  `--no-environ`, ... option.
- Default packages:
  - kind `rapp`: `--default-packages=base,<pkg>`, as in Rapp. This starts
    about twice as fast as R's usual set of attached packages (0.14s
    instead of 0.27s for an empty script on an M-series Mac), and attaches
    the package, so the script can call its functions directly.
  - kind `rscript`: no `--default-packages` option, so R attaches its usual
    packages and the script runs the same way as when it is run directly
    with `Rscript`.
  - `launcher: default_packages:` in the front matter overrides both. An
    empty list means no `--default-packages` option.
- The launcher sets `RAPP_LAUNCHER_NAME=<command>`, as Rapp's launchers do.
  Rapp uses it for the program name in help and error messages.

If any command is of kind `rapp`, the package must have Rapp in its
library. Packages with Rapp scripts normally depend on Rapp already. If the
package does not, rig adds Rapp to the tool's environment, the same way as
a `--with` package.

### 5.2 Isolation

A tool must work the same way wherever the user runs it, including inside
an R project with its own `.Rprofile` and `.Renviron`. The launcher sets:

- the variables of `rvenv_env_vars()` (`src/rvenv.rs`): `RVENV`,
  `R_LIBS_USER` (the tool's library), an empty `R_LIBS`, a site library
  that does not exist, and `R_REPOSITORIES`. So the tool only sees its own
  library and R's base library.
- `R_PROFILE_USER` pointing to a file that does not exist. R then reads
  neither `~/.Rprofile` nor a `.Rprofile` in the current directory, which
  might, e.g., activate renv.
- `R_ENVIRON_USER` pointing to `~/.Renviron` (or to a file that does not
  exist, if there is no `~/.Renviron`). R then does not read a `.Renviron`
  in the current directory, e.g. the one that `rig proj init` writes, but
  still reads the user's own, which often holds tokens like `GITHUB_PAT`.
  The tool's library variables must still win over the ones in
  `~/.Renviron`. The `.rvenv/bin` wrappers have the same problem, and the
  launchers use the same solution.

The current directory stays the same: tools usually work on the user's
files.

`--startup-files` (for `rig tool install` and `rig tool run`) turns this
off: the launcher sets neither `R_PROFILE_USER` nor `R_ENVIRON_USER`, so
R reads its startup files as usual. It still sets the library variables,
which startup files may then change. The receipt keeps the setting
(`startup-files = true`), for `--reinstall` and `rig tool upgrade`;
`--no-startup-files` switches back. `rig tool run` with an installed tool
uses the receipt's setting, unless the option is given.

If the front matter asks for `vanilla`, `no_environ` or `no_init_file`,
rig passes the option to `Rscript`. Then the matching variable from the
list above makes no difference, and rig leaves it out.

### 5.3 Unix

The launcher is a short `sh` script, `<tool-dir>/r/<pkg>/bin/<command>`:

```sh
#!/bin/sh
# Launcher of the `todo` command of the R package todo, written by rig.
# Do not edit, `rig tool install --reinstall todo` writes it again.
R="/opt/R/4.5.2/lib/R/bin/Rscript"
if [ ! -x "$R" ]; then
  echo "R 4.5.2 of tool todo is not installed, run" >&2
  echo "\`rig tool install --reinstall todo\` to use another R version" >&2
  exit 1
fi
export RVENV=… R_LIBS_USER=… R_LIBS= R_LIBS_SITE=… R_REPOSITORIES=…
export R_PROFILE_USER=… R_ENVIRON_USER=…
export RAPP_LAUNCHER_NAME=todo
exec "$R" --default-packages=base,todo -e 'Rapp::run()' \
  '/…/tools/r/todo/.rvenv/lib/todo/exec/todo.R' "$@"
```

The entry in the binary directory is a symbolic link to this script, as
for `bin:` tools, so `links::owner()` can tell which tool a link belongs
to without changes. Paths are quoted for the shell.

### 5.4 Windows

The entry in the binary directory is a copy of rig's shim, `<command>.exe`,
with its `<command>.shim` config (`src/shim_format.rs`), as for `bin:`
tools and the R quick links. The config's `target` is the pinned R's
`Rscript.exe`, and `env:` lines set the variables of section 5.2 and
`RAPP_LAUNCHER_NAME`.

The shim config has no way to give fixed arguments today. This spec adds a
repeatable `arg=` key: the shim passes the `arg=` values, in order, before
the user's arguments. A Rapp command needs several of them:

```
target=C:\Program Files\R\R-4.5.2\bin\x64\Rscript.exe
marker=
env:R_LIBS_USER=C:/Users/me/AppData/Roaming/rig/data/tools/r/todo/.rvenv/lib
env:RAPP_LAUNCHER_NAME=todo
arg=--default-packages=base,todo
arg=-e
arg=Rapp::run()
arg=C:/Users/me/AppData/Roaming/rig/data/tools/r/todo/.rvenv/lib/todo/exec/todo.R
```

Both `src/shim_format.rs` (parse and format) and `src/shim/main.rs` (pass
the arguments) change. The shim must quote the arguments correctly for
`CreateProcess`. If the target is missing, the shim prints the same message
as the Unix launcher.

### 5.5 `rig tool run`

`rig tool run` builds the same command line and variables, and runs
`Rscript` directly with `run::run_command()`, without a launcher.

### 5.6 Living next to Rapp's launchers

`Rapp::install_pkg_cli_apps()` writes its launchers into `RAPP_BIN_DIR`,
`XDG_BIN_HOME`, or `~/.local/bin`, usually the same directory as rig's
binary directory in user mode. Its launchers are `sh` scripts (`.bat` files
on Windows) with this second line:

```
# Generated by `Rapp::install_pkg_cli_apps(package = "todo")`. Do not edit by hand.
```

(`::` instead of `#` in the `.bat` files.)

- If a rig command clashes with a Rapp launcher, rig recognizes the line,
  and the error says so: "`~/.local/bin/todo` was made by
  `Rapp::install_pkg_cli_apps()` for the package todo. Use `--force` to
  replace it."
- rig's launchers never have this line, so Rapp does not change or remove
  them. (Rapp only touches files that have it.)

## 6. R version

- rig pins the R version of a tool when it installs it: the version that
  `--r-version` names (any version or alias that rig understands), or the
  default R version. The R must be installed. rig does not install R for a
  tool.
- The receipt keeps the full version (`4.5.2`) and the architecture. The
  generated `rproj.toml` keeps the minor version (`R = "4.5"`), so the lock
  file is solved for it.
- The launcher calls that R directly. Changing the default R version does
  not change any tool.
- If the pinned R is removed, the launcher fails with a message that tells
  the user to reinstall the tool (section 5.3). `rig rm` warns when it
  removes an R version that tools use, and lists them.
- `rig tool upgrade` keeps the R version.
  `rig tool install --reinstall --r-version 4.6 lintr` moves the tool to
  another R version. So does `rig tool install --reinstall lintr`, to the
  current default R version.

## 7. Lock files, `--exclude-newer`, upgrades

- Each tool has its own `rproj.lock`, so its library can be built again
  exactly (e.g. after `--reinstall`, or on a new R patch version).
- `rig tool install` locks and syncs. `--reinstall` keeps the existing lock
  file, unless the version requirement, the `--with` packages or the R
  version changed.
- `--exclude-newer <date>` limits the packages to the ones published before
  the date. rig writes it into the generated `rproj.toml`, as for scripts
  (`[tool.rig] exclude-newer`), and `upgrade` keeps it. Installing again
  with a new `--exclude-newer` changes it.
- `rig tool upgrade lintr` locks the environment again, with all packages
  allowed to upgrade, within the version requirement and `exclude-newer`.
  It then syncs, finds the commands again, and updates the launchers and
  links. If the lock does not change, it says that the tool is up to date.
- `rig tool upgrade --all` upgrades both `bin:` and R package tools.

## 8. Receipts

The receipt (`rig-receipt.toml`, `src/tool/store.rs`) gets new, optional
fields. Fields that `bin:` tools do not use are left out of their
receipts.

```toml
[tool]
name = "todo"
backend = "r"
version = "1.0.0"          # the package version
requirement = ">=1.0"
platform = "macos-aarch64"
r-version = "4.5.2"
r-arch = "arm64"
with = ["cli"]
exclude-newer = "2026-06-01"
installed-at = "2026-12-17T10:00:00Z"
rig-version = "0.13.0"

[tool.source]
ref = "r-lib/todo@v1.0.0"  # the reference as given, empty for a repo package

[[tool.entrypoints]]
name = "todo"
kind = "rapp"              # exe, rscript or rapp
path = "bin/todo"          # the launcher, relative to the tool directory
install-path = "/Users/me/.local/bin/todo"
```

- `ReceiptSource.url` becomes optional (R package tools have `ref`
  instead).
- `store::installed_tools_in()` scans `bin` and `r`.

## 9. Changes to the `rig tool` subcommands

- `install`, `uninstall`, `upgrade`, `run`, `list` and `dir` work for both
  backends. New options for R package tools: `--from` (for `install`;
  `run` has it already), `--with`, `--r-version`, `--exclude-newer`. Using
  them with a `bin:` tool is an error.
- `uninstall` removes the tool directory and its links, as for `bin:`
  tools. The packages stay in rig's package cache.
- `list` shows the R version:

  ```
  bin:pandoc v3.8.3
  - pandoc
  lintr v3.2.0 (R 4.5.2)
  - lintr
  ```

  `--json` adds `r_version`, `with` and `source` fields.
- `list --available` still only lists `bin:` tools. Any package with
  commands can be an R package tool, and rig cannot list these: the
  repository metadata has no file lists. The help text says so.
- `list --available-versions` only works for `bin:` tools, and fails for
  an R package: rig cannot tell which versions of a package have
  commands.

## 10. Admin mode

`rig tool` only works in user mode today. This spec adds admin mode, for
both backends.

- Tool directory (`get_tool_dir()` in `src/utils.rs`), unless
  `RIG_TOOL_DIR` or the `tool-dir` config key sets it:
  - Linux and macOS: `/opt/rig/tools`
  - Windows: `C:\Program Files\rig\tools`
- Links go into the binary directory of admin mode, `get_binary_dir()`:
  `/usr/local/bin`, or `C:\Program Files\R\bin` on Windows.
- `install`, `uninstall` and `upgrade` need administrator rights, and
  escalate themselves (`escalate::escalate`), as other admin mode commands
  do.
- The tool's library is a copy of the package files. It must not contain
  hard links into a user's package cache, and every file must be readable
  by all users.
- `rig tool run` does not need administrator rights in admin mode. It runs
  installed tools as they are, and builds cache environments in the
  user's own cache.
- `rig system user-mode` also moves the tools: it installs every admin
  mode tool again in user mode, with the same requirement, `--with`
  packages and R version (if that R is reinstalled in user mode, otherwise
  the new default). The hidden `rig system clean-admin-r` command then
  removes the admin tool directory and its links.

## 11. Not in this spec

- Searching the repositories for packages that have commands.
- `rig tool export`, to save a tool's lock file, and installing a tool from
  a saved lock file (`--locked`).
- Installing R when a tool needs an R version that is not installed.
- Rapp's own `Rapp` command, which runs any Rapp script from the `PATH`.
  `rig tool install Rapp` installs it like any other command of the Rapp
  package, and that is all.

## 12. Implementation steps

1. `Backend::R`, parsing of unprefixed names, new receipt fields, scanning
   both backends.
2. Building the environment, finding the commands, Unix launchers.
   `install`, `uninstall`, `list`, `upgrade`.
3. `rig tool run` with cache environments; `--from`, `--with`,
   `--exclude-newer`.
4. Windows: `arg=` in the shim config, launchers.
5. Commands of kind `rapp`, Rapp in the environment, Rapp launcher clashes.
6. Admin mode.
7. Help (`src/help/tool*.md`, then `make help`), the website
   (`website/_partials/tools.md`, both modes), `NEWS.md`.

## 13. Tests

Unit tests:

- Parsing tool specs: no prefix, `--from` references, case of package
  names, version requirements.
- Finding commands: `.R` and `.r` files, shebangs (`Rapp`, `Rscript`,
  `#!/usr/bin/env Rapp`, a shebang that names neither, no shebang), files
  without `.R`.
- Front matter: `launcher: name`, `name`, the file name fallback; launcher
  options and `default_packages`. Use Rapp's example scripts as test
  cases.
- Launcher text, including quoting of paths with spaces and quotes.
- Recognizing Rapp launchers by their second line, `sh` and `.bat`.
- Receipt round trip with the new fields, and old `bin:` receipts still
  read.
- Shim config with `arg=` lines: parse, format, argument quoting.

BATS tests, in `tests/test-macos.sh`, `tests/test-linux-user.sh` and
`tests/test-windows.sh`:

- A test package, `tests/fixtures/rtool/`, with `exec/hello.R` (Rscript
  shebang) and `exec/greet.R` (Rapp shebang, `#| name:` front matter).
- `rig tool install --from tests/fixtures/rtool hello`; run `hello` and
  `greet` from the binary directory.
- Run them from inside a directory with a `.Rprofile` and a `.Renviron`
  that would break them, to check the isolation.
- `rig tool list`, `rig tool upgrade`, `rig tool uninstall`; the links are
  gone afterwards.
- A clash with a launcher written by `Rapp::install_pkg_cli_apps()`, with
  and without `--force`.
- One package from CRAN that has commands, e.g. `rig tool run Rapp
  --help`.
