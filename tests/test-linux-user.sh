#!/usr/bin/env bats

# User-mode tests for Linux. They run as a regular (non-root) user, with
# RIG_MODE=user, on stock distro containers. See test-linux-user-docker.sh.

setup() {
    R_ROOT="$HOME/.local/share/rig/r"
    BIN_DIR="$HOME/.local/bin"
}

# The portable R build rig must pick for this system's glibc.
expected_platform() {
    local glibc
    glibc=$(getconf GNU_LIBC_VERSION 2>/dev/null | cut -d" " -f2)
    if [[ -z "$glibc" ]]; then
        glibc=$(ldd --version | head -1 | grep -oE "[0-9]+[.][0-9]+$")
    fi
    if [[ "$(printf '%s\n2.34\n' "$glibc" | sort -V | head -1)" = "2.34" ]]; then
        echo "linux-manylinux-2.34"
    else
        echo "linux-manylinux-2.28"
    fi
}

@test "runs as a regular user" {
    [[ "$(id -u)" -ne 0 ]]
    if command -v sudo >/dev/null 2>&1; then
        run sudo -n true
        [[ ! "$status" -eq 0 ]]
    fi
}

@test "empty" {
    run rig ls
    [[ "$status" -eq 0 ]]
}

@test "system dirs" {
    run rig -q system dirs --r
    [[ "$status" -eq 0 ]]
    [[ "$output" = "$R_ROOT" ]]
    run rig -q system dirs --binary
    [[ "$status" -eq 0 ]]
    [[ "$output" = "$BIN_DIR" ]]
}

@test "--user works without RIG_MODE" {
    run env -u RIG_MODE rig -q --user system dirs --r
    [[ "$status" -eq 0 ]]
    [[ "$output" = "$R_ROOT" ]]
}

@test "add" {
    release=$(rig resolve release | cut -f1 -d" ")
    if ! rig ls | grep -Eq "^[* ] $release( |\$)"; then
        run rig add release
        echo "$output"
        [[ "$status" -eq 0 ]]
    fi
    run rig ls
    echo "$output" | grep -Eq "^[* ] $release( |\$)"
    [[ -d "$R_ROOT/$release" ]]
    run "R-$release" -q -s -e 'cat(as.character(getRversion()))'
    [[ "$status" -eq 0 ]]
    [[ "$output" = "$release" ]]

    oldrel=$(rig resolve oldrel | cut -f1 -d" ")
    if ! rig ls | grep -Eq "^[* ] $oldrel( |\$)"; then
        run rig add oldrel --without-pak
        echo "$output"
        [[ "$status" -eq 0 ]]
    fi
    run rig ls
    echo "$output" | grep -Eq "^[* ] $oldrel( |\$)"
    run "R-$oldrel" -q -s -e 'cat(as.character(getRversion()))'
    [[ "$status" -eq 0 ]]
    [[ "$output" = "$oldrel" ]]
}

@test "the portable build matches the system glibc" {
    release=$(rig resolve release | cut -f1 -d" ")
    expected=$(expected_platform)
    echo "expected: $expected"
    cat "$R_ROOT/$release/metadata.json"
    grep -q "\"platform\": \"$expected\"" "$R_ROOT/$release/metadata.json"
}

@test "nothing is installed outside of the home directory" {
    [[ ! -e /opt/R ]]
    [[ ! -e /usr/local/bin/R ]]
    [[ ! -e /usr/local/bin/Rscript ]]
    run bash -c 'ls /usr/local/bin/R-* 2>/dev/null'
    [[ -z "$output" ]]
}

@test "default" {
    release=$(rig resolve release | cut -f1 -d" ")
    run rig default "$release"
    [[ "$status" -eq 0 ]]
    run rig -q default
    [[ "$status" -eq 0 ]]
    [[ "$output" = "$release" ]]
    run rig list
    echo "$output" | grep -Eq "^[*] $release( |\$)"

    [[ "$(command -v R)" = "$BIN_DIR/R" ]]
    [[ "$(command -v Rscript)" = "$BIN_DIR/Rscript" ]]
    run Rscript -e 'cat(R.home())'
    [[ "$status" -eq 0 ]]
    [[ "$output" == "$R_ROOT/$release"* ]]

    run rig default 1.0
    [[ ! "$status" -eq 0 ]]
    echo "$output" | grep -q "is not installed"
}

