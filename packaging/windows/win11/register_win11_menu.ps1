<#
.SYNOPSIS
  Register or unregister the Windows 11 top-level "Unzippy" File Explorer context menu
  using a sparse MSIX package (no paid code-signing certificate required).

.DESCRIPTION
  - If Windows Developer Mode is enabled, registers the loose AppxManifest.xml directly
    via Add-AppxPackage -Register -ExternalLocation (no cert, no UAC).
  - Otherwise, creates a local self-signed cert ("CN=Unzippy Local"), packs a sparse MSIX
    with MakeAppx.exe, signs it with SignTool.exe, trusts the cert in LocalMachine\TrustedPeople,
    and registers the sparse package.

.PARAMETER InstallDir
  Folder containing unzippy.exe, unzippy-gui.exe, unzippy_shell.dll, and win11\AppxManifest.xml.

.PARAMETER Uninstall
  Remove the sparse MSIX registration and any local self-signed Unzippy certificate.
#>
[CmdletBinding()]
param(
  [string]$InstallDir = (Split-Path -Parent $PSScriptRoot),
  [switch]$Uninstall
)

$ErrorActionPreference = "Stop"
$PkgName = "feffelicious.UnzippyShell"
$Publisher = "CN=Unzippy Local"

if ($Uninstall) {
  $existing = Get-AppxPackage -Name $PkgName -ErrorAction SilentlyContinue
  if ($existing) {
    Remove-AppxPackage -Package $existing.PackageFullName
    Write-Host "Removed $PkgName package."
  } else {
    Write-Host "$PkgName package is not installed."
  }
  $certs = Get-ChildItem Cert:\CurrentUser\My, Cert:\LocalMachine\TrustedPeople -ErrorAction SilentlyContinue |
    Where-Object { $_.Subject -eq $Publisher }
  foreach ($c in $certs) {
    Remove-Item -Path $c.PSPath -Force -ErrorAction SilentlyContinue
  }
  Write-Host "Windows 11 top-level menu unregistered."
  exit 0
}

$ManifestDir = $PSScriptRoot
$Manifest = Join-Path $ManifestDir "AppxManifest.xml"
$Dll = Join-Path $InstallDir "unzippy_shell.dll"
$Gui = Join-Path $InstallDir "unzippy-gui.exe"

if (-not (Test-Path $Manifest)) { throw "Missing AppxManifest.xml at $Manifest" }
if (-not (Test-Path $Dll)) { throw "Missing unzippy_shell.dll at $Dll" }
if (-not (Test-Path $Gui)) { throw "Missing unzippy-gui.exe at $Gui" }

$devKey = "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\AppModelUnlock"
$devMode = $false
if (Test-Path $devKey) {
  $val = (Get-ItemProperty -Path $devKey -Name AllowDevelopmentWithoutDevLicense -ErrorAction SilentlyContinue).AllowDevelopmentWithoutDevLicense
  $devMode = ($val -eq 1)
}

$existing = Get-AppxPackage -Name $PkgName -ErrorAction SilentlyContinue
if ($existing) {
  Remove-AppxPackage -Package $existing.PackageFullName
}

if ($devMode) {
  Write-Host "Developer Mode detected — registering loose sparse manifest (no certificate needed)..."
  Add-AppxPackage -Register $Manifest -ExternalLocation $InstallDir
  Write-Host "Done! Restart Explorer (or open a new window) to see Unzippy at the top level."
  exit 0
}

Write-Host "Developer Mode is off — creating local self-signed sparse MSIX package..."
function Find-SdkTool([string]$name) {
  $cmd = Get-Command $name -ErrorAction SilentlyContinue
  if ($cmd) { return $cmd.Source }
  $kits = Join-Path ${env:ProgramFiles(x86)} "Windows Kits\10\bin"
  if (Test-Path $kits) {
    $found = Get-ChildItem $kits -Directory -Filter "10.*" |
      Sort-Object Name -Descending |
      ForEach-Object { Join-Path $_.FullName "x64\$name" } |
      Where-Object { Test-Path $_ } |
      Select-Object -First 1
    if ($found) { return $found }
  }
  throw "Could not find $name. Enable Windows Developer Mode (Settings -> System -> For developers) for zero-tool registration, or install the Windows 10/11 SDK."
}

$makeappx = Find-SdkTool "makeappx.exe"
$signtool = Find-SdkTool "signtool.exe"

$msixPath = Join-Path $env:TEMP "UnzippyShell.msix"
$cerPath = Join-Path $env:TEMP "UnzippyLocal.cer"
if (Test-Path $msixPath) { Remove-Item $msixPath -Force }
if (Test-Path $cerPath) { Remove-Item $cerPath -Force }

& $makeappx pack /d $ManifestDir /p $msixPath /nv /o | Out-Host
if ($LASTEXITCODE -ne 0) { throw "makeappx.exe failed ($LASTEXITCODE)" }

$cert = Get-ChildItem Cert:\CurrentUser\My | Where-Object { $_.Subject -eq $Publisher } | Select-Object -First 1
if (-not $cert) {
  $cert = New-SelfSignedCertificate -Type Custom -Subject $Publisher -KeyUsage DigitalSignature `
    -FriendlyName "Unzippy Local Sparse MSIX" -CertStoreLocation "Cert:\CurrentUser\My" `
    -TextExtension @("2.5.29.37={text}1.3.6.1.5.5.7.3.3", "2.5.29.19={text}")
}

& $signtool sign /fd SHA256 /sha1 $cert.Thumbprint $msixPath | Out-Host
if ($LASTEXITCODE -ne 0) { throw "signtool.exe failed ($LASTEXITCODE)" }

Export-Certificate -Cert $cert -FilePath $cerPath | Out-Null
Write-Host "Installing local self-signed cert into LocalMachine\TrustedPeople (requires Admin prompt once)..."
Start-Process powershell -Verb RunAs -Wait -ArgumentList @(
  "-NoProfile", "-Command",
  "Import-Certificate -FilePath '$cerPath' -CertStoreLocation 'Cert:\LocalMachine\TrustedPeople' | Out-Null"
)

Add-AppxPackage -Path $msixPath -ExternalLocation $InstallDir
Remove-Item $msixPath, $cerPath -Force -ErrorAction SilentlyContinue
Write-Host "Done! Restart Explorer to see Unzippy at the top level of Windows 11 right-click menus."
