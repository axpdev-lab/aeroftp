# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
#
# Build the AeroFTP MSIX package for the Microsoft Store from the SAME
# `tauri build` output the portable ZIP uses (no second compile). Run on
# Windows from the repo root, after the build-and-release job produced
# src-tauri/target/release:
#
#   .\scripts\build-msix.ps1 -BundleDir src-tauri/target/release -Version 4.2.7
#
# Output: src-tauri/target/release/bundle/AeroFTP-<X.Y.Z.0>-x64.msix
# (unsigned: the Store re-signs; CI uploads it as the msix-<version>
# workflow artifact and never attaches it to the GitHub Release).
#
# Phase-4 sideloading needs a test-signed copy; the pfx and its password are
# never committed and the password is never printed:
#
#   .\scripts\build-msix.ps1 -BundleDir ... -Version 4.2.7 -TestSign
#     -> creates a self-signed cert with subject == Publisher CN, signs, and
#        drops AeroFTP-test-sign.cer next to the msix (trust it in
#        TrustedPeople on the test station)
#   .\scripts\build-msix.ps1 ... -TestSign -TestSignPfx cert.pfx -TestSignPasswordEnv MSIX_PFX_PWD
#
# The Assets under src-tauri/msix/Assets are pre-generated from
# src-tauri/icons/icon.png and committed; pass -GenerateAssets on a machine
# with ImageMagick to regenerate any that are missing.
param(
  [Parameter(Mandatory = $true)] [string]$BundleDir,
  [Parameter(Mandatory = $true)] [string]$Version,
  [string]$RepoRoot = '',
  [string]$OutputDir = '',
  [switch]$TestSign,
  [string]$TestSignPfx = '',
  [string]$TestSignPasswordEnv = '',
  [switch]$GenerateAssets
)
$ErrorActionPreference = 'Stop'

$RepoRoot = if ($RepoRoot) { (Resolve-Path $RepoRoot).Path } else { Split-Path $PSScriptRoot -Parent }
$BundleDir = (Resolve-Path $BundleDir).Path
if (-not $OutputDir) { $OutputDir = Join-Path $BundleDir 'bundle' }

if ($Version -notmatch '^\d+\.\d+\.\d+$') {
  throw "Version must be X.Y.Z (got '$Version'); the Store revision '.0' is appended here"
}
$pkgVersion = "$Version.0"
$identityName = 'AxpdevLab.AeroFTP'
$publisher = 'CN=101E0981-0CA4-49D3-9879-EA38A732E602'
$minVersion = '10.0.17763.0'

# --- Windows SDK tools: newest installed kit, never a hardcoded version ---
function Find-SdkTool([string]$Tool) {
  $binRoot = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\bin'
  if (-not (Test-Path $binRoot)) { throw "Windows SDK not found under $binRoot" }
  $kit = Get-ChildItem $binRoot -Directory |
    Where-Object { $_.Name -match '^10\.0\.\d+\.\d+$' } |
    Sort-Object { [version]$_.Name } -Descending | Select-Object -First 1
  $tool = Join-Path $kit.FullName "x64\$Tool"
  if (-not (Test-Path $tool)) { throw "$Tool not found under $($kit.FullName)\x64" }
  return $tool
}
$makeappx = Find-SdkTool 'makeappx.exe'
$makepri  = Find-SdkTool 'makepri.exe'

# --- Stage exactly like the portable ZIP step in .github/workflows/build.yml ---
$stage = Join-Path $OutputDir 'msix-stage'
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
New-Item -ItemType Directory -Path $stage | Out-Null

foreach ($bin in @('AeroFTP.exe', 'aeroftp-cli.exe', 'aeroftp-dispatch.exe')) {
  $src = Join-Path $BundleDir $bin
  if (-not (Test-Path $src)) { throw "Missing $bin in $BundleDir (run tauri build first)" }
  Copy-Item $src (Join-Path $stage $bin)
}
# `aftp` short-name launcher: a copy of the dispatcher, exactly as NSIS does
# (installer/hooks.nsh); the dispatcher routes by argv[0].
Copy-Item (Join-Path $BundleDir 'aeroftp-dispatch.exe') (Join-Path $stage 'aftp.exe')
# Never staged: portable.marker, the portable README.txt, aeroftp-app.exe and
# seed_test_profiles (in-place updater / portable-only payloads).

