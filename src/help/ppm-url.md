Print the Posit Package Manager URL, or a repository URL

## Description

Print the base URL of the Posit Package Manager instance the other [`rig ppm`](ppm.qmd)
commands report on, and nothing else, so it can be used directly in a
script:

```sh
curl "$(rig ppm url)/__api__/repos"
```

This is `https://p3m.dev` unless the `PACKAGEMANAGER_ADDRESS` environment
variable or the `ppm-address` configuration entry is set, in which case it is
that, with any trailing slash removed. The environment variable takes
precedence.

## Repository URLs

With `--repo`, `--snapshot` or `--platform`, print the URL of a repository
instead, to use as a package repository in R:

* `--repo`: the repository, by default the first R repository that [`rig ppm
  repos`](#rig-ppm-repos) lists.
* `--snapshot`: `latest` (the default), a date, or a snapshot name from [`rig ppm
  snapshots`](#rig-ppm-snapshots). For a date without a snapshot, the latest snapshot before it
  is used. Repositories with several sources, or with a curated, Git or
  local source, have no dated snapshot names; for these rig asks Package
  Manager for a snapshot that pins every source of the repository to its
  state on that date.
* `--platform`: on Linux, binary packages have their own URLs. This is a
  build target, e.g. `noble`, a rig platform string, or `current` for the
  current platform. macOS and Windows binaries use the plain repository
  URL.

## Examples

```sh
rig ppm url --snapshot 2024-01-02
rig ppm url --platform current
rig ppm url --repo cran --snapshot 2024-01-02 --platform noble
```
