#!/usr/bin/env bats

setup() {
    DIR="$( cd "$( dirname "$BATS_TEST_FILENAME" )" >/dev/null 2>&1 && pwd )"
    # make executables in src/ visible to PATH
    SUDO="$(if [ "$EUID" -ne 0 ]; then echo sudo; else echo ''; fi)"
}

teardown() {
    true
}

# Retired distros (e.g. Debian 12) do not get new R builds any more: there
# is no R-devel and no build of the current R release, only of older ones.
is_retired() {
    source /etc/os-release
    [[ "$ID" = "debian" && "$VERSION_ID" = "12" ]]
}

@test "empty" {
    run rig ls
    [[ "$status" -eq 0 ]]
}

# These run before any `rig add`, on purpose: they must work with no R
# installed, which is when they are the most useful.

@test "system dirs" {
    run rig -q system dirs
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Mode  *admin$"
    echo "$output" | grep -q "^Architecture  *[a-z0-9_]"
    echo "$output" | grep -q "^R root  */opt/R$"
    echo "$output" | grep -q "^Binary dir  */usr/local/bin$"
    echo "$output" | grep -q "^Config file  */"
    # the fontconfig dir is Linux only
    echo "$output" | grep -q "^Fonts dir  */opt/rig/fontconfig$"
    echo "$output" | grep -q "^Download dir  */tmp/rig-$(id -u)$"
    # rtools-dir is Windows only
    echo "$output" | grep -vq "^Rtools root"
    # no centralized project library root by default
    echo "$output" | grep -q "^Project library root  *(in-project, .rvenv/lib)$"

    run rig -q system dirs --json
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q '"r_root": "/opt/R"'
    echo "$output" | grep -q '"arch":'
    echo "$output" | grep -q '"fonts_dir": "/opt/rig/fontconfig"'
    echo "$output" | grep -q "\"download_dir\": \"/tmp/rig-$(id -u)\""
    echo "$output" | grep -vq '"rtools_root"'
    echo "$output" | grep -q '"library_root": "(in-project, .rvenv/lib)"'

    run rig -q --json system dirs
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q '"binary_dir": "/usr/local/bin"'
}

@test "system dirs, single directory" {
    run rig -q system dirs --r
    [[ "$status" -eq 0 ]]
    [[ "$output" = "/opt/R" ]]

    run rig -q system dirs --binary
    [[ "$status" -eq 0 ]]
    [[ "$output" = "/usr/local/bin" ]]

    for opt in --data --app-data --cache --download --log; do
	run rig -q system dirs $opt
	[[ "$status" -eq 0 ]]
	echo "$output" | grep -q "^/"
    done

    # the download directory is per user id, and not per mode: rig escalates
    # before it downloads in admin mode, so the uid already tells the two apart
    run rig -q system dirs --download
    [[ "$output" = "/tmp/rig-$(id -u)" ]]
    run rig -q --user system dirs --download
    [[ "$output" = "/tmp/rig-$(id -u)" ]]

    # the effective value follows the overrides
    run env RIG_R_INSTALL_DIR=/tmp/rig-r rig -q system dirs --r
    [[ "$output" = "/tmp/rig-r" ]]
    run env RIG_BINARY_DIR=/tmp/rig-bin rig -q system dirs --binary
    [[ "$output" = "/tmp/rig-bin" ]]
    run env RIG_DOWNLOAD_DIR=/tmp/rig-dl rig -q system dirs --download
    [[ "$output" = "/tmp/rig-dl" ]]
    run env RIG_PROJ_LIBRARY_ROOT=/tmp/rig-projlibs rig -q system dirs --library-root
    [[ "$output" = "/tmp/rig-projlibs" ]]

    run env RIG_MODE=user rig -q system dirs --r
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "/[.]local/share/rig/r$"
    run rig -q --user system dirs --binary
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "/[.]local/bin$"

    # the fontconfig dir is outside of the R installations, in both modes:
    # in rig's own directory in admin mode, in the data directory in user mode
    run rig -q system dirs --fonts
    [[ "$status" -eq 0 ]]
    [[ "$output" = "/opt/rig/fontconfig" ]]
    run rig -q --user system dirs --fonts
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "/[.]local/share/rig/fontconfig$"
    # the R installation directory does not move the fontconfig dir
    run env RIG_R_INSTALL_DIR=/tmp/rig-r rig -q system dirs --fonts
    [[ "$output" = "/opt/rig/fontconfig" ]]
    run env RIG_R_INSTALL_DIR=/tmp/rig-r rig -q --user system dirs --fonts
    echo "$output" | grep -q "/[.]local/share/rig/fontconfig$"

    # the data directory holds the R installations and the fontconfig dir,
    # the R installation directory overrides the former
    run rig -q system dirs --data
    [[ "$output" = "/opt/rig" ]]
    run rig -q --user system dirs --data
    echo "$output" | grep -q "/[.]local/share/rig$"
    run env RIG_DATA_DIR=/tmp/rig-data rig -q --user system dirs --data
    [[ "$output" = "/tmp/rig-data" ]]
    run env RIG_DATA_DIR=/tmp/rig-data rig -q --user system dirs --r
    [[ "$output" = "/tmp/rig-data/r" ]]
    run env RIG_DATA_DIR=/tmp/rig-data rig -q --user system dirs --fonts
    [[ "$output" = "/tmp/rig-data/fontconfig" ]]
    run env RIG_DATA_DIR=/tmp/rig-data RIG_R_INSTALL_DIR=/tmp/rig-r rig -q --user system dirs --r
    [[ "$output" = "/tmp/rig-r" ]]
    run env RIG_DATA_DIR=/tmp/rig-data RIG_R_INSTALL_DIR=/tmp/rig-r rig -q --user system dirs --fonts
    [[ "$output" = "/tmp/rig-data/fontconfig" ]]
    run rig -q system dirs --app-data
    echo "$output" | grep -q "/[.]local/share/rig$"

    # the single directory and the overview agree
    run rig -q system dirs --json
    echo "$output" | grep -q "\"r_root\": \"$(rig -q system dirs --r)\""
    echo "$output" | grep -q "\"fonts_dir\": \"$(rig -q system dirs --fonts)\""

    # the selectors are mutually exclusive and cannot be combined with --json
    run rig -q system dirs --r --binary
    [[ ! "$status" -eq 0 ]]
    run rig -q system dirs --r --json
    [[ ! "$status" -eq 0 ]]

    # hidden no-op off Windows
    run rig -q system dirs --rtools
    [[ "$status" -eq 0 ]]
    [[ -z "$output" ]]
}

