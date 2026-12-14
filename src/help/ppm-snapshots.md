List the snapshots of a repository

## Description

List the snapshots of the R and Bioconductor repositories of the instance,
or of the repository given as an argument, newest first, with their URLs. A
snapshot is the state of the repository on a given day, and its URL can be
used as a repository URL in R to always install the same package versions.

Repositories with a single CRAN-like source have dated snapshot names, e.g.
`2024-01-02`. Repositories with a single curated, Git or local source have
one snapshot for each change of the source, even if it changed more than
once on the same day. Repositories with several sources have one snapshot
per day when a source changed. For these rig asks Package Manager for a
snapshot name that pins the repository to that change, or every source of
the repository to its state on that day, e.g. `2026-11-21+qpaS1KXL`, the same
kind of URL that Package Manager's UI creates. For Bioconductor
repositories rig uses the newest Bioconductor version, select another one
with `--bioc-version`.

Only the newest 20 snapshots are shown; use `--limit` to show more, `--all` to
show all of them, or `--since` to show the ones on or after a date.

[`rig ppm url --snapshot`](#rig-ppm-url) prints the repository URL of a snapshot, also for
Linux binaries.

## Examples

```sh
rig ppm snapshots
rig ppm snapshots cran --since 2024-01-01 --all
```
