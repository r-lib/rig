#!/usr/bin/env bats

setup() {
    DIR="$( cd "$( dirname "$BATS_TEST_FILENAME" )" >/dev/null 2>&1 && pwd )"
    # make executables in src/ visible to PATH
    PATH="$DIR/../target/debug:$PATH"
}

teardown() {
    true
}

# Need to test for both path forms, one from within bash, the other
# from a PowerShell Windows Terminal.

@test "empty" {
    run rig ls
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    # no default initially
    if [[ ! -e "/mnt/c/Program Files/R/bin/RS.exe" &&
	  ! -e "C:/Program Files/R/bin/RS.exe" ]]; then
	run rig default
	echo "status = ${status}"
	echo "output = ${output}"
	[[ ! "$status" -eq 0 ]]
    fi
}

# We use 4.5.0 because currently 4.5.1 is already installed on the GHA
# VM, but without the rig goodies.

@test "add" {
    if ! rig ls | grep -q '^[* ] 4.5.0$'; then
	run rig add 4.5.0
	echo "status = ${status}"
	echo "output = ${output}"
	[[ "$status" -eq 0 ]]
	run rig ls
	echo "$output" | grep -q "^[* ] 4.5.0"
    fi
    run R-4.5.0.exe -q -s -e 'cat(as.character(getRversion()))'
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^4[.]5[.]0$"

    if ! rig ls | grep -q '^[* ] 4.4.3$'; then
	run rig add 4.4
	echo "status = ${status}"
	echo "output = ${output}"
	[[ "$status" -eq 0 ]]
	run rig ls
	echo "$output" | grep -q "^[* ] 4.4.3"
    fi
    run R-4.4.3.exe -q -s -e 'cat(as.character(getRversion()))'
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^4[.]4[.]3$"

    devel=$(rig resolve devel | cut -f1 -d" ")
    if ! rig ls | grep -q '^[* ] devel$'; then
	run rig add devel
	echo "status = ${status}"
	echo "output = ${output}"
	[[ "$status" -eq 0 ]]
	run rig ls
	echo "$output" | grep -q "^[* ] devel"
    fi
    run R-devel.exe -q -s -e 'cat(as.character(getRversion()))'
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^$devel$"
}

@test "add with arch suffix" {
    run rig resolve 4.4-x86_64
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "win[.]exe"
    # the suffix overrides --arch
    run rig resolve --arch x86_64 4.4-arm64
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "aarch64[.]exe"

    if ! rig resolve 4.4 | grep -q "aarch64[.]exe"; then
	skip "needs an arm64 machine"
    fi
    run rig add --without-pak 4.4.2 4.4.2-x86_64
    [[ "$status" -eq 0 ]]
    run rig ls
    echo "$output" | grep -q "^[* ] 4.4.2 "
    echo "$output" | grep -q "^[* ] 4.4.2-x86_64"
    run rig rm 4.4.2 4.4.2-x86_64
    [[ "$status" -eq 0 ]]
}

@test "default" {
    # no default initially
    if [[ ! -e "/mnt/c/Program Files/R/bin/RS.exe" &&
	  ! -e "C:/Program Files/R/bin/RS.exe" ]]; then
	run rig default
	echo "status = ${status}"
	echo "output = ${output}"
	[[ ! "$status" -eq 0 ]]
    fi
    run rig default 4.5.0
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    run rig -q default
    [[ "$output" = "4.5.0" ]]
    run rig default 1.0
    echo "status = ${status}"
    echo "output = ${output}"
    [[ ! "$status" -eq 0 ]]
    echo $output | grep -q "is not installed"
}

@test "system dirs" {
    run rig -q system dirs
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Mode  *admin$"
    echo "$output" | grep -q "^Architecture  *\(x86_64\|aarch64\)$"
    echo "$output" | grep -q "^R root  *C:.Program Files.R"
    echo "$output" | grep -q "^Rtools root  *C:"
    echo "$output" | grep -q "^Binary dir  *C:.Program Files.R.bin$"
    echo "$output" | grep -q "^Download dir  *.*.rig$"

    run rig -q system dirs --json
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q '"rtools_root"'
    echo "$output" | grep -q '"arch"'
}