@test "RIG_CACHE_DIR" {
    run env RIG_CACHE_DIR=/tmp/rig-cache rig -q system dirs --cache
    [[ "$status" -eq 0 ]]
    [[ "$output" = "/tmp/rig-cache" ]]
    run env RIG_CACHE_DIR=/tmp/rig-cache rig -q system dirs --json
    echo "$output" | grep -q "\"cache_dir\": \"/tmp/rig-cache\""

    # --no-cache changes where this run keeps things, not what is reported
    run env RIG_CACHE_DIR=/tmp/rig-cache rig -q --no-cache system dirs --cache
    [[ "$output" = "/tmp/rig-cache" ]]

    # an empty value is the same as an unset one
    run env RIG_CACHE_DIR= rig -q system dirs --cache
    [[ "$output" = "$(rig -q system dirs --cache)" ]]
}

@test "--cache-dir" {
    run rig -q --cache-dir /tmp/rig-cache-flag system dirs --cache
    [[ "$status" -eq 0 ]]
    [[ "$output" = "/tmp/rig-cache-flag" ]]

    # accepted after the subcommand, and beats the environment
    run env RIG_CACHE_DIR=/tmp/rig-cache rig -q system dirs --cache --cache-dir /tmp/rig-cache-flag
    [[ "$output" = "/tmp/rig-cache-flag" ]]

    # an empty value is an error
    run rig -q --cache-dir "" system dirs --cache
    [[ "$status" -ne 0 ]]
}

@test "cache clean does not delete from a directory that is not rig's" {
    dir="$(mktemp -d)"
    echo keep > "$dir/mine.txt"
    run rig -q --cache-dir "$dir" cache clean
    [[ "$status" -ne 0 ]]
    [[ -f "$dir/mine.txt" ]]

    # with the tag it is allowed to
    touch "$dir/CACHEDIR.TAG"
    run rig -q --cache-dir "$dir" cache clean
    [[ "$status" -eq 0 ]]
    [[ ! -e "$dir/mine.txt" ]]
    [[ -f "$dir/CACHEDIR.TAG" ]]
    rm -rf "$dir"
}

@test "--no-cache" {
    # accepted before and after the subcommand, and from the environment
    run rig -q --no-cache system dirs --cache
    [[ "$status" -eq 0 ]]
    cache="$output"
    run rig -q system dirs --no-cache --cache
    [[ "$status" -eq 0 ]]
    [[ "$output" = "$cache" ]]
    run env RIG_NO_CACHE=true rig -q system dirs --cache
    [[ "$status" -eq 0 ]]
    # the reported cache directory is the real one either way: --no-cache
    # changes where this run keeps things, not where rig keeps them
    [[ "$output" = "$cache" ]]
    [[ "$output" = "$(rig -q system dirs --cache)" ]]

    # a value that is not a boolean is a warning, not a failure
    run env RIG_NO_CACHE=perhaps rig -q system dirs --cache
    [[ "$status" -eq 0 ]]
    [[ "$output" = "$cache" ]]

    # a command that never looks at the cache does not create a throwaway
    # directory for it either, and one that does cleans it up afterwards
    run bash -c 'ls -d "${TMPDIR:-/tmp}"/rig-nocache-* 2>/dev/null | wc -l'
    [[ "$output" -eq 0 ]]
}

@test "add" {
    if ! rig ls | grep -q '^[* ] 4.5.1'; then
	run rig -v add 4.5.1
	[[ "$status" -eq 0 ]]
	run rig ls
	echo "$output" | grep -q "^[* ] 4.5.1"
    fi
    run R-4.5.1 -q -s -e 'cat(as.character(getRversion()))'
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^4[.]5[.]1$"

    if ! rig ls | grep -q '^[* ] 4.4.3'; then
	run rig add 4.4
	[[ "$status" -eq 0 ]]
	run rig ls
	echo "$output" | grep -q "^[* ] 4.4.3"
    fi
    run R-4.4.3 -q -s -e 'cat(as.character(getRversion()))'
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^4[.]4[.]3$"

    if is_retired; then
	run rig resolve devel
	[[ ! "$status" -eq 0 ]]
	return
    fi
    devel=$(rig resolve devel | cut -f1 -d" ")
    if ! rig ls | grep -q '^[* ] devel$'; then
	run rig add devel
	[[ "$status" -eq 0 ]]
	run rig ls
	echo "$output" | grep -q "^[* ] devel"
    fi
    run R-devel -q -s -e 'cat(as.character(getRversion()))'
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^$devel$"
}

