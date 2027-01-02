#!/usr/bin/env bats

setup() {
    DIR="$( cd "$( dirname "$BATS_TEST_FILENAME" )" >/dev/null 2>&1 && pwd )"
    # make executables in src/ visible to PATH
    PATH="$DIR/../target/debug:$PATH"
}

teardown() {
    # An admin-mode install creates the tool and binary dirs as root, so
    # bats could not remove its temporary directory without sudo.
    if [[ "$BATS_TEST_DESCRIPTION" == "tool"*"in admin mode" ]]; then
        sudo rm -rf "$BATS_TEST_TMPDIR/tools" "$BATS_TEST_TMPDIR/bin"
    fi
}

# These run before any `rig add`, on purpose: they must work with no R
# installed, which is when they are the most useful.

@test "system dirs" {
    run rig -q system dirs
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Mode  *admin$"
    echo "$output" | grep -q "^Architecture  *\(arm64\|x86_64\)$"
    echo "$output" | grep -q "^R root  */Library/Frameworks/R[.]framework/Versions$"
    echo "$output" | grep -q "^Binary dir  */usr/local/bin$"
    echo "$output" | grep -q "^Config file  */"
    # TMPDIR is already per user on macOS, so only the trailing uid is fixed
    echo "$output" | grep -q "^Download dir  */.*rig-$(id -u)$"
    # rtools-dir is Windows only
    echo "$output" | grep -vq "^Rtools root"

    run rig -q system dirs --json
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q '"r_root": "/Library/Frameworks/R.framework/Versions"'
    echo "$output" | grep -q '"arch":'
    echo "$output" | grep -vq '"rtools_root"'

    run rig -q --json system dirs
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q '"binary_dir": "/usr/local/bin"'
}

