List the repositories of Package Manager

## Description

List the repositories of the Package Manager instance: their names, ids,
types, whether they need a token, the kinds of their package sources, and
their URLs. They are in the order Package Manager lists them.

The `sources` column lists the types of the sources of each repository, each
type once, e.g. `cran`, `bioc`, `git`, `local`, or `local, git` for a repository with
several sources, in the order the repository searches them. For a curated
CRAN source it also shows its kind:

- `curated-cran`: the packages of the requirements and their dependencies, at
  the newest versions that fit the requirements. Older versions that fit
  are in the archive.
- `curated-cran (no-archived)`: the same, without archived versions.
- `curated-cran (strict)`: the legacy kind, every version that the source
  ever served.

The `sources` column is `?` if rig cannot read the sources of a repository,
e.g. because it needs a token. `--json` has the sources of each repository in
its `sources` field, with a `curated_mode` field for curated CRAN sources.

Hidden repositories are left out, add `--all` to list them as well, with a
`hidden` column. `--type` keeps only one type of repository, e.g. `R`,
`Bioconductor` or `Python`.

The `auth` column is only filled in by Package Manager versions that report
it. To use a repository that needs a token, log in with [`rig auth login`](auth.qmd#rig-auth-login) or
set `PACKAGEMANAGER_TOKEN`, see the [authentication guide](../auth.qmd).

## Examples

```sh
rig ppm repos
rig ppm repos --type R --all
```