@test "default" {
    # no default initially
    if [[ ! -e /opt/R/current ]]; then
	run rig default
	[[ ! "$status" -eq 0 ]]
    fi
    run rig default 4.5.1
    [[ "$status" -eq 0 ]]
    run rig -q default
    [[ "$status" -eq 0 ]]
    echo "Output was:"
    echo "$output"
    [[ "$output" = "4.5.1" ]]
    run rig default 1.0
    [[ ! "$status" -eq 0 ]]
    echo $output | grep -q "is not installed"
}

@test "list" {
    run rig list
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^[*] 4.5.1"
    run rig ls
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^  4.4.3"
}

@test "repos add/enable/disable/rm" {
    run rig repos add rigtest https://cloud.r-project.org --title "rig test repo"
    [[ "$status" -eq 0 ]]
    run rig repos available
    echo "$output" | grep -q "^rigtest .*custom"
    run rig repos enable rigtest -r 4.5.1
    [[ "$status" -eq 0 ]]
    run rig repos list -r 4.5.1
    echo "$output" | grep -q "^rigtest "
    # choices survive a new setup
    run rig repos setup -r 4.5.1
    [[ "$status" -eq 0 ]]
    run rig repos list -r 4.5.1
    echo "$output" | grep -q "^rigtest "
    run rig repos disable rigtest -r 4.5.1
    [[ "$status" -eq 0 ]]
    run rig repos list -r 4.5.1
    ! echo "$output" | grep -q "^rigtest "
    run rig repos enable rigtest -r 4.5.1
    run rig repos rm rigtest
    [[ "$status" -eq 0 ]]
    run rig repos list -r 4.5.1
    ! echo "$output" | grep -q "^rigtest "
    run rig repos rm cran
    [[ ! "$status" -eq 0 ]]
}

@test "rig pkg uses the configured repositories" {
    # Clean up before checking anything, so a failure does not leave the
    # repository setup changed for the other tests.
    # Not a CRAN mirror: rig serves those from the extended CRAN metadata,
    # so they have no metadata of their own.
    run rig repos add rigtest https://r-lib.r-universe.dev --enable -r 4.5.1
    add_status=$status
    run rig pkg deps cli --r-version 4.5.1
    deps_status=$status
    deps_output=$output
    rig repos rm rigtest
    [[ "$add_status" -eq 0 ]]
    [[ "$deps_status" -eq 0 ]]
    echo "$deps_output" | grep -q "metadata of repository rigtest"

    # Bioconductor is only used if it is enabled.
    # (Not limma: an old version of it was on CRAN.)
    run rig pkg deps BiocGenerics --r-version 4.5.1
    no_bioc_status=$status
    rig repos enable bioconductor -r 4.5.1
    run rig pkg deps BiocGenerics --r-version 4.5.1
    bioc_status=$status
    rig repos disable bioconductor -r 4.5.1
    [[ ! "$no_bioc_status" -eq 0 ]]
    [[ "$bioc_status" -eq 0 ]]
}

@test "add --json" {
    # Already installed, so nothing is installed, only reported.
    run bash -c "rig add --json 4.5.1 2>/dev/null"
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q '"name": "4.5.1"'
    echo "$output" | grep -q '"version": "4.5.1"'
    echo "$output" | grep -q '"default": true\(,\|$\)'
    echo "$output" | grep -q '"new-install": false\(,\|$\)'
}

@test "resolve" {
    if is_retired; then
	run rig resolve devel
	[[ ! "$status" -eq 0 ]]
	run rig resolve release
	[[ ! "$status" -eq 0 ]]
    else
	run rig resolve devel
	[[ "$status" -eq 0 ]]
	echo $output | grep -q "[0-9][.][0-9][.][0-9] https://"
	run rig resolve release
	[[ "$status" -eq 0 ]]
	echo $output | grep -q "[0-9][.][0-9][.][0-9] https://"
    fi
    run rig resolve oldrel
    [[ "$status" -eq 0 ]]
    echo $output | grep -q "[0-9][.][0-9][.][0-9] https://"
    run rig resolve oldrel/3
    [[ "$status" -eq 0 ]]
    echo $output | grep -q "[0-9][.][0-9][.][0-9] https://"
    run rig resolve 4.5.1
    [[ "$status" -eq 0 ]]
    echo $output | grep -q "4[.]5[.]1 https://"
    run rig resolve 4.4
    [[ "$status" -eq 0 ]]
    echo $output | grep -q "4[.]4[.]3 https://"
}

@test "rm" {
    if ! rig ls | grep -q '^[* ] 4.0.5$'; then
        run rig add 4.0 --without-pak
        [[ "$status" -eq 0 ]]
        run rig ls
        echo "$output" | grep -q "^[* ] 4[.]0[.]5"
    fi
    run rig rm 4.0.5
    [[ "$status" -eq 0 ]]
    run rig list
    echo $output | grep -vq "^[* ] 4.0.5"
}

