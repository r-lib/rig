$ErrorActionPreference = 'Stop'; # stop on all errors
$toolsDir   = "$(Split-Path -parent $MyInvocation.MyCommand.Definition)"

$packageArgs = @{
  softwareName   = 'rig*'
  PackageName    = $env:ChocolateyPackageName
  FileType       = 'exe'
  SilentArgs     = '/VERYSILENT /SUPPRESSMSGBOXES'
  Url64bit       = 'https://github.com/r-lib/rig/releases/download/v0.12.0/rig-windows-0.12.0.exe'
  Checksum64     = 'bbeeb8d69b23a7861ef8f2905bde840f31da134497715f35af44053c63438428'
  ChecksumType64 = 'sha256'
}

Install-ChocolateyPackage @packageArgs
