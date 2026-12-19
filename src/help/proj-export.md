Create a DESCRIPTION file from rproj.toml

## Description

Read `rproj.toml`, rig's project and package manifest, and write a
`DESCRIPTION` file from it, the reverse of `rig proj import`.

| `rproj.toml` field             | `DESCRIPTION` field   |
|------------------------------|---------------------|
| `[project].name`               | `Package:`            |
| `[project].version`            | `Version:`            |
| `[project].title`              | `Title:`              |
| `[project].description`        | `Description:`        |
| `[project].license`            | `License:`            |
| `[project].type`               | `Type:`               |
| `[project].authors`            | `Authors@R`           |
| `[project.urls].homepage`      | `URL:`                |
| `[project.urls].source`        | `URL:`                |
| `[project.urls].<other>`       | `URL:`                |
| `[project.urls].bugreports`    | `BugReports:`         |
| `[dependencies]`               | `Depends` / `Imports`   |
| `[linking-dependencies]`       | `LinkingTo`           |
| `[dependency-groups.dev]`      | `Suggests`            |
| `[dependency-groups.enhances]` | `Enhances`            |
| `[dependency-groups.<name>]`   | `Config/Needs/<name>` |
| `[optional-dependencies.<name>]` | `Config/Needs/Optional/<name>` + `Suggests` |
| `[build].byte-compile`         | `ByteCompile:`        |
| `[build].needs-compilation`    | `NeedsCompilation:`   |
| `[build].lazy-data`            | `LazyData:`           |
| `[build].biarch`               | `Biarch:`             |
| `[build].keep-source`          | `KeepSource:`         |

DESCRIPTION's dependency syntax only supports a single version comparison
per package (`pkg (>= 1.2.3)`), unlike `rproj.toml`, which can express a
two-sided range (e.g. `^1.2.3` means `>= 1.2.3, < 2.0.0`). When a dependency
has both a lower and an upper bound, only the lower bound is written; rig
prints a warning listing which packages were affected.

If `[tool.rig]` has a `description-field-order` list, set by [`rig proj import`](#rig-proj-import),
the fields named in it are written in this order. Other fields, e.g. ones
added to `rproj.toml` after the import, keep their usual position.

By default rig writes `DESCRIPTION` in the current directory; use `--output` to
write to a different file.

rig refuses to overwrite an existing `DESCRIPTION` file that was not created
by rig. Pass `--force` is given to overwrite an existing `DESCRIPTION` file.