@test "system create-lib" {
    # Must already exist
    run R-4.5.1 -q -s -e 'file.exists(Sys.getenv("R_LIBS_USER"))'
    [[ $status -eq 0 ]]
    [[ "$output" = "[1] TRUE" ]]
    if ! is_retired; then
	run R-devel -q -s -e 'file.exists(Sys.getenv("R_LIBS_USER"))'
	[[ $status -eq 0 ]]
	[[ "$output" = "[1] TRUE" ]]
    fi
    run R-4.4.3 -q -s -e 'file.exists(Sys.getenv("R_LIBS_USER"))'
    [[ $status -eq 0 ]]
    [[ "$output" = "[1] TRUE" ]]
    run rig -vv system create-lib
    echo "$output"
    [[ $status -eq 0 ]]
}

@test "system add-pak" {
    if ! rig ls | grep -q '^[* ] 4.5.1'; then
	run rig -v add 4.5.1
	[[ "$status" -eq 0 ]]
    fi
    run rig default 4.5.1
    [[ "$status" -eq 0 ]]
    run rig system add-pak
    echo $output | grep -qE "(Installing|Updating) pak for R 4.5.1"
    run R-4.5.1 -q -s -e 'pak::lib_status()'
    [[ "$status" -eq 0 ]]

    if ! rig ls | grep -q '^[* ] 4.0.5$'; then
        run rig add 4.0.5
        [[ "$status" -eq 0 ]]
        run rig ls
        echo "$output" | grep -q "^[* ] 4[.]0[.]5"
    fi

    libdir=`R-4.0.5 -s -e 'cat(path.expand(Sys.getenv("R_LIBS_USER")))'`
    [[ "$libdir" == "" ]] && false
    run $SUDO rm -rf "$libdir"
    run $SUDO `which rig` system add-pak 4.0.5
    [[ "$status" -eq 0 ]]
    uid=`stat -c "%u" "$libdir"`
    [[ "$uid" -eq "`id -u`" ]]
}

@test "pkg install system requirements" {
    if ! rig ls | grep -q '^[* ] 4.5.1'; then
	run rig -v add 4.5.1
	[[ "$status" -eq 0 ]]
    fi
    lib="$BATS_TEST_TMPDIR/sysreqs-lib"
    rm -rf "$lib"

    # A source build of XML needs the libxml2 development files. XML has no
    # R package dependencies, and any libxml2 will do, so it compiles on every
    # distro. A dry run names the OS packages, and the command that installs
    # them, but installs nothing.
    run rig pkg install -r 4.5.1 --library "$lib" --platform source --dry-run XML
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "Checking system requirements"
    # Whether anything is missing depends on the image.
    echo "$output" | grep -qE "Missing [0-9]+ system package|All .* required system package"
    [[ ! -d "$lib" ]]

    # --no-sysreqs skips the check
    run rig pkg install -r 4.5.1 --library "$lib" --platform source --dry-run --no-sysreqs XML
    [[ "$status" -eq 0 ]]
    [[ "$output" != *"Checking system requirements"* ]]

    # The tests run as root, so rig installs the OS packages itself, and then
    # XML compiles. Not on openSUSE Leap 15.6: its repositories cannot install
    # libxml2-devel at all, because its readline-devel dependency conflicts
    # with the image's newer libncurses6. Plain `zypper install` fails the
    # same way.
    source /etc/os-release
    if [[ "$ID" != opensuse* ]]; then
        run $SUDO `which rig` pkg install -r 4.5.1 --library "$lib" --platform source XML
        [[ "$status" -eq 0 ]]
        echo "$output" | grep -qE "Installed [0-9]+ system package|All .* required system package"
        run R-4.5.1 -q -s -e "library(XML, lib.loc = '$lib'); cat(xmlValue(xmlRoot(xmlParse('<a>ok</a>'))))"
        [[ "$status" -eq 0 ]]
        [[ "$output" == *"ok"* ]]

        # rig pkg doctor finds nothing missing now
        run rig pkg doctor -r 4.5.1 --library "$lib"
        [[ "$status" -eq 0 ]]
        echo "$output" | grep -q "No problems found"
    fi

    # A package that needs libsodium, which none of the test images have. A
    # missing system package is a warning, so doctor still succeeds.
    mkdir -p "$lib/needsodium"
    printf 'Package: needsodium\nVersion: 1.0.0\nSystemRequirements: libsodium\n' \
        > "$lib/needsodium/DESCRIPTION"
    run rig pkg doctor -r 4.5.1 --library "$lib"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -qE "needsodium .* warning .* sysreqs .* needs libsodium-dev(el)?, not installed"
    echo "$output" | grep -q "To install the missing system packages, run:"
    echo "$output" | grep -qE "install .*libsodium-dev"
}