@test "user library is in the home directory" {
    run Rscript -e 'cat(.libPaths()[1])'
    [[ "$status" -eq 0 ]]
    [[ "$output" == "$HOME"/* ]]
}

@test "https downloads work" {
    run Rscript -e 'x <- readLines("https://cloud.r-project.org/src/contrib/PACKAGES", n = 1); cat(x)'
    echo "$output"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Package:"
}

@test "install a package" {
    # Some minimal images (e.g. OpenSUSE) do not have tar, use R's own.
    if [[ ! -x /usr/bin/tar ]]; then export TAR=internal; fi
    run Rscript -e 'install.packages("R6", repos = "https://cloud.r-project.org"); library(R6)'
    echo "$output"
    [[ "$status" -eq 0 ]]
}

@test "pak works" {
    run Rscript -e 'library(pak); cat(as.character(packageVersion("pak")))'
    echo "$output"
    [[ "$status" -eq 0 ]]

    # This runs in the pak subprocess, and downloads from the repositories.
    run Rscript -e 'st <- pak::repo_status(); print(st[, c("name", "url", "ok")]); stopifnot(all(st$ok[st$name == "CRAN"]))'
    echo "$output"
    [[ "$status" -eq 0 ]]
}

@test "render text with the cairo device" {
    for opt in "" --vanilla; do
        run Rscript $opt -e 'f <- tempfile(fileext = ".png"); png(f); plot(1); text(1, 1, "hello"); dev.off(); stopifnot(file.info(f)$size > 1000)'
        echo "$output"
        [[ "$status" -eq 0 ]]
    done
}

@test "rm" {
    oldrel=$(rig resolve oldrel | cut -f1 -d" ")
    run rig rm "$oldrel"
    echo "$output"
    [[ "$status" -eq 0 ]]
    run rig ls
    if echo "$output" | grep -Eq "^[* ] $oldrel( |\$)"; then false; fi
    [[ ! -e "$R_ROOT/$oldrel" ]]
    [[ ! -e "$BIN_DIR/R-$oldrel" ]]
}

@test "tool" {
    tmp="$BATS_TEST_TMPDIR"
    export RIG_TOOL_DIR="$tmp/tools" RIG_BINARY_DIR="$tmp/bin" RIG_CACHE_DIR="$tmp/cache"
    EXE=""

    # admin mode is not supported yet
    run rig -q --admin tool list
    [[ "$status" -ne 0 ]]
    echo "$output" | grep -q "user mode"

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

@test "tool, R packages" {
    tmp="$BATS_TEST_TMPDIR"
    export RIG_TOOL_DIR="$tmp/tools" RIG_BINARY_DIR="$tmp/bin" RIG_CACHE_DIR="$tmp/cache"
    EXE=""
    pkg="$BATS_TEST_DIRNAME/fixtures/rtool"
    cp -R "$pkg" "$tmp/rtool"
    pkg="$tmp/rtool"

    # the package's commands: hello.R (Rscript) and greet.R (Rapp, called
    # greet-me in its front matter). notes.txt is not a command.
    run rig -q --user tool install --without-path --from "$pkg" hello
    echo "$output"
    [[ "$status" -eq 0 ]]
    run "$RIG_BINARY_DIR/hello$EXE"
    echo "$output"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Hello, world!"
    echo "$output" | grep -q "^utils attached: TRUE"
    run "$RIG_BINARY_DIR/greet-me$EXE" --who rig
    echo "$output"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Hello, rig!"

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
    run "$RIG_BINARY_DIR/greet-me$EXE"
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Hello, world!"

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
    echo "$output" | grep -q "^rtool v1.0.0 (R "
    echo "$output" | grep -q "^- greet-me"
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
    run rig -q --user tool run --from rtool greet-me --who run
    [[ "$status" -eq 0 ]]
    echo "$output" | grep -q "^Hello, run!"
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
    [[ ! -e "$RIG_BINARY_DIR/greet-me$EXE" ]]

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