Copy-Item (Join-Path $RepoRoot 'LICENSE') (Join-Path $stage 'LICENSE')
Copy-Item (Join-Path $RepoRoot 'THIRD-PARTY-NOTICES.md') (Join-Path $stage 'THIRD-PARTY-NOTICES.md')

# Tauri bundle resources (tauri.conf.json bundle.resources), preserving their
# path relative to src-tauri; '../X' entries land at the package root.
$tauriConf = Get-Content (Join-Path $RepoRoot 'src-tauri/tauri.conf.json') -Raw | ConvertFrom-Json
foreach ($res in $tauriConf.bundle.resources) {
  $rel = $res -replace '\\', '/'
  if ($rel.StartsWith('../')) { $destRel = $rel.Substring(3) } else { $destRel = $rel }
  $src = Join-Path $RepoRoot 'src-tauri' $rel
  if (-not (Test-Path $src)) { throw "Resource not found: $src" }
  $dest = Join-Path $stage $destRel
  New-Item -ItemType Directory -Path (Split-Path $dest -Parent) -Force | Out-Null
  Copy-Item $src $dest
}

# --- Store assets (committed under src-tauri/msix/Assets) ---
$assetsSrc = Join-Path $RepoRoot 'src-tauri/msix/Assets'
$requiredAssets = @(
  'StoreLogo.png', 'Square44x44Logo.png', 'Square150x150Logo.png',
  'Wide310x150Logo.png', 'Square310x310Logo.png', 'SplashScreen.png',
  'Square44x44Logo.scale-200.png', 'Square150x150Logo.scale-200.png',
  'Wide310x150Logo.scale-200.png', 'Square310x310Logo.scale-200.png',
  'SplashScreen.scale-200.png', 'StoreLogo.scale-200.png'
) + @('Square44x44Logo.targetsize-16.png', 'Square44x44Logo.targetsize-24.png',
     'Square44x44Logo.targetsize-32.png', 'Square44x44Logo.targetsize-48.png',
     'Square44x44Logo.targetsize-256.png')
$missing = @($requiredAssets | Where-Object { -not (Test-Path (Join-Path $assetsSrc $_)) })
if ($missing.Count -gt 0) {
  if (-not $GenerateAssets) {
    throw "Missing MSIX assets: $($missing -join ', '). Regenerate with -GenerateAssets (needs ImageMagick) and commit them."
  }
  $magick = Get-Command magick -ErrorAction SilentlyContinue
  if (-not $magick) { throw 'ImageMagick (magick) not found; generate src-tauri/msix/Assets once and commit it' }
  $icons = Join-Path $RepoRoot 'src-tauri/icons'
  New-Item -ItemType Directory -Path $assetsSrc -Force | Out-Null
  foreach ($f in @('Square44x44Logo.png','Square150x150Logo.png','Square310x310Logo.png','StoreLogo.png')) {
    Copy-Item (Join-Path $icons $f) (Join-Path $assetsSrc $f) -Force
  }
  & $magick (Join-Path $assetsSrc 'Square44x44Logo.png')   -resize 88x88   (Join-Path $assetsSrc 'Square44x44Logo.scale-200.png')
  & $magick (Join-Path $assetsSrc 'Square150x150Logo.png') -resize 300x300 (Join-Path $assetsSrc 'Square150x150Logo.scale-200.png')
  & $magick (Join-Path $assetsSrc 'Square310x310Logo.png') -resize 620x620 (Join-Path $assetsSrc 'Square310x310Logo.scale-200.png')
  & $magick (Join-Path $assetsSrc 'StoreLogo.png')         -resize 100x100 (Join-Path $assetsSrc 'StoreLogo.scale-200.png')
  foreach ($n in @(16, 24, 32, 48, 256)) {
    & $magick (Join-Path $icons 'icon.png') -resize "${n}x${n}" (Join-Path $assetsSrc "Square44x44Logo.targetsize-$n.png")
  }
  & $magick (Join-Path $icons 'icon.png') -resize 130x130 -background none -gravity center -extent 310x150  (Join-Path $assetsSrc 'Wide310x150Logo.png')
  & $magick (Join-Path $icons 'icon.png') -resize 260x260 -background none -gravity center -extent 620x300  (Join-Path $assetsSrc 'Wide310x150Logo.scale-200.png')
  & $magick (Join-Path $icons 'icon.png') -resize 240x240 -background none -gravity center -extent 620x300  (Join-Path $assetsSrc 'SplashScreen.png')
  & $magick (Join-Path $icons 'icon.png') -resize 480x480 -background none -gravity center -extent 1240x600 (Join-Path $assetsSrc 'SplashScreen.scale-200.png')
  New-Item -ItemType Directory -Path (Join-Path $assetsSrc 'mimetypes') -Force | Out-Null
  foreach ($png in Get-ChildItem (Join-Path $icons 'mimetypes') -Filter 'application-x-*-256.png') {
    Copy-Item $png.FullName (Join-Path $assetsSrc 'mimetypes' $png.Name) -Force
  }
  foreach ($a in $requiredAssets) {
    if (-not (Test-Path (Join-Path $assetsSrc $a))) { throw "Asset generation failed for $a" }
  }
}
New-Item -ItemType Directory -Path (Join-Path $stage 'Assets') -Force | Out-Null
Copy-Item (Join-Path $assetsSrc '*') -Destination (Join-Path $stage 'Assets') -Recurse -Force