@test "proj init" {
    cd "$BATS_TEST_TMPDIR"
    rm -rf myproj && mkdir myproj && cd myproj

    # No R needs to be installed for the requested version, `rig proj init`
    # does not touch an R installation.
    run rig proj init -r 4.5.1
    [[ "$status" -eq 0 ]]
    [[ -f rproj.toml ]]
    [[ -f .Renviron ]]
    [[ -f .gitignore ]]
    [[ -f .rvenvlib/rvenv/DESCRIPTION ]]
    grep -q '^name = "myproj"$' rproj.toml
    grep -q '^R = ">= 4.5"$' rproj.toml
    grep -q '^R_LIBS_USER="${RVENV_CHILD_R_LIBS_USER:-.rvenvlib}"$' .Renviron
    grep -q '^/.rvenv/$' .gitignore
    grep -q '^Package: rvenv$' .rvenvlib/rvenv/DESCRIPTION
    # The project library is `rig proj sync`'s to create
    [[ ! -d .rvenv/lib ]]

    # The IDE leg: a plain R session in the project picks up the shim
    # package. Without a project library it warns and leaves the library path
    # as it was, instead of pointing the session at rig's own directory.
    run env -u RVENV R-4.5.1 -q -s -e 'cat(.libPaths()[1], Sys.getenv("R_LIBS_USER"))'
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "Project is not synced"
    [[ "$output" != *".rvenv"* ]]

    # Once the library exists, the shim resolves it and puts it first. The
    # rest of activation lives in `onload.R`, normally written by `rig proj
    # sync`; copy it in here to simulate a synced project without a full sync.
    mkdir -p .rvenv/lib
    cp "$DIR/../src/data/rvenv/onload.R" .rvenv/onload.R
    run env -u RVENV R-4.5.1 -q -s -e 'cat(.libPaths()[1])'
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "myproj/[.]rvenv/lib"

    # A library built for another R minor version is not attached: only a
    # warning, and the library path stays as it was.
    echo "r-minor = 0.0" > .rvenv/rvenv.cfg
    run env -u RVENV R-4.5.1 -q -s -e 'cat(.libPaths()[1], Sys.getenv("RVENV"))'
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "Project needs R 0.0"
    [[ "$output" != *".rvenv"* ]]
    rm .rvenv/rvenv.cfg
    rm .rvenv/onload.R
    rmdir .rvenv/lib

    # Refuses to overwrite, and says what is in the way
    run rig proj init -r 4.5.1
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "rproj.toml"
    echo "$output" | grep -q -- "--force"

    # --force keeps the user's own ignore rules and environment variables,
    # rig only manages its block
    echo "*.log" >> .gitignore
    echo "MY_PROJECT_VAR=1" >> .Renviron
    run rig proj init -r 4.5.1 --force
    [[ "$status" -eq 0 ]]
    grep -q '^[*].log$' .gitignore
    [[ "$(grep -c '^# rig rvenv start$' .gitignore)" -eq 1 ]]
    grep -q '^MY_PROJECT_VAR=1$' .Renviron
    [[ "$(grep -c '^# rig rvenv start$' .Renviron)" -eq 1 ]]
}

@test "proj scan" {
    cd "$BATS_TEST_TMPDIR"
    rm -rf scanproj && mkdir scanproj && cd scanproj
    mkdir -p R tests/testthat data-raw
    echo 'library(dplyr)' > analysis.R
    echo 'cli::cli_text("x")' > R/utils.R
    echo 'library(testthat)' > tests/testthat/test-a.R
    echo 'library(notused)' > data-raw/make.R
    printf -- '---\ntitle: x\n---\n\n```{r}\nlibrary(ggplot2)\n```\n' > report.Rmd

    # Works without a project, too
    run rig proj scan --json
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q '"package": "dplyr"'
    echo "$output" | grep -q '"package": "rmarkdown"'

    # Without --scan, init only hints at the scan
    run rig proj init -r 4.1
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "rig proj scan --fix"
    ! grep -q dplyr rproj.toml

    # --check fails with exit status 1, and names the missing packages
    run rig proj scan --check
    [[ "$status" -eq 1 ]]
    echo "$output" | grep -q "dplyr"
    echo "$output" | grep -q "testthat (dev"

    # --fix keeps comments, puts dev packages in the dev group
    sed -i.bak 's/^R = /# my comment\nR = /' rproj.toml && rm rproj.toml.bak
    grep -q '^# my comment$' rproj.toml
    run rig proj scan --fix --no-lock
    [[ "$status" -eq 0 ]]
    grep -q '^# my comment$' rproj.toml
    grep -q '^dplyr = "[*]"$' rproj.toml
    grep -q '^notused = "[*]"$' rproj.toml
    grep -q '^\[dependency-groups.dev\]$' rproj.toml
    grep -q '^testthat = "[*]"$' rproj.toml
    run rig proj scan --check
    [[ "$status" -eq 0 ]]

    # After excluding data-raw, notused is unused: --check passes, unless
    # --strict, and --fix --prune removes it
    printf '\n[tool.rig.scan]\nexclude = ["data-raw/**"]\n' >> rproj.toml
    run rig proj scan --check
    [[ "$status" -eq 0 ]]
    run rig proj scan --check --strict
    [[ "$status" -eq 1 ]]
    run rig proj scan --fix --prune --no-lock
    [[ "$status" -eq 0 ]]
    ! grep -q notused rproj.toml

    # init --scan
    rm -rf ../scanproj2 && mkdir ../scanproj2 && cd ../scanproj2
    mkdir -p tests data-raw
    echo 'library(dplyr)' > analysis.R
    echo 'library(testthat)' > tests/test.R
    echo 'library(notused)' > data-raw/make.R
    run rig proj init -r 4.1 --scan --scan-exclude 'data-raw/**'
    [[ "$status" -eq 0 ]]
    grep -q '^dplyr = "[*]"$' rproj.toml
    grep -q '^testthat = "[*]"$' rproj.toml
    ! grep -q notused rproj.toml
    grep -q '^exclude = \["data-raw/[*][*]"\]$' rproj.toml
}