@test "system dirs, single directory" {
    run rig -q system dirs --r
    [[ "$status" -eq 0 ]]
    [[ "$output" = "/Library/Frameworks/R.framework/Versions" ]]

    run rig -q system dirs --binary
    [[ "$status" -eq 0 ]]
    [[ "$output" = "/usr/local/bin" ]]

    for opt in --app-data --cache --download --log; do
	run rig -q system dirs $opt
	[[ "$status" -eq 0 ]]
	echo "$output" | grep -q "^/"
    done

    # the download directory is per user id, and not per mode: rig escalates
    # before it downloads in admin mode, so the uid already tells the two apart
    run rig -q system dirs --download
    echo "$output" | grep -q "rig-$(id -u)$"
    dl="$output"
    run rig -q --user system dirs --download
    [[ "$output" = "$dl" ]]

    # both architectures share a root on macOS, so --arch is accepted and ignored
    run rig -q system dirs --r --arch x86_64
    [[ "$status" -eq 0 ]]
    [[ "$output" = "/Library/Frameworks/R.framework/Versions" ]]

    # the effective value follows the overrides
    run env RIG_R_INSTALL_DIR=/tmp/rig-r rig -q system dirs --r
    [[ "$output" = "/tmp/rig-r" ]]
    run env RIG_BINARY_DIR=/tmp/rig-bin rig -q system dirs --binary
    [[ "$output" = "/tmp/rig-bin" ]]
    run env RIG_DOWNLOAD_DIR=/tmp/rig-dl rig -q system dirs --download
    [[ "$output" = "/tmp/rig-dl" ]]

    run env RIG_MODE=user rig -q system dirs --r
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "/[.]local/share/rig/r$"
    run rig -q --user system dirs --binary
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "/[.]local/bin$"

    # the data directory holds the R installations, unless the R
    # installation directory is set explicitly
    run rig -q --user system dirs --data
    echo "$output" | grep -q "/[.]local/share/rig$"
    run rig -q --admin system dirs --data
    [[ "$output" = "(none in admin mode)" ]]
    run env RIG_DATA_DIR=/tmp/rig-data rig -q --user system dirs --data
    [[ "$output" = "/tmp/rig-data" ]]
    run env RIG_DATA_DIR=/tmp/rig-data rig -q --user system dirs --r
    [[ "$output" = "/tmp/rig-data/r" ]]
    run env RIG_DATA_DIR=/tmp/rig-data RIG_R_INSTALL_DIR=/tmp/rig-r rig -q --user system dirs --r
    [[ "$output" = "/tmp/rig-r" ]]
    run rig -q system dirs --app-data
    echo "$output" | grep -q "/Library/Application Support/com.gaborcsardi.rig$"

    # the single directory and the overview agree
    run rig -q system dirs --json
    echo "$output" | grep -q "\"r_root\": \"$(rig -q system dirs --r)\""

    # the selectors are mutually exclusive and cannot be combined with --json
    run rig -q system dirs --r --binary
    [[ ! "$status" -eq 0 ]]
    run rig -q system dirs --r --json
    [[ ! "$status" -eq 0 ]]

    # hidden no-op off Windows
    run rig -q system dirs --rtools
    [[ "$status" -eq 0 ]]
    [[ -z "$output" ]]

    # hidden no-op off Linux
    run rig -q system dirs --fonts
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
    if ! rig ls | grep -q '^[* ] 4.1'; then
        run sudo rig add 4.1 -a x86_64
        [[ "$status" -eq 0 ]]
        run rig ls
        echo "$output" | grep -q "^[* ] 4.1"
    fi
    run sudo rig system make-links
    [[ "$status" -eq 0 ]]
    run R-4.1 -q -s -e 'cat(as.character(getRversion()))'
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^4[.]1[.][0-9]$"

    if ! rig ls | grep -q '^[* ] 4.0'; then
        run sudo rig add 4.0 -a x86_64
        [[ "$status" -eq 0 ]]
        run rig ls
        echo "$output" | grep -q "^[* ] 4.0"
    fi
    run sudo rig system make-links
    [[ "$status" -eq 0 ]]
    run R-4.0 -q -s -e 'cat(as.character(getRversion()))'
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^4[.]0[.]5$"

    devel=$(rig resolve devel | cut -f1 -d" " | sed 's/\.[^..]*$//')
    if ! rig ls | grep -q "^[* ] $devel"; then
        run sudo rig add devel
        [[ "$status" -eq 0 ]]
        run rig ls
        echo "$output" | grep -q "^[* ] $devel"
    fi
    run sudo rig system make-links
    [[ "$status" -eq 0 ]]
    run R-devel -q -s -e 'cat(as.character(getRversion()))'
    [[ "$status" -eq 0 ]]
    echo $output
    echo "$output" | grep -q "^$devel[.][0-9]\$"

    if [[ "$(arch)" = "arm64" ]]; then
        if ! rig ls | grep -q '^[* ] 4.1'; then
            run sudo rig add 4.1 --arch arm64
            [[ "$status" -eq 0 ]]
            run rig ls
            echo "$output" | grep -q "^[* ] 4.1-arm64"
        fi
    fi
}

@test "add with arch suffix" {
    if [[ "$(arch)" != "arm64" ]]; then
        skip "needs an arm64 machine"
    fi
    run rig resolve 4.3-x86_64
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "x86_64[.]pkg"
    # the suffix overrides --arch
    run rig resolve --arch x86_64 4.3-arm64
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "arm64[.]pkg"

    run sudo rig add --without-pak 4.3 4.3-x86_64
    [[ "$status" -eq 0 ]]
    run rig ls
    echo "$output" | grep -q "^[* ] 4.3-arm64"
    echo "$output" | grep -q "^[* ] 4.3-x86_64"
    run sudo rig rm 4.3-arm64 4.3-x86_64
    [[ "$status" -eq 0 ]]
}

@test "default" {
    run rig default
    [[ "$status" -eq 0 ]]
    run sudo rig default 4.1
    [[ "$status" -eq 0 ]]
    run rig default
    [[ "$output" = "4.1" ]]
    run sudo rig default 1.0
    [[ ! "$status" -eq 0 ]]
    echo $output | grep -q "is not installed"
}