# --- Render the manifest from the template + generated associations ---
$template = Get-Content (Join-Path $RepoRoot 'src-tauri/msix/AppxManifest.xml.in') -Raw
$associations = Get-Content (Join-Path $RepoRoot 'src-tauri/msix/associations-generated.xml') -Raw
$manifest = $template.Replace('{{VERSION}}', $pkgVersion).Replace('{{ASSOCIATIONS}}', $associations.TrimEnd("`r`n"))
if ($manifest -match '\{\{') { throw 'Unrendered placeholder left in the manifest' }
$manifestPath = Join-Path $stage 'AppxManifest.xml'
Set-Content -Path $manifestPath -Value $manifest -Encoding UTF8
[xml]$doc = Get-Content $manifestPath -Raw   # fails on malformed XML

# every manifest-referenced asset must exist in the stage
$logoRefs = @($doc.Package.Properties.Logo) +
  @($doc.Package.Applications.Application.VisualElements.Square150x150Logo,
    $doc.Package.Applications.Application.VisualElements.Square44x44Logo,
    $doc.Package.Applications.Application.VisualElements.DefaultTile.Wide310x150Logo,
    $doc.Package.Applications.Application.VisualElements.DefaultTile.Square310x310Logo,
    $doc.Package.Applications.Application.VisualElements.SplashScreen.Image) +
  @($doc.Package.Applications.Application.Extensions.Extension.FileTypeAssociation.Logo)
foreach ($ref in $logoRefs) {
  if (-not $ref) { continue }
  $p = Join-Path $stage ($ref -replace '\\', '/')
  if (-not (Test-Path $p)) { throw "Manifest references missing asset: $ref" }
}

# --- PRI (en-us default) then pack ---
$priConfig = Join-Path $env:RUNNER_TEMP 'msix-priconfig.xml'
if (-not (Test-Path $env:RUNNER_TEMP)) { New-Item -ItemType Directory -Path $env:RUNNER_TEMP | Out-Null }
if (Test-Path $priConfig) { Remove-Item -Force $priConfig }
& $makepri createconfig /o /cf $priConfig /pv 10.0.0 /dq en-us
if ($LASTEXITCODE -ne 0) { throw "makepri createconfig failed ($LASTEXITCODE)" }
& $makepri new /cf $priConfig /pr $stage /o
if ($LASTEXITCODE -ne 0) { throw "makepri new failed ($LASTEXITCODE)" }

