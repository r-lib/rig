R development often needs programs besides R: Quarto and Pandoc to render
documents, Air to format R code, Jarl to lint it.
`rig tool` installs these programs, keeps them up
to date, and runs any version of them on demand. It works like
[`uv tool`](https://docs.astral.sh/uv/concepts/tools/), the tool manager of
the uv Python package manager.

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

External tools have the `bin:` prefix. rig downloads external tools from
their GitHub releases, or from [r-hub/r-tools](https://github.com/r-hub/r-tools).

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
`sudo` (an administrator prompt on Windows) to copy them into place. Only
`rig tool install`, `rig tool upgrade` and `rig tool uninstall` need this.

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

## Uninstalling tools

```sh
rig tool uninstall bin:jarl
rig tool uninstall --all
```

This removes the tool and its commands from the binary directory. The
downloaded versions stay in the cache.

## Similarity to `uv tool`

| uv                       | rig                       |
|--------------------------|---------------------------|
| `uv tool install`        | `rig tool install`        |
| `uv tool uninstall`      | `rig tool uninstall`      |
| `uv tool upgrade`        | `rig tool upgrade`        |
| `uv tool list`           | `rig tool list`           |
| `uv tool run`, `uvx`     | `rig tool run`            |
| `uv tool dir`            | `rig tool dir`            |
| `uv tool update-shell`   | `rig tool update-shell`   |
| `UV_TOOL_DIR`            | `RIG_TOOL_DIR`            |
| `uv-receipt.toml`        | `rig-receipt.toml`        |

As in uv, a bare version is an exact version, `@latest` is the newest
version, and `--force`, `--reinstall`, `--isolated` and `--from` mean the
same. See the [`rig tool` reference](reference/tool.qmd) for all options.