@test "list" {
    run rig default 4.1
    run rig list
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^[*] 4.1[ ]*[(]R 4[.]1[.][0-9][)]"
    run rig ls
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^  4.0"
}

@test "repos add/enable/disable/rm" {
    run rig repos add rigtest https://cloud.r-project.org --title "rig test repo"
    [[ "$status" -eq 0 ]]
    run rig repos available
    echo "$output" | grep -q "^rigtest .*custom"
    run rig repos enable rigtest -r 4.1
    [[ "$status" -eq 0 ]]
    run rig repos list -r 4.1
    echo "$output" | grep -q "^rigtest "
    # choices survive a new setup
    run rig repos setup -r 4.1
    [[ "$status" -eq 0 ]]
    run rig repos list -r 4.1
    echo "$output" | grep -q "^rigtest "
    run rig repos disable rigtest -r 4.1
    [[ "$status" -eq 0 ]]
    run rig repos list -r 4.1
    ! echo "$output" | grep -q "^rigtest "
    run rig repos enable rigtest -r 4.1
    run rig repos rm rigtest
    [[ "$status" -eq 0 ]]
    run rig repos list -r 4.1
    ! echo "$output" | grep -q "^rigtest "
    run rig repos rm cran
    [[ ! "$status" -eq 0 ]]
}

@test "rig pkg uses the configured repositories" {
    # Clean up before checking anything, so a failure does not leave the
    # repository setup changed for the other tests.
    # Not a CRAN mirror: rig serves those from the extended CRAN metadata,
    # so they have no metadata of their own.
    run rig repos add rigtest https://r-lib.r-universe.dev --enable -r 4.1
    add_status=$status
    run rig pkg deps cli --r-version 4.1
    deps_status=$status
    deps_output=$output
    rig repos rm rigtest
    [[ "$add_status" -eq 0 ]]
    [[ "$deps_status" -eq 0 ]]
    echo "$deps_output" | grep -q "metadata of repository rigtest"
}

@test "add --json" {
    # Already installed, so nothing is installed, only reported.
    run bash -c "rig add --json 4.0.5 -a x86_64 2>/dev/null"
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q '"name": "4.0"'
    echo "$output" | grep -q '"version": "4.0.5"'
    echo "$output" | grep -q '"default": false\(,\|$\)'
    echo "$output" | grep -q '"new-install": false\(,\|$\)'
}

@test "resolve" {
    run rig resolve devel
    [[ "$status" -eq 0 ]]
    echo $output | grep -q "[0-9][.][0-9][.][0-9] https://"
    run rig resolve release
    [[ "$status" -eq 0 ]]
    echo $output | grep -q "[0-9][.][0-9][.][0-9] https://"
    run rig resolve devel -a arm64
    [[ "$status" -eq 0 ]]
    echo $output | grep -q "[0-9][.][0-9][.][0-9] https://"
    run rig resolve oldrel
    [[ "$status" -eq 0 ]]
    echo $output | grep -q "[0-9][.][0-9][.][0-9] https://"
    run rig resolve -a x86_64 oldrel/3
    [[ "$status" -eq 0 ]]
    echo $output | grep -q "[0-9][.][0-9][.][0-9] https://"
    run rig resolve 4.1.1
    [[ "$status" -eq 0 ]]
    echo $output | grep -q "4[.]1[.]1 https://"
    run rig resolve -a x86_64 4.0
    [[ "$status" -eq 0 ]]
    echo $output | grep -q "4[.]0[.]5 https://"
}

@test "rm" {
    if ! rig ls | grep -q '^[* ] 3.3'; then
        run sudo rig add -a x86_64 3.3 --without-pak
        [[ "$status" -eq 0 ]]
        run rig ls
        echo "$output" | grep -q "[* ] 3[.]3"
    fi
    run sudo rig rm 3.3
    [[ "$status" -eq 0 ]]
    run rig list
    echo $output | grep -vq "^[* ] 3.3$"
}