@test "system dirs, single directory" {
    run rig -q system dirs --r
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^C:.Program Files.R"

    # the admin mode R root is architecture dependent on Windows
    run rig -q system dirs --r --arch x86_64
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    run rig -q system dirs --r --arch arm64
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    [[ "$output" = "$(rig -q system dirs --r --arch aarch64)" ]]

    # Rtools keeps its historical C:\Rtools<version> location in admin mode
    run rig -q system dirs --rtools
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^C:.$"

    run rig -q system dirs --binary
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^C:.Program Files.R.bin$"

    run env RIG_MODE=user rig -q system dirs --rtools
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "rig.data.rtools$"

    # the data directory holds the R and Rtools installations in user mode
    run rig -q system dirs --data
    echo "output = ${output}"
    [[ "$output" = "(none in admin mode)" ]]
    run env RIG_MODE=user rig -q system dirs --data
    echo "output = ${output}"
    echo "$output" | grep -q "rig.data$"
    run env RIG_MODE=user RIG_DATA_DIR=C:\\rig-data rig -q system dirs --r
    echo "output = ${output}"
    [[ "$output" = "C:\\rig-data\\r" ]]
    run env RIG_MODE=user RIG_DATA_DIR=C:\\rig-data rig -q system dirs --rtools
    echo "output = ${output}"
    [[ "$output" = "C:\\rig-data\\rtools" ]]

    # %TEMP% is already per user, so the download dir is not decorated here
    run rig -q system dirs --download
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q ".rig$"

    run env RIG_DOWNLOAD_DIR=C:\\rig-dl rig -q system dirs --download
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "rig-dl$"

    # hidden no-op off Linux
    run rig -q system dirs --fonts
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    [[ -z "$output" ]]

    # the selectors are mutually exclusive and cannot be combined with --json
    run rig -q system dirs --r --binary
    echo "status = ${status}"
    echo "output = ${output}"
    [[ ! "$status" -eq 0 ]]
    run rig -q system dirs --r --json
    echo "status = ${status}"
    echo "output = ${output}"
    [[ ! "$status" -eq 0 ]]
}

@test "list" {
    run rig list
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^[*] 4.5.0"
    run rig ls
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^  4.4.3"
}

@test "add --json" {
    # Already installed, so nothing is installed, only reported.
    run bash -c "rig add --json 4.5.0 2>/dev/null"
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q '"name": "4.5.0"'
    echo "$output" | grep -q '"version": "4.5.0"'
    echo "$output" | grep -q '"default": true\(,\|$\)'
    echo "$output" | grep -q '"new-install": false\(,\|$\)'
}

@test "resolve" {
    run rig resolve devel
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo $output | grep -q "[0-9][.][0-9][.][0-9] https://"
    run rig resolve release
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo $output | grep -q "[0-9][.][0-9][.][0-9] https://"
    run rig resolve oldrel
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo $output | grep -q "[0-9][.][0-9][.][0-9] https://"
    run rig resolve oldrel/1
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo $output | grep -q "[0-9][.][0-9][.][0-9] https://"
    run rig resolve 4.5.0
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo $output | grep -q "4[.]5[.]0 https://"
    run rig resolve 4.4
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo $output | grep -q "4[.]4[.]3 https://"
}

@test "rm" {
    if ! rig ls | grep -q '^[* ] 4.4.2$'; then
        run rig add 4.4.2
	echo "status = ${status}"
	echo "output = ${output}"
        [[ "$status" -eq 0 ]]
        run rig ls
        echo "$output" | grep -q "^[* ] 4[.]4[.]2"
    fi
    run rig rm 4.4.2
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    run rig list
    echo $output | grep -vq "^[* ] 4.4.2"
}

# The quoting is very tricky here. We avoid double quotes because they
# change the Windows parsing rules.

# For the output we take the last line, in case there are warnings at
# startup. (This does happen in bash for R 4.1.1.)