@test "proj add" {
    cd "$BATS_TEST_TMPDIR"
    rm -rf addproj && mkdir addproj && cd addproj
    run rig proj init -r 4.5.1
    [[ "$status" -eq 0 ]]

    # --no-lock only edits the manifest, so none of this needs the network
    run rig proj add praise --no-lock
    [[ "$status" -eq 0 ]]
    grep -q '^praise = "\*"$' rproj.toml

    # a bare version means "compatible with", written out as such
    run rig proj add jsonlite@1.8.0 --no-lock
    [[ "$status" -eq 0 ]]
    grep -q '^jsonlite = "\^1.8.0"$' rproj.toml

    # --dev adds to the dev dependency group
    run rig proj add 'testthat@>= 3.0' --dev --no-lock
    [[ "$status" -eq 0 ]]
    grep -q '^\[dependency-groups.dev\]$' rproj.toml
    grep -q '^testthat = ">= 3.0"$' rproj.toml

    # adding a package again updates its version requirement
    run rig proj add 'testthat@>= 3.2' --dev --no-lock
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "Updated testthat"
    grep -q '^testthat = ">= 3.2"$' rproj.toml

    # a version requirement that does not parse is refused, and the manifest
    # is left alone
    run rig proj add 'praise@nope' --no-lock
    [[ "$status" -ne 0 ]]
    grep -q '^praise = "\*"$' rproj.toml
}

@test "proj lock uses the platforms of the manifest" {
    cd "$BATS_TEST_TMPDIR"
    rm -rf platproj && mkdir platproj && cd platproj
    run rig proj init -r 4.1
    [[ "$status" -eq 0 ]]
    run rig proj add --no-lock cli
    [[ "$status" -eq 0 ]]
    printf '\n[tool.rig]\nplatforms = ["macos-arm64", "ubuntu-24.04-x86_64", "source"]\n' >> rproj.toml

    run rig proj lock
    [[ "$status" -eq 0 ]]
    grep -q '^platform = "aarch64-apple-darwin"$' rproj.lock
    grep -q '^platform = "x86_64-unknown-linux-gnu-ubuntu-24.04"$' rproj.lock
    grep -q '^platform = "source"$' rproj.lock
    ! grep -q '^platform = "x86_64-w64-mingw32"$' rproj.lock

    # --add-platform adds to the manifest's platforms
    run rig proj lock --add-platform windows-x86_64
    [[ "$status" -eq 0 ]]
    grep -q '^platform = "x86_64-w64-mingw32"$' rproj.lock
}

@test "proj lock uses the R versions of the manifest" {
    cd "$BATS_TEST_TMPDIR"
    rm -rf rverproj && mkdir rverproj && cd rverproj
    run rig proj init -r 4.1
    [[ "$status" -eq 0 ]]
    run rig proj add --no-lock cli
    [[ "$status" -eq 0 ]]
    printf '\n[tool.rig]\nr-versions = ["4.4", "4.5"]\nplatforms = ["source"]\n' >> rproj.toml

    run rig proj lock
    [[ "$status" -eq 0 ]]
    grep -q '^r_version = "4.4"$' rproj.lock
    grep -q '^r_version = "4.5"$' rproj.lock

    # --r-version replaces the manifest's R versions
    run rig proj lock --r-version 4.5
    [[ "$status" -eq 0 ]]
    ! grep -q '^r_version = "4.4"$' rproj.lock
    grep -q '^r_version = "4.5"$' rproj.lock
}

@test "pkg sync" {
    cd "$BATS_TEST_TMPDIR"
    rm -rf pkgsync && mkdir -p pkgsync/proj pkgsync/run
    cd pkgsync/proj
    run rig proj init -r 4.5
    [[ "$status" -eq 0 ]]
    run rig proj add --no-lock cli
    [[ "$status" -eq 0 ]]
    run rig proj lock
    [[ "$status" -eq 0 ]]
    cp rproj.lock ../app.lock
    cd ../run

    # a lock file that is not there is an error, and creates nothing
    run rig pkg sync ../nope.lock --library ../lib
    [[ "$status" -ne 0 ]]
    [[ ! -e ../lib ]]
    # a lock file is used as it is, and nothing is removed
    run rig pkg sync ../app.lock --frozen
    [[ "$status" -ne 0 ]]
    run rig pkg sync ../app.lock --inexact
    [[ "$status" -ne 0 ]]

    # a dry run creates nothing
    run rig pkg sync ../app.lock --library ../lib --dry-run --no-install-r --no-sysreqs
    [[ "$status" -eq 0 ]]
    [[ ! -e ../lib ]]

    # from a directory with no project files, only the library is written,
    # and it gets no sync stamp
    run rig pkg sync ../app.lock --library ../lib --no-install-r --no-sysreqs
    [[ "$status" -eq 0 ]]
    [[ -z "$(ls -A .)" ]]
    [[ -d ../lib/cli && ! -e ../lib/.synced ]]

    # packages already in the library are left alone, even if the lock file
    # does not list them
    mkdir ../lib/extra
    printf 'Package: extra\nVersion: 1.0\n' > ../lib/extra/DESCRIPTION
    run rig pkg sync ../app.lock -l ../lib --no-install-r --no-sysreqs
    [[ "$status" -eq 0 ]]
    [[ -d ../lib/extra && -d ../lib/cli ]]

    # the project environment is left alone, also for the project's own lock
    # file, which is the default
    cd ../proj
    run rig pkg sync --library ../lib2 --no-install-r --no-sysreqs
    [[ "$status" -eq 0 ]]
    [[ -d ../lib2/cli ]]
    [[ ! -e .rvenv/rvenv.cfg && ! -e .rvenv/lib ]]

    # the project's own package is installed from the directory of the lock
    # file, which needs the project there
    sed -i 's/^type = "project"$/type = "package"/' rproj.toml
    run rig proj lock
    [[ "$status" -eq 0 ]]
    cp rproj.lock ../pkg.lock
    cd ../run
    run rig pkg sync ../pkg.lock --library ../pkg-lib --no-install-r --no-sysreqs
    [[ "$status" -ne 0 ]]
    [[ ! -e ../pkg-lib ]]
    run rig pkg sync ../pkg.lock --library ../pkg-lib \
        --no-install-project --no-install-r --no-sysreqs
    [[ "$status" -eq 0 ]]
    [[ -d ../pkg-lib/cli ]]
}