@test "system create-lib" {
    run rig system create-lib
    [[ $status -eq 0 ]]
    run R-4.1 -q -s -e 'file.exists(Sys.getenv("R_LIBS_USER"))'
    [[ $status -eq 0 ]]
    [[ "$output" = "[1] TRUE" ]]
    run R-4.0 -q -s -e 'file.exists(Sys.getenv("R_LIBS_USER"))'
    [[ $status -eq 0 ]]
    [[ "$output" = "[1] TRUE" ]]
}

@test "system add-pak" {
    run sudo rig default 4.1
    [[ "$status" -eq 0 ]]
    run rig system add-pak
    echo $output | grep -qE "(Installing|Updating) pak for R 4.1"
    run R-4.1 -q -s -e 'pak::lib_status()'
    [[ "$status" -eq 0 ]]

    if ! rig ls | grep -q '^[* ] 3.5'; then
        run sudo rig add -a x86_64 3.5
        [[ "$status" -eq 0 ]]
        run rig ls
        echo "$output" | grep -q "[* ] 3[.]5"
    fi

    libdir=`R-3.5 -s -e 'cat(path.expand(Sys.getenv("R_LIBS_USER")))'`
    [[ "$libdir" == "" ]] && false
    run sudo rm -rf "$libdir"
    run sudo rig system add-pak 3.5
    [[ "$status" -eq 0 ]]
    uid=`stat -f "%u" "$libdir"`
    [[ "$uid" -eq "`id -u`" ]]
}

@test "system fix-permissions" {
    run sudo rig system fix-permissions
    [[ "$status" -eq 0 ]]
    run ls -ld /Library/Frameworks/R.framework/Versions/4.1/Resources/library
    [[ "$status" -eq 0 ]]
    echo $output | grep -q -- "drwxr-xr-x"
}


@test "system forget" {
    run sudo rig system forget
    [[ $status -eq 0 ]]
    function pkgs {
        pkgutil --pkgs | grep -i r-project | grep -v clang
    }
    run pkgs
    [[ $status -eq 1 ]]
    [[ "$output" = "" ]]
}

@test "system make-orthogonal" {
    run sudo rig system make-orthogonal
    [[ $status -eq 0 ]]
}

@test "system no-openmp" {
    run sudo rig system no-openmp
    [[ $status -eq 0 ]]
    run grep -q fopenmp /Library/Frameworks/R.framework/Versions/4.1/Resources/etc/Makeconf
    [[ $status -eq 1 ]]
}

@test "system blas" {
    run sudo rig system blas set accelerate 4.1
    [[ $status -eq 0 ]]
    run readlink /Library/Frameworks/R.framework/Versions/4.1/Resources/lib/libRblas.dylib
    [[ "$output" == "libRblas.vecLib.dylib" ]]
    run rig system blas status 4.1
    [[ $status -eq 0 ]]
    echo $output | grep -q -- "accelerate"

    run sudo rig system blas set reference 4.1
    [[ $status -eq 0 ]]
    run readlink /Library/Frameworks/R.framework/Versions/4.1/Resources/lib/libRblas.dylib
    [[ "$output" == "libRblas.0.dylib" ]]
    run rig system blas status 4.1
    [[ $status -eq 0 ]]
    echo $output | grep -q -- "reference"
}

@test "system allow-debugger" {
    run sudo rig default 4.1
    [[ "$status" -eq 0 ]]
    run sudo rig system allow-debugger
    if [[ "$(uname -r | cut -d. -f1)" -lt "21" ]]; then
	run codesign -d --entitlements :- /Library/Frameworks/R.framework/Versions/4.1/Resources/bin/exec/R
    else
	run codesign -d --entitlements :- /Library/Frameworks/R.framework/Versions/4.1/Resources/bin/exec/R
    fi
    echo $output | grep -q -- "com.apple.security.get-task-allow"
}

