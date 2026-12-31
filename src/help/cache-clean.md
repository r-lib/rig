Delete cached files

## Description

Deletes files from rig's cache directory. With no options, deletes the
whole cache. Use `--category` to delete only one category of cached files
(`built`, `packages`, `metadata`, `p3m`, `git-mirrors`, `url-pkgs`, `scripts`, `tools` or
`locks`), leaving the rest in place. See [`rig cache info`](cache.qmd#rig-cache-info) for what each
category contains.

The lock files that rig processes sharing the cache use to take turns
updating it are not deleted, unless you ask for them with `--category locks`.
Even then, rig only deletes the lock files that no rig process is using at
the moment.

If you keep the cache in a directory of your choice (see the `cache-dir`
[configuration entry](config.qmd)), rig will only clean it if it appears to be an actual
rig cache directory.
