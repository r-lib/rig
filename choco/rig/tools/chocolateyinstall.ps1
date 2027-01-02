$ErrorActionPreference = 'Stop'; # stop on all errors
$toolsDir   = "$(Split-Path -parent $MyInvocation.MyCommand.Definition)"

$packageArgs = @{
  softwareName   = 'rig*'
  PackageName    = $env:ChocolateyPackageName
  FileType       = 'exe'
  SilentArgs     = '/VERYSILENT /SUPPRESSMSGBOXES'
  Url64bit       = 'https://github.com/r-lib/rig/releases/download/v0.12.1/rig-windows-0.12.1.exe'
  Checksum64     = '13f973d08329188c4cd1715d78852227453f76fc7adba9d5aeee6b64c34c48eb'
  ChecksumType64 = 'sha256'
}

Install-ChocolateyPackage @packageArgs