@test "proj init" {
    cd "$BATS_TEST_TMPDIR"
    rm -rf myproj && mkdir myproj && cd myproj

    # No R needs to be installed for the requested version, `rig proj init`
    # does not touch an R installation.
    run rig proj init -r 4.1
    [[ "$status" -eq 0 ]]
    [[ -f rproj.toml ]]
    [[ -f .Renviron ]]
    [[ -f .gitignore ]]
    [[ -f .rvenvlib/rvenv/DESCRIPTION ]]
    grep -q '^name = "myproj"$' rproj.toml
    grep -q '^R = ">= 4.1"$' rproj.toml
    grep -q '^R_LIBS_USER="${RVENV_CHILD_R_LIBS_USER:-.rvenvlib}"$' .Renviron
    grep -q '^/.rvenv/$' .gitignore
    grep -q '^Package: rvenv$' .rvenvlib/rvenv/DESCRIPTION
    # The project library is `rig proj sync`'s to create
    [[ ! -d .rvenv/lib ]]

    # The IDE leg: a plain R session in the project picks up the shim
    # package. Without a project library it warns and leaves the library path
    # as it was, instead of pointing the session at rig's own directory.
    run env -u RVENV R-4.1 -q -s -e 'cat(.libPaths()[1], Sys.getenv("R_LIBS_USER"))'
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "Project is not synced"
    [[ "$output" != *".rvenv"* ]]

    # Once the library exists, the shim resolves it and puts it first. The
    # rest of activation lives in `onload.R`, normally written by `rig proj
    # sync`; copy it in here to simulate a synced project without a full sync.
    mkdir -p .rvenv/lib
    cp "$DIR/../src/data/rvenv/onload.R" .rvenv/onload.R
    run env -u RVENV R-4.1 -q -s -e 'cat(.libPaths()[1])'
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "myproj/[.]rvenv/lib"

    # A library built for another R minor version is not attached: only a
    # warning, and the library path stays as it was.
    echo "r-minor = 0.0" > .rvenv/rvenv.cfg
    run env -u RVENV R-4.1 -q -s -e 'cat(.libPaths()[1], Sys.getenv("RVENV"))'
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "Project needs R 0.0"
    [[ "$output" != *".rvenv"* ]]
    rm .rvenv/rvenv.cfg
    rm .rvenv/onload.R
    rmdir .rvenv/lib

    # Refuses to overwrite, and says what is in the way
    run rig proj init -r 4.1
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "rproj.toml"
    echo "$output" | grep -q -- "--force"

    # --force keeps the user's own ignore rules and environment variables,
    # rig only manages its block
    echo "*.log" >> .gitignore
    echo "MY_PROJECT_VAR=1" >> .Renviron
    run rig proj init -r 4.1 --force
    [[ "$status" -eq 0 ]]
    grep -q '^[*].log$' .gitignore
    [[ "$(grep -c '^# rig rvenv start$' .gitignore)" -eq 1 ]]
    grep -q '^MY_PROJECT_VAR=1$' .Renviron
    [[ "$(grep -c '^# rig rvenv start$' .Renviron)" -eq 1 ]]
}