$msix = Join-Path $OutputDir "AeroFTP-$pkgVersion-x64.msix"
if (Test-Path $msix) { Remove-Item -Force $msix }
& $makeappx pack /d $stage /p $msix /o
if ($LASTEXITCODE -ne 0 -or -not (Test-Path $msix)) { throw "makeappx pack failed ($LASTEXITCODE)" }

# --- Read the identity back from the produced package and fail on mismatch ---
$unpack = Join-Path $OutputDir 'msix-unpack'
if (Test-Path $unpack) { Remove-Item -Recurse -Force $unpack }
& $makeappx unpack /p $msix /d $unpack
if ($LASTEXITCODE -ne 0) { throw "makeappx unpack failed ($LASTEXITCODE)" }
[xml]$readBack = Get-Content (Join-Path $unpack 'AppxManifest.xml') -Raw
$id = $readBack.Package.Identity
$dep = $readBack.Package.Dependencies.TargetDeviceFamily
$checks = @(
  @('Identity/@Name',                  $id.Name,                  $identityName),
  @('Identity/@Publisher',             $id.Publisher,             $publisher),
  @('Identity/@Version',               $id.Version,               $pkgVersion),
  @('Identity/@ProcessorArchitecture', $id.ProcessorArchitecture, 'x64'),
  @('Dependencies/@MinVersion',        $dep.MinVersion,           $minVersion)
)
foreach ($c in $checks) {
  if ($c[1] -ne $c[2]) { throw "Manifest read-back mismatch on $($c[0]): got '$($c[1])', expected '$($c[2])'" }
  Write-Host "  $($c[0]) = $($c[1])"
}
foreach ($f in @('AeroFTP.exe','aeroftp-cli.exe','aftp.exe','AppxManifest.xml','LICENSE','THIRD-PARTY-NOTICES.md')) {
  if (-not (Test-Path (Join-Path $unpack $f))) { throw "Packaged msix is missing $f" }
}

# --- Optional test signing for phase-4 sideloading (never commit secrets) ---
if ($TestSign) {
  $signtool = Find-SdkTool 'signtool.exe'
  if ($TestSignPfx) {
    if (-not $TestSignPasswordEnv) { throw '-TestSignPasswordEnv is required with -TestSignPfx' }
    $pfx = (Resolve-Path $TestSignPfx).Path
    $pfxPwd = [Environment]::GetEnvironmentVariable($TestSignPasswordEnv, 'Process')
    if (-not $pfxPwd) { throw "Env var $TestSignPasswordEnv is empty" }
  } else {
    $cert = New-SelfSignedCertificate -Type CodeSigningCert -Subject $publisher `
      -CertStoreLocation Cert:\CurrentUser\My -KeyUsage DigitalSignature -KeyExportPolicy Exportable
    $pfxPwd = [System.Guid]::NewGuid().ToString('N')   # per-run, printed nowhere
    $pfx = Join-Path ([IO.Path]::GetTempPath()) "aeroftp-msix-test-$(New-Guid).pfx"
    $sec = ConvertTo-SecureString $pfxPwd -AsPlainText -Force
    Export-PfxCertificate -Cert $cert -FilePath $pfx -Password $sec | Out-Null
    Export-Certificate -Cert $cert -FilePath (Join-Path $OutputDir 'AeroFTP-test-sign.cer') | Out-Null
    Remove-Item "Cert:\CurrentUser\My\$($cert.Thumbprint)" -Force
  }
  & $signtool sign /fd SHA256 /td SHA256 /f $pfx /p $pfxPwd $msix
  if ($LASTEXITCODE -ne 0) { throw "signtool failed ($LASTEXITCODE)" }
  if (-not $TestSignPfx) { Remove-Item $pfx -Force -ErrorAction SilentlyContinue }
  Write-Host "Test-signed: $msix (sideload cert: $OutputDir\AeroFTP-test-sign.cer)"
}

$size = (Get-Item $msix).Length
Write-Host "MSIX built: $msix ($size bytes)"
Write-Host "Identity: $identityName, Version $pkgVersion, Publisher $publisher, MinVersion $minVersion"