@test "run script with inline dependencies" {
    cd "$BATS_TEST_TMPDIR"
    rm -rf scriptdir && mkdir scriptdir && cd scriptdir

    # a plain script runs like `rig run -f`
    printf 'cat(commandArgs(TRUE), "\\n")\n' > plain.R
    run rig run plain.R a b
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^a b"

    # Rscript gets the arguments without an extra `--args`
    run rig run --rscript plain.R a b
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^a b"
    run rig run --rscript -e 'cat(commandArgs(TRUE), "\n")' a b
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^a b"

    # a script with a #! line can have any name, and gets all arguments
    # after it, even the ones that look like flags
    printf '#!/usr/bin/env -S rig run\ncat(commandArgs(TRUE), "\\n")\n' > shebang
    chmod +x shebang
    run ./shebang --foo -- bar --help
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q -- "^--foo -- bar --help"

    cat > deps.R <<'SCRIPT'
# /// script
# [dependencies]
# R = ">= 4.1"
# praise = "*"
# ///
cat("praise", format(packageVersion("praise")), "\n")
cat("libpath", .libPaths()[1], "\n")
cat("args", commandArgs(TRUE), "\n")
SCRIPT
    run rig run deps.R x
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^praise "
    echo "$output" | grep -q "^libpath .*scripts"
    echo "$output" | grep -q "^args x"

    # the second run reuses the environment
    run rig run deps.R
    [[ "$status" -eq 0 ]]
    ! echo "$output" | grep -q "Setting up the environment"

    # --upgrade-package solves the environment again
    run rig run -P praise deps.R
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "Re-locking the environment"
    echo "$output" | grep -q "^praise "

    # the upgrade flags only work for scripts with a block
    run rig run --upgrade plain.R
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "only work for scripts"

    # setting up the environment writes nothing to stdout, that is the
    # script's. --no-cache forces a new environment.
    printf '# /// script\n# [dependencies]\n# praise = "*"\n# ///\ncat("only this\\n")\n' > quiet.R
    out="$(rig --no-cache run quiet.R 2>/dev/null)"
    [[ "$out" == "only this" ]]

    # a broken block is an error
    printf '# /// script\n# [dependencies]\n1\n' > bad.R
    run rig run bad.R
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "does not start with"
}

@test "proj repositories" {
    cd "$BATS_TEST_TMPDIR"
    rm -rf repoproj && mkdir repoproj && cd repoproj
    run rig proj init -r 4.1
    [[ "$status" -eq 0 ]]

    # --with-repos adds the repository and pins the package to it
    run rig proj add --no-lock --with-repos rlib=https://r-lib.r-universe.dev cli
    [[ "$status" -eq 0 ]]
    grep -q '^cli = { version = "\*", repository = "rlib" }$' rproj.toml
    grep -q '^url = "https://r-lib.r-universe.dev"$' rproj.toml

    run rig proj lock --platform source
    [[ "$status" -eq 0 ]]
    grep -q '^repository = "rlib"$' rproj.lock
    grep -q '^\[\[tool.rig.repository\]\]$' rproj.lock

    # a pin to a repository that is turned off is an error
    run rig proj lock --platform source --without-repos=rlib
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "turned off"

    # so is an unknown repository name
    run rig proj lock --platform source --with-repos=nope
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "Unknown repository"
}

@test "proj init/add/remove --script" {
    cd "$BATS_TEST_TMPDIR"
    rm -rf scriptedit && mkdir scriptedit && cd scriptedit

    # init adds a block after the shebang, and refuses to replace it
    printf '#!/usr/bin/env -S rig run\ncat("praise", format(packageVersion("praise")), "\\n")\n' > s.R
    run rig proj init --script s.R
    [[ "$status" -eq 0 ]]
    [[ "$(sed -n 2p s.R)" == "# /// script" ]]
    grep -q '^# R = ">= ' s.R
    run rig proj init --script s.R
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "already has"
    [[ ! -e rproj.toml ]]

    # init creates a missing script
    run rig proj init --script new.R
    [[ "$status" -eq 0 ]]
    [[ "$(head -1 new.R)" == "# /// script" ]]

    # add edits the block and sets up the environment
    run rig proj add --script s.R praise
    [[ "$status" -eq 0 ]]
    grep -q '^# praise = "\*"$' s.R
    run rig run s.R
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^praise "
    ! echo "$output" | grep -q "Setting up the environment"

    # a package that does not exist leaves the script alone
    cp s.R s.R.orig
    run rig proj add --script s.R notapackageatall
    [[ "$status" -ne 0 ]]
    [[ "$(< s.R)" == "$(< s.R.orig)" ]]

    # remove edits the block, a missing name is an error
    run rig proj remove --script s.R praise --no-lock
    [[ "$status" -eq 0 ]]
    ! grep -q 'praise = ' s.R
    run rig proj remove --script s.R praise --no-lock
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "Not a dependency"
}

