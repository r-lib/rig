<#
.SYNOPSIS
    rig user-mode installer for Windows.

.DESCRIPTION
    Installs the `rig` binary (and gsudo.exe, plus shell completions) into
    your user profile, with no administrator privileges required.
    See https://github.com/r-lib/rig for details.

.EXAMPLE
    irm https://r-lib.github.io/rig/install.ps1 | iex

.EXAMPLE
    # With options, download first then run:
    irm https://r-lib.github.io/rig/install.ps1 -OutFile install.ps1
    .\install.ps1 -Prefix "$env:USERPROFILE\.local" -NoModifyPath

.PARAMETER Prefix
    Install prefix. Default: $env:USERPROFILE\.local
    (or $env:RIG_PREFIX if set).

.PARAMETER Version
    Version to install, e.g. 0.10.0, or 'nightly' for the latest
    development build. Default: latest (or $env:RIG_VERSION if set).

.PARAMETER NoModifyPath
    Do not add the bin directory to the user PATH.
#>
[CmdletBinding()]
param(
    [string] $Prefix       = $(if ($env:RIG_PREFIX) { $env:RIG_PREFIX } else { "$env:USERPROFILE\.local" }),
    [string] $Version      = $(if ($env:RIG_VERSION) { $env:RIG_VERSION } else { "latest" }),
    [switch] $NoModifyPath
)

$ErrorActionPreference = "Stop"
$Repo = "r-lib/rig"

# --- Detect architecture ------------------------------------------------
# Existing rig Windows assets use `x86_64` and `arm64` arch tokens.
switch ($env:PROCESSOR_ARCHITECTURE) {
    "AMD64" { $arch = "x86_64" }
    "ARM64" { $arch = "arm64" }
    "x86"   { $arch = "x86_64" }   # 32-bit shell on 64-bit Windows
    default { throw "Unsupported architecture: $($env:PROCESSOR_ARCHITECTURE)" }
}

# --- Work out the release asset URL -------------------------------------
# The moving `latest` release serves `...-latest.*` assets under the
# `latest` tag; versioned releases serve `...-X.Y.Z.*` under the `vX.Y.Z` tag.
#
# The moving `nightly` release serves `...-nightly.*` assets under the
# `nightly` tag. While a new nightly build is being swapped in, `nightly`
# can briefly return 404 and the new build is under `nightly-staging`
# instead (see .github/workflows/nightly.yml). So we try `nightly`, then
# `nightly-staging`, then `nightly` once more, in case the swap finished
# between the first two tries.
if ($Version -eq "latest") {
    $tags = @("latest"); $vtoken = "latest"
} elseif ($Version -eq "nightly") {
    $tags = @("nightly", "nightly-staging", "nightly"); $vtoken = "nightly"
} else {
    $tags = @("v$Version"); $vtoken = $Version
}

$asset = "rig-windows-$arch-$vtoken.zip"

# --- Download and extract -----------------------------------------------

$tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("rig-install-" + [System.Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
    $zip = Join-Path $tmp "rig.zip"
    Write-Host "Downloading $asset ..."
    for ($i = 0; $i -lt $tags.Count; $i++) {
        $url = "https://github.com/$Repo/releases/download/$($tags[$i])/$asset"
        try {
            Invoke-WebRequest -Uri $url -OutFile $zip -UseBasicParsing
            break
        } catch {
            # Only the last try's error is reported.
            if ($i -eq $tags.Count - 1) { throw }
        }
    }

    Write-Host "Installing into $Prefix ..."
    New-Item -ItemType Directory -Force -Path $Prefix | Out-Null
    Expand-Archive -Path $zip -DestinationPath $Prefix -Force
}
finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}

$bindir = Join-Path $Prefix "bin"
if (-not (Test-Path (Join-Path $bindir "rig.exe"))) {
    throw "Installation failed: rig.exe not found in $bindir"
}

# --- Write an install receipt --------------------------------------------
#
# `rig self update` only replaces the binary for installs it can prove it
# fully owns, i.e. ones made by this script. It looks for this receipt, and
# refuses to touch a rig installed via the .exe installer, Chocolatey,
# WinGet, or Scoop instead.
$receiptDir = Join-Path $env:APPDATA "gaborcsardi\rig\data"
New-Item -ItemType Directory -Force -Path $receiptDir | Out-Null
$receipt = [ordered]@{
    receipt_version = 1
    install_method  = "script"
    rig_version     = $vtoken
    platform        = "windows"
    arch            = $arch
    bin_path        = (Join-Path $bindir "rig.exe")
    prefix          = $Prefix
    installed_at    = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ssZ")
}
# Write UTF-8 without a BOM: Windows PowerShell 5.1's `-Encoding UTF8`
# adds one, and older rig versions cannot parse a receipt that has it.
[System.IO.File]::WriteAllText(
    (Join-Path $receiptDir "install-receipt.json"),
    ($receipt | ConvertTo-Json),
    (New-Object System.Text.UTF8Encoding $false)
)

# --- Optionally add the bin directory to the user PATH ------------------

if (-not $NoModifyPath) {
    $userPath = [Environment]::GetEnvironmentVariable("Path", "User")
    $parts = @()
    if ($userPath) { $parts = $userPath -split ";" }
    if ($parts -notcontains $bindir) {
        $newPath = if ($userPath) { "$userPath;$bindir" } else { $bindir }
        [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
        # Also update the current session so `rig` works right away.
        $env:Path = "$env:Path;$bindir"
        Write-Host "Added $bindir to your user PATH."
        Write-Host "Open a new terminal for it to take effect in other sessions."
    }
}

# --- Report next steps --------------------------------------------------

Write-Host ""
Write-Host "rig has been installed to $bindir\rig.exe"
Write-Host ""
Write-Host "To use rig in user mode (no admin needed), run:"
Write-Host "    rig system user-mode"
Write-Host "    rig add release"
Write-Host ""
Write-Host "For PowerShell tab-completion, dot-source the completion script"
Write-Host "from your profile (`$PROFILE):"
Write-Host "    . `"$Prefix\share\rig\_rig.ps1`""
