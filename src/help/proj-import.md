Create rproj.toml from a DESCRIPTION file

## Description

Read a `DESCRIPTION` file and create `rproj.toml`, rig's project and package
manifest, from it. Fails if `rproj.toml` already exists, use `--dependencies`
to merge dependencies into an existing file instead.

| `DESCRIPTION` field.  | `rproj.toml` field.            |
|---------------------|------------------------------|
| `Package:`            | `[project].name`               |
| `Version:`            | `[project].version`            |
| `Title:`              | `[project].title`              |
| `Description:`        | `[project].description`        |
| `License:`            | `[project].license`            |
| `Type:`               | `[project].type`               |
| `URL:`                | `[project.urls].homepage`      |
| `URL:`                | `[project.urls].source`        |
| `URL:`                | `[project.urls].url-3`, ...    |
| `BugReports:`         | `[project.urls].bugreports`    |
| `Authors@R`           | `[project].authors`            |
| `Maintainer:`         | `[project].authors`            |
| `Depends`             | `[dependencies]`               |
| `Imports`             | `[dependencies]`               |
| `LinkingTo`           | `[linking-dependencies]`       |
| `Suggests`            | `[dependency-groups.dev]`      |
| `Enhances`            | `[dependency-groups.enhances]` |
| `Config/Needs/<name>` | `[dependency-groups.<name>]`   |
| `Config/Needs/Optional/<name>` | `[optional-dependencies.<name>]` |
| `ByteCompile:`        | `[build].byte-compile`         |
| `NeedsCompilation:`   | `[build].needs-compilation`    |
| `LazyData:`           | `[build].lazy-data`            |
| `Biarch:`             | `[build].biarch`               |
| `KeepSource:`         | `[build].keep-source`          |

`Authors@R` is parsed into `[project].authors`, one entry per `person()` call, in
order; this is a best-effort parser for common `person()` usage (`given`,
`family`, `middle`, `email`, `role` and `comment`), not a full R parser, so unusual
calls are skipped with a warning. Arguments are matched to `person()`'s
signature, by name or by position, like R does, and `first` and `last` are
stored as `given` and `family`. If `Authors@R` is absent, the simpler `Maintainer:
Name <email>` field is used instead, as a single author with role `cre`; the
last word of the name is the family name.

`ORCID` and `ROR` in a `person()`'s `comment` become the author's `orcid` and `ror`.
The rest of `comment` is kept in the author's `comment`: a string, e.g.
`comment = "xoshiro256++"`, a list of strings, or, if it has named entries, a
table, e.g. `comment = { text = "Wrote the C code", affiliation = "Uni X" }`,
where `text` holds the entries without a name.

The first two URLs of `URL:` become `homepage` and `source` in `[project.urls]`,
the rest `url-3`, `url-4`, and so on, in order.

`Config/Needs/<name>` depepdencies are parsed specially, an entry that is not
a plain package name (with an optional version requirement) is kept
verbatim as `ref = "..."`. E.g. `tidyverse/tidytemplate` becomes `tidytemplate =
{ ref = "tidyverse/tidytemplate" }`. `rig proj export` writes these back
unchanged. Note that only the `dev` and `enhances` groups are installed by rig,
so a `Config/Needs/*` group is carried in the manifest, but not solved or
installed by `rig proj lock` and `rig proj sync`. This behavior will be
improved in the future.

`Config/Needs/Optional/<name>` fields are parsed the same way, into
`[optional-dependencies.<name>]` instead of `[dependency-groups.<name>]`. A
package listed there is also `Suggests`-listed in the same `DESCRIPTION` file
(`rig proj export` writes it to both places, since `R CMD check` only allows
using a package conditionally if it's `Suggests`-listed), so it also ends up
in `[dependency-groups.dev]`, same as any other `Suggests` entry.

A full import records the order of the `DESCRIPTION` fields in
`description-field-order` in the `[tool.rig]` table, and [`rig proj export`](#rig-proj-export) writes
the fields in this order.

## Files

A full import sets up a whole project, not just its manifest, so it creates
the same files as [`rig proj init`](#rig-proj-init) .

A full import also adds rig's project files (`rproj.toml`, `rproj.lock`,
`.rvenv`, `.rvenvlib`, `.Renviron` and `.Renviron.rig`) to `.Rbuildignore`, so they
are left out of the package tarball. It creates `.Rbuildignore` if needed,
and only adds the patterns that are not in it yet.

Unlike [`rig proj init`](#rig-proj-init), a full import also adds `rproj.lock` to rig's block in
`.gitignore`, so it is not committed. A package is checked against many
versions of its dependencies, so it should not commit a lock file. After
cloning the package, run [`rig proj sync`](#rig-proj-sync), which creates `rproj.lock` first if
there is none. [`rig run`](run.qmd) syncs the project itself if needed, so it works in a
fresh clone right away.

A full import also rewrites `DESCRIPTION` from the new `rproj.toml`, like `rig
proj export --force` would, so the two files start out in sync. Use
`--keep-description` to leave `DESCRIPTION` unchanged. `--dependencies` never
rewrites `DESCRIPTION`.

`--r-version` sets the R version the project is set up for. It does not have
to be installed, and it does not change what is written: the manifest's R
requirement always comes from the `DESCRIPTION` file, and the `.rvenvlib/rvenv`
shim package works with every R. The default is the current default R
version, or the current R release if there is no default.

`--prefer-binary` writes `prefer-binary = true` (`--prefer-binary=5`:
`prefer-binary = 5`) into the manifest's `[tool.rig]` table, like for [`rig proj
init`](#rig-proj-init). With `--dependencies` it is set in the existing manifest, too, and
`--prefer-binary=0` writes `prefer-binary = false`, to turn it off.