@test "script lock files" {
    cd "$BATS_TEST_TMPDIR"
    rm -rf scriptlock && mkdir scriptlock && cd scriptlock

    # a script without a block cannot be locked
    printf 'cat("hi\\n")\n' > plain.R
    run rig proj lock --script plain.R
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "has no"
    [[ ! -e plain.R.lock ]]

    cat > s.R <<'SCRIPT'
# /// script
# [dependencies]
# praise = "*"
# ///
cat("praise", format(packageVersion("praise")), "\n")
SCRIPT
    run rig proj lock --script s.R
    [[ "$status" -eq 0 ]]
    grep -q 'package = "praise"' s.R.lock
    [[ "$(grep -c '^\[\[targets\]\]' s.R.lock)" -gt 1 ]]

    # run uses the lock file, and does not change it
    cp s.R.lock s.R.lock.orig
    run rig run s.R
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^praise "
    [[ "$(< s.R.lock)" == "$(< s.R.lock.orig)" ]]
    run rig run --locked s.R
    [[ "$status" -eq 0 ]]

    # a changed block does not fit the lock file any more: --locked fails,
    # a plain run updates the lock file
    cat > s.R <<'SCRIPT'
# /// script
# [dependencies]
# praise = "*"
# glue = "*"
# ///
cat("praise", format(packageVersion("praise")), "\n")
SCRIPT
    run rig run --locked s.R
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "does not fit"
    [[ "$(< s.R.lock)" == "$(< s.R.lock.orig)" ]]
    run rig run s.R
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^praise "
    grep -q 'package = "glue"' s.R.lock
    run rig run --locked s.R
    [[ "$status" -eq 0 ]]

    # --locked only works for scripts with a block
    run rig run --locked plain.R
    [[ "$status" -ne 0 ]]
}

@test "tool in admin mode" {
    tmp="$BATS_TEST_TMPDIR"
    export RIG_TOOL_DIR="$tmp/tools" RIG_BINARY_DIR="$tmp/bin" RIG_CACHE_DIR="$tmp/cache"

    run rig -q --admin tool install bin:air
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/air" --version
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "air"

    # the installed tool is a copy owned by root, not a link into the cache
    target="$(readlink "$RIG_BINARY_DIR/air")"
    [[ "$target" == "$RIG_TOOL_DIR/bin/air/"* ]]
    [[ "$(stat -c %u "$target")" -eq 0 ]]

    run rig -q --admin tool list
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^bin:air "

    # already installed, nothing to do
    run rig -q --admin tool install bin:air
    [[ "$status" -eq 0 ]]

    run rig -q --admin tool uninstall bin:air
    [[ "$status" -eq 0 ]]
    [[ ! -e "$RIG_BINARY_DIR/air" ]]
    [[ ! -e "$RIG_TOOL_DIR/bin/air" ]]
}

@test "tool, R packages in admin mode" {
    tmp="$BATS_TEST_TMPDIR"
    export RIG_TOOL_DIR="$tmp/tools" RIG_BINARY_DIR="$tmp/bin" RIG_CACHE_DIR="$tmp/cache"
    pkg="$tmp/rtool"
    cp -R "$BATS_TEST_DIRNAME/fixtures/rtool" "$pkg"

    # uses the default admin-mode R
    run rig -q --admin tool install --from "$pkg" hello
    echo "$output"
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/hello"
    echo "$output"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Hello, world!"
    echo "$output" | grep -q "^library: .*tools/r/rtool/.rvenv/lib"

    # the installed tool is a copy owned by root, built in the user's cache
    target="$(readlink "$RIG_BINARY_DIR/hello")"
    [[ "$target" == "$RIG_TOOL_DIR/r/rtool/"* ]]
    [[ "$(stat -c %u "$target")" -eq 0 ]]
    [[ "$(stat -c %u "$RIG_TOOL_DIR/r/rtool/.rvenv/lib/rtool/DESCRIPTION")" -eq 0 ]]
    # As root (e.g. on CI) rig is elevated already, and it builds the tool
    # in place, without staging it in the cache and without sudo. So these
    # checks only make sense for a regular user.
    if [[ "$EUID" -ne 0 ]]; then
        [[ -z "$(find "$RIG_CACHE_DIR" -user 0)" ]]
        # the staged copy is gone
        [[ -z "$(ls -A "$RIG_CACHE_DIR/tools/staging")" ]]
        # nothing points to the staging directory
        # (bats ignores the status of `! cmd`, hence the `|| false`)
        ! grep -rq "tools/staging" "$RIG_TOOL_DIR/r/rtool" || false
    fi

    run rig -q --admin tool list
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^rtool  *1[.]0[.]0 .*hello"

    # installed already, upgrade has nothing to do
    run rig --admin tool install --from "$pkg" hello
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "already installed"
    run rig --admin tool upgrade rtool
    echo "$output"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "up to date"
    if [[ "$EUID" -ne 0 ]]; then
        [[ -z "$(ls -A "$RIG_CACHE_DIR/tools/staging")" ]]
    fi

    # --reinstall builds it again
    run rig -q --admin tool install --reinstall --from "$pkg" hello
    echo "$output"
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/hello"
    echo "$output" | grep -q "^Hello, world!"

    # run uses the installed tool, without sudo
    run rig -q --admin tool run --from rtool hello
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^library: .*tools/r/rtool/"

    run rig -q --admin tool uninstall rtool
    [[ "$status" -eq 0 ]]
    [[ ! -e "$RIG_BINARY_DIR/hello" ]]
    [[ ! -e "$RIG_TOOL_DIR/r/rtool" ]]
}