@test "proj import" {
    cd "$BATS_TEST_TMPDIR"
    rm -rf impproj && mkdir impproj && cd impproj

    cat > DESCRIPTION <<-EOF
	Package: impproj
	Version: 1.2.3
	Title: A Test Package
	Depends: R (>= 4.1)
	Imports: jsonlite
	EOF

    # A full import sets up the whole project, not just the manifest.
    run rig proj import
    [[ "$status" -eq 0 ]]
    [[ -f rproj.toml ]]
    [[ -f .Renviron ]]
    [[ -f .gitignore ]]
    [[ -f .rvenvlib/rvenv/DESCRIPTION ]]
    grep -q '^name = "impproj"$' rproj.toml
    grep -q '^version = "1.2.3"$' rproj.toml
    grep -q '^R = ">= 4.1"$' rproj.toml
    grep -q '^jsonlite = ' rproj.toml
    # DESCRIPTION is rewritten from rproj.toml
    grep -q '^Config/rig/note:' DESCRIPTION

    # Refuses to overwrite the manifest, and says what to do instead
    run rig proj import
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "rproj.toml"
    echo "$output" | grep -q -- "--dependencies"

    # Refuses to overwrite the .rvenv files, and says what is in the way
    rm rproj.toml
    run rig proj import
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q ".rvenvlib"
    echo "$output" | grep -q -- "--force"

    run rig proj import --force
    [[ "$status" -eq 0 ]]

    # --keep-description leaves DESCRIPTION alone
    cd "$BATS_TEST_TMPDIR"
    rm -rf impkeep && mkdir impkeep && cd impkeep
    printf 'Package: impkeep\nVersion: 1.0.0\nImports: jsonlite\n' > DESCRIPTION
    cp DESCRIPTION DESCRIPTION.orig
    run rig proj import --keep-description
    [[ "$status" -eq 0 ]]
    cmp DESCRIPTION DESCRIPTION.orig

    # --dependencies only writes the manifest
    cd "$BATS_TEST_TMPDIR"
    rm -rf impdeps && mkdir impdeps && cd impdeps
    printf 'Package: impdeps\nVersion: 1.0.0\nImports: jsonlite\n' > DESCRIPTION
    cp DESCRIPTION DESCRIPTION.orig
    run rig proj import --dependencies
    [[ "$status" -eq 0 ]]
    [[ -f rproj.toml ]]
    [[ ! -e .rvenv ]]
    [[ ! -e .Renviron ]]
    cmp DESCRIPTION DESCRIPTION.orig
}