@test "rtools add --json" {
    # Only if x86_64 Rtools 4.5 is already there (e.g. on the GHA runner),
    # so nothing is installed, only reported. `-a x86_64` because on arm64
    # machines the native Rtools is a different one, in C:\rtools45-aarch64.
    if [[ ! -d /c/rtools45 ]]; then
        skip "Rtools 4.5 (x86_64) is not installed"
    fi
    run bash -c "rig rtools add 45 -a x86_64 --json 2>/dev/null"
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q '"name": "45"'
    echo "$output" | grep -q '"version": "4.5"'
    echo "$output" | grep -q '"arch": "x86_64"'
    echo "$output" | grep -q '"new-install": false\(,\|$\)'
}

@test "system create-lib" {
    # Must already exist
    run R-4.5.0.exe -q -s -e suppressWarnings\(file.exists\(Sys.getenv\(\'R_LIBS_USER\'\)\)\)
    echo "status = ${status}"
    echo "output = ${output}"
    [[ $status -eq 0 ]]
    [[ "${lines[-1]}" = "[1] TRUE" ]]
    run R-devel.exe -q -s -e file.exists\(Sys.getenv\(\'R_LIBS_USER\'\)\)
    echo "status = ${status}"
    echo "output = ${output}"
    [[ $status -eq 0 ]]
    [[ "${lines[-1]}" = "[1] TRUE" ]]
    run R-4.4.3.exe -q -s -e file.exists\(Sys.getenv\(\'R_LIBS_USER\'\)\)
    echo "status = ${status}"
    echo "output = ${output}"
    [[ $status -eq 0 ]]
    [[ "${lines[-1]}" = "[1] TRUE" ]]
    run rig system create-lib
    echo "status = ${status}"
    echo "output = ${output}"
    [[ $status -eq 0 ]]
}

@test "system add-pak" {
    run rig default 4.5.0
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    run rig system add-pak
    echo $output | grep -qE "(Installing|Updating) pak for R 4.5.0"
    run R-4.5.0.exe -q -s -e 'pak::lib_status()'
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
}

@test "system clean-registry" {
    run rig system clean-registry
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
}

# This is tested implicitly

@test "system make-links" {
    true
}

@test "proj init" {
    cd "$BATS_TEST_TMPDIR"
    rm -rf myproj && mkdir myproj && cd myproj

    # No R needs to be installed for the requested version, `rig proj init`
    # does not touch an R installation.
    run rig proj init -r 4.5.0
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
    run R-4.5.0.exe -q -s -e 'cat(.libPaths()[1], Sys.getenv("R_LIBS_USER"))'
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "Project is not synced"
    [[ "$output" != *".rvenv"* ]]

    # Once the library exists, the shim resolves it and puts it first. The
    # rest of activation lives in `onload.R`, normally written by `rig proj
    # sync`; copy it in here to simulate a synced project without a full sync.
    mkdir -p .rvenv/lib
    cp "$DIR/../src/data/rvenv/onload.R" .rvenv/onload.R
    run R-4.5.0.exe -q -s -e 'cat(.libPaths()[1])'
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "myproj.[.]rvenv.lib"

    # A library built for another R minor version is not attached: only a
    # warning, and the library path stays as it was.
    echo "r-minor = 0.0" > .rvenv/rvenv.cfg
    run R-4.5.0.exe -q -s -e 'cat(.libPaths()[1], Sys.getenv("RVENV"))'
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "Project needs R 0.0"
    [[ "$output" != *".rvenv"* ]]
    rm .rvenv/rvenv.cfg
    rm .rvenv/onload.R
    rmdir .rvenv/lib

    # Refuses to overwrite, and says what is in the way
    run rig proj init -r 4.5.0
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "rproj.toml"
    echo "$output" | grep -q -- "--force"

    # --force keeps the user's own ignore rules and environment variables,
    # rig only manages its block
    echo "*.log" >> .gitignore
    echo "MY_PROJECT_VAR=1" >> .Renviron
    run rig proj init -r 4.5.0 --force
    [[ "$status" -eq 0 ]]
    grep -q '^[*].log$' .gitignore
    [[ "$(grep -c '^# rig rvenv start$' .gitignore)" -eq 1 ]]
    grep -q '^MY_PROJECT_VAR=1$' .Renviron
    [[ "$(grep -c '^# rig rvenv start$' .Renviron)" -eq 1 ]]
}

@test "proj add" {
    cd "$BATS_TEST_TMPDIR"
    rm -rf addproj && mkdir addproj && cd addproj
    run rig proj init -r 4.5.0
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

@test "tool" {
    tmp="$BATS_TEST_TMPDIR"
    export RIG_TOOL_DIR="$tmp/tools" RIG_BINARY_DIR="$tmp/bin" RIG_CACHE_DIR="$tmp/cache"
    EXE=".exe"

    # admin mode uses the same overrides
    run rig -q --admin tool dir
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "tools"

    # the available tools, in any mode
    run rig -q --admin tool list --available
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^bin:pandoc "
    run rig -q --user tool list --available --json
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q '"id": "bin:quarto"'

    # an old version, then the newest one
    run rig -q --user tool install --without-path bin:pandoc@3.7.0.2
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/pandoc$EXE" --version
    echo "status = ${status}"
    echo "output = ${output}"
    echo "$output" | head -1 | grep -qE "pandoc(\.exe)? 3.7.0.2"
    run rig -q --user tool install --without-path bin:pandoc@latest
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/pandoc$EXE" --version
    echo "status = ${status}"
    echo "output = ${output}"
    ! (echo "$output" | head -1 | grep -qE "pandoc(\.exe)? 3.7.0.2")
    run rig -q --user tool list
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$(echo "$output" | grep -c "^bin:pandoc")" -eq 1 ]]

    # back to the old version, from the cache, without the network
    run env HTTPS_PROXY=http://127.0.0.1:9 https_proxy=http://127.0.0.1:9 \
        rig -q --user tool install --without-path bin:pandoc@3.7.0.2
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/pandoc$EXE" --version
    echo "status = ${status}"
    echo "output = ${output}"
    echo "$output" | head -1 | grep -qE "pandoc(\.exe)? 3.7.0.2"

    # run another version, the installed one stays
    run rig -q --user tool run bin:pandoc@latest --version
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    ! (echo "$output" | head -1 | grep -qE "pandoc(\.exe)? 3.7.0.2")
    run "$RIG_BINARY_DIR/pandoc$EXE" --version
    echo "status = ${status}"
    echo "output = ${output}"
    echo "$output" | head -1 | grep -qE "pandoc(\.exe)? 3.7.0.2"

    # the exit status of the command
    run rig -q --user tool run bin:pandoc --bad-flag
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -ne 0 ]]

    # run a tool that is not installed, it stays not installed
    run rig -q --user tool run bin:air --version
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "air"
    run rig -q --user tool list
    echo "status = ${status}"
    echo "output = ${output}"
    ! (echo "$output" | grep -q "bin:air")

    # a version requirement is kept by upgrade
    run rig -q --user tool install --without-path 'bin:pandoc@~3.8'
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    run rig -q --user tool upgrade --without-path bin:pandoc
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/pandoc$EXE" --version
    echo "status = ${status}"
    echo "output = ${output}"
    echo "$output" | head -1 | grep -qE "pandoc(\.exe)? 3[.]8"

    # the installed tools do not need the cache
    run rig -q --user cache clean --category tools
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/pandoc$EXE" --version
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]

    # a file that rig did not install is not replaced, unless --force
    echo hello > "$RIG_BINARY_DIR/jarl$EXE"
    run rig -q --user tool install --without-path bin:jarl
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -ne 0 ]]
    run rig -q --user tool install --without-path --force bin:jarl
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/jarl$EXE" --version
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]

    # quarto
    run rig -q --user tool install --without-path bin:quarto
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/quarto$EXE" --version
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]

    run rig -q --user tool uninstall --all
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    [[ ! -e "$RIG_BINARY_DIR/pandoc$EXE" ]]
    [[ ! -e "$RIG_BINARY_DIR/quarto$EXE" ]]
    run rig -q --user tool list --json
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$output" = "[]" ]]
}

@test "tool, R packages" {
    tmp="$BATS_TEST_TMPDIR"
    export RIG_TOOL_DIR="$tmp/tools" RIG_BINARY_DIR="$tmp/bin" RIG_CACHE_DIR="$tmp/cache"
    export RIG_DATA_DIR="$tmp/data"

    # rig tool needs user mode, and this file installs R in admin mode
    # only, so install a user-mode R into the test's own directories
    run rig -q --user add release --without-pak --without-path
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    run rig -q --user default
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    [[ -n "$output" ]]
    EXE=".exe"
    pkg="$BATS_TEST_DIRNAME/fixtures/rtool"
    cp -R "$pkg" "$tmp/rtool"
    pkg="$tmp/rtool"

    # the package's command: hello.R (Rscript). notes.txt is not a command.
    run rig -q --user tool install --without-path --from "$pkg" hello
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/hello$EXE"
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Hello, world!"
    echo "$output" | grep -q "^utils attached: TRUE"

    # a command the package does not have
    run rig -q --user tool install --without-path --from "$pkg" nope
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "no command .nope."

    # the project files of the current directory do not matter
    mkdir -p "$tmp/proj"
    cd "$tmp/proj"
    printf 'R_LIBS_USER=/broken\nR_LIBS=/broken\n' > .Renviron
    printf 'stop("this .Rprofile must not run")\n' > .Rprofile
    run "$RIG_BINARY_DIR/hello$EXE"
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Hello, world!"
    echo "$output" | grep -q "^library: .*tools/r/rtool/.rvenv/lib"

    # --startup-files: R reads them as usual, so the .Rprofile runs
    run rig -q --user tool run --startup-files --from "$pkg" hello
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "this .Rprofile must not run"
    run rig -q --user tool install --without-path --startup-files --from "$pkg" hello
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/hello$EXE"
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "this .Rprofile must not run"
    run rig -q --user tool run --no-startup-files --from "$pkg" hello
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Hello, world!"
    run rig -q --user tool install --without-path --no-startup-files --from "$pkg" hello
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/hello$EXE"
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Hello, world!"
    cd "$tmp"

    # list, with the R version
    run rig -q --user tool list
    echo "status = ${status}"
    echo "output = ${output}"
    echo "$output" | grep -q "^rtool  *1[.]0[.]0 .*hello"
    run rig -q --user tool list --json
    echo "status = ${status}"
    echo "output = ${output}"
    echo "$output" | grep -q '"r_version": '
    echo "$output" | grep -q '"backend": "r"'

    # installed already, upgrade has nothing to do
    run rig --user tool install --without-path --from "$pkg" hello
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "already installed"
    run rig --user tool upgrade --without-path rtool
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "up to date"

    # run uses the installed tool, or a cached environment
    run rig -q --user tool run --from rtool hello
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Hello, world!"
    run rig -q --user tool run --isolated --from "$pkg" hello
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^library: .*cache/tools/r/"
    run rig -q --user tool run rtool
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "has no command .rtool."

    # uninstall removes the links, case does not matter
    run rig -q --user tool uninstall RTOOL
    echo "status = ${status}"
    echo "output = ${output}"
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
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "Rapp::install_pkg_cli_apps()"
    run rig -q --user tool install --without-path --force --from "$pkg" hello
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/hello$EXE"
    echo "status = ${status}"
    echo "output = ${output}"
    echo "$output" | grep -q "^Hello, world!"
    if [[ "$EXE" = ".exe" ]]; then [[ ! -e "$rapp" ]]; fi

    # no version list for R packages
    run rig -q --user tool list --available-versions rapp
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q 'only works for `bin:` tools'

    run rig -q --user tool uninstall --all
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$status" -eq 0 ]]
    run rig -q --user tool list --json
    echo "status = ${status}"
    echo "output = ${output}"
    [[ "$output" = "[]" ]]
}