@test "proj import remotes" {
    cd "$BATS_TEST_TMPDIR"
    rm -rf impremotes && mkdir impremotes && cd impremotes

    cat > DESCRIPTION <<-EOF
	Package: impremotes
	Version: 1.0.0
	Title: A Test Package
	Imports: crayon (>= 1.5.0), limma
	Remotes: r-lib/crayon@main, bioc::limma, bioc::biocpkg, bitbucket::user/repo
	EOF

    run rig proj import --dependencies
    [[ "$status" -eq 0 ]]
    [[ -f rproj.toml ]]
    grep -q 'git = "https://github.com/r-lib/crayon.git"' rproj.toml
    grep -q 'rev = "main"' rproj.toml
    # The version requirement from Imports is kept alongside the git source.
    grep -q 'version = ">= 1.5.0"' rproj.toml
    # A `bioc::` remote is the same as the plain package name: ignored,
    # without a warning, whether the package is a dependency or not.
    grep -q '^limma = "\*"$' rproj.toml
    ! grep -q 'repository = "bioc"' rproj.toml
    ! echo "$output" | grep -q "bioc::"
    ! grep -q 'biocpkg' rproj.toml
    # Unsupported remote type: warned about, not written as a git source, and
    # does not fail the import.
    echo "$output" | grep -q "bitbucket::user/repo"
    ! grep -q 'bitbucket' rproj.toml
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
    run rig proj init -r 4.1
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
    cmp s.R s.R.orig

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
    cmp s.R.lock s.R.lock.orig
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
    cmp s.R.lock s.R.lock.orig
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

@test "tool" {
    tmp="$BATS_TEST_TMPDIR"
    export RIG_TOOL_DIR="$tmp/tools" RIG_BINARY_DIR="$tmp/bin" RIG_CACHE_DIR="$tmp/cache"
    EXE=""

    # admin mode uses the same overrides
    run rig -q --admin tool dir
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "tools"

    # the available tools, in any mode
    run rig -q --admin tool list --available
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^bin:pandoc "
    run rig -q --user tool list --available --json
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q '"id": "bin:quarto"'

    # an old version, then the newest one
    run rig -q --user tool install --without-path bin:pandoc@3.7.0.2
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/pandoc$EXE" --version
    echo "$output" | head -1 | grep -q "pandoc 3.7.0.2"
    run rig -q --user tool install --without-path bin:pandoc@latest
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/pandoc$EXE" --version
    ! (echo "$output" | head -1 | grep -q "pandoc 3.7.0.2")
    run rig -q --user tool list
    [[ "$(echo "$output" | grep -c "^bin:pandoc")" -eq 1 ]]

    # back to the old version, from the cache, without the network
    run env HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 \
        rig -q --user tool install --without-path bin:pandoc@3.7.0.2
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/pandoc$EXE" --version
    echo "$output" | head -1 | grep -q "pandoc 3.7.0.2"

    # run another version, the installed one stays
    run rig -q --user tool run bin:pandoc@latest --version
    [[ "$status" -eq 0 ]]
    ! (echo "$output" | head -1 | grep -q "pandoc 3.7.0.2")
    run "$RIG_BINARY_DIR/pandoc$EXE" --version
    echo "$output" | head -1 | grep -q "pandoc 3.7.0.2"

    # the exit status of the command
    run rig -q --user tool run bin:pandoc --bad-flag
    [[ "$status" -ne 0 ]]

    # run a tool that is not installed, it stays not installed
    run rig -q --user tool run bin:air --version
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "air"
    run rig -q --user tool list
    ! (echo "$output" | grep -q "bin:air")

    # a version requirement is kept by upgrade
    run rig -q --user tool install --without-path 'bin:pandoc@~3.8'
    [[ "$status" -eq 0 ]]
    run rig -q --user tool upgrade --without-path bin:pandoc
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/pandoc$EXE" --version
    echo "$output" | head -1 | grep -q "pandoc 3[.]8"

    # the installed tools do not need the cache
    run rig -q --user cache clean --category tools
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/pandoc$EXE" --version
    [[ "$status" -eq 0 ]]

    # a file that rig did not install is not replaced, unless --force
    echo hello > "$RIG_BINARY_DIR/jarl$EXE"
    run rig -q --user tool install --without-path bin:jarl
    [[ "$status" -ne 0 ]]
    run rig -q --user tool install --without-path --force bin:jarl
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/jarl$EXE" --version
    [[ "$status" -eq 0 ]]

    # quarto
    run rig -q --user tool install --without-path bin:quarto
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/quarto$EXE" --version
    [[ "$status" -eq 0 ]]

    run rig -q --user tool uninstall --all
    [[ "$status" -eq 0 ]]
    [[ ! -e "$RIG_BINARY_DIR/pandoc$EXE" ]]
    [[ ! -e "$RIG_BINARY_DIR/quarto$EXE" ]]
    run rig -q --user tool list --json
    [[ "$output" = "[]" ]]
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
    [[ "$(stat -f %u "$target")" -eq 0 ]]

    # nothing in the user's cache belongs to root
    [[ -z "$(find "$RIG_CACHE_DIR" -user 0)" ]]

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
    [[ "$(stat -f %u "$target")" -eq 0 ]]
    [[ "$(stat -f %u "$RIG_TOOL_DIR/r/rtool/.rvenv/lib/rtool/DESCRIPTION")" -eq 0 ]]
    [[ -z "$(find "$RIG_CACHE_DIR" -user 0)" ]]
    # the staged copy is gone
    [[ -z "$(ls -A "$RIG_CACHE_DIR/tools/staging")" ]]
    # nothing points to the staging directory
    ! grep -rq "tools/staging" "$RIG_TOOL_DIR/r/rtool"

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
    [[ -z "$(ls -A "$RIG_CACHE_DIR/tools/staging")" ]]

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

@test "tool, R packages" {
    tmp="$BATS_TEST_TMPDIR"
    export RIG_TOOL_DIR="$tmp/tools" RIG_BINARY_DIR="$tmp/bin" RIG_CACHE_DIR="$tmp/cache"
    export RIG_DATA_DIR="$tmp/data"

    # rig tool needs user mode, and this file installs R in admin mode
    # only, so install a user-mode R into the test's own directories
    run rig -q --user add release --without-pak --without-path
    echo "$output"
    [[ "$status" -eq 0 ]]
    run rig -q --user default
    echo "$output"
    [[ "$status" -eq 0 ]]
    [[ -n "$output" ]]
    EXE=""
    pkg="$BATS_TEST_DIRNAME/fixtures/rtool"
    cp -R "$pkg" "$tmp/rtool"
    pkg="$tmp/rtool"

    # the package's command: hello.R (Rscript). notes.txt is not a command.
    run rig -q --user tool install --without-path --from "$pkg" hello
    echo "$output"
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/hello$EXE"
    echo "$output"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Hello, world!"
    echo "$output" | grep -q "^utils attached: TRUE"

    # a command the package does not have
    run rig -q --user tool install --without-path --from "$pkg" nope
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "no command .nope."

    # the project files of the current directory do not matter
    mkdir -p "$tmp/proj"
    cd "$tmp/proj"
    printf 'R_LIBS_USER=/broken\nR_LIBS=/broken\n' > .Renviron
    printf 'stop("this .Rprofile must not run")\n' > .Rprofile
    run "$RIG_BINARY_DIR/hello$EXE"
    echo "$output"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Hello, world!"
    echo "$output" | grep -q "^library: .*tools/r/rtool/.rvenv/lib"

    # --startup-files: R reads them as usual, so the .Rprofile runs
    run rig -q --user tool run --startup-files --from "$pkg" hello
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "this .Rprofile must not run"
    run rig -q --user tool install --without-path --startup-files --from "$pkg" hello
    echo "$output"
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/hello$EXE"
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "this .Rprofile must not run"
    run rig -q --user tool run --no-startup-files --from "$pkg" hello
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Hello, world!"
    run rig -q --user tool install --without-path --no-startup-files --from "$pkg" hello
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/hello$EXE"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Hello, world!"
    cd "$tmp"

    # list, with the R version
    run rig -q --user tool list
    echo "$output"
    echo "$output" | grep -q "^rtool  *1[.]0[.]0 .*hello"
    run rig -q --user tool list --json
    echo "$output" | grep -q '"r_version": '
    echo "$output" | grep -q '"backend": "r"'

    # installed already, upgrade has nothing to do
    run rig --user tool install --without-path --from "$pkg" hello
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "already installed"
    run rig --user tool upgrade --without-path rtool
    echo "$output"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "up to date"

    # run uses the installed tool, or a cached environment
    run rig -q --user tool run --from rtool hello
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Hello, world!"
    run rig -q --user tool run --isolated --from "$pkg" hello
    echo "$output"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^library: .*cache/tools/r/"
    run rig -q --user tool run rtool
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "has no command .rtool."

    # uninstall removes the links, case does not matter
    run rig -q --user tool uninstall RTOOL
    [[ "$status" -eq 0 ]]
    [[ ! -e "$RIG_BINARY_DIR/hello$EXE" ]]

    # a launcher of Rapp::install_pkg_cli_apps() is not replaced, unless --force
    mkdir -p "$RIG_BINARY_DIR"
    if [[ "$EXE" = ".exe" ]]; then
        rapp="$RIG_BINARY_DIR/hello.bat"
        printf '@echo off\r\n:: Generated by `Rapp::install_pkg_cli_apps(package = "rtool")`. Do not edit by hand.\r\n' > "$rapp"
    else
        rapp="$RIG_BINARY_DIR/hello"
        printf '#!/bin/sh\n# Generated by `Rapp::install_pkg_cli_apps(package = "rtool")`. Do not edit by hand.\n' > "$rapp"
    fi
    run rig -q --user tool install --without-path --from "$pkg" hello
    echo "$output"
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "Rapp::install_pkg_cli_apps()"
    run rig -q --user tool install --without-path --force --from "$pkg" hello
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/hello$EXE"
    echo "$output" | grep -q "^Hello, world!"
    if [[ "$EXE" = ".exe" ]]; then [[ ! -e "$rapp" ]]; fi

    # no version list for R packages
    run rig -q --user tool list --available-versions rapp
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q 'only works for `bin:` tools'

    run rig -q --user tool uninstall --all
    [[ "$status" -eq 0 ]]
    run rig -q --user tool list --json
    [[ "$output" = "[]" ]]
}
