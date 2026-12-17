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
# Phase 4 sideloading signs a COPY of an existing msix, on W0/W2, without the
# CI target/release tree:
#
#   .\scripts\build-msix.ps1 -SignOnly .\AeroFTP-4.2.7.0-x64.msix -TestSign
#     -> creates a self-signed cert with subject == Publisher CN, signs by
#        thumbprint from the cert store (no PFX export), and drops
#        AeroFTP-test-sign.cer next to the msix; trust that cer in
#        TrustedPeople on the test station before Add-AppxPackage
#   .\scripts\build-msix.ps1 -SignOnly ... -TestSign -TestSignPfx cert.pfx -TestSignPasswordEnv MSIX_PFX_PWD
#
# The pfx and its password are never committed and the password is never
# printed. The Partner Center upload always uses the UNSIGNED CI artifact.
#
# The Assets under src-tauri/msix/Assets are pre-generated from
# src-tauri/icons/icon.png and committed; pass -GenerateAssets on a machine
# with ImageMagick to regenerate any that are missing.
#
# Not proven on Linux: the makeappx/makepri/signtool invocations themselves are
# only exercised by the Windows CI leg (or on W0/W2); this script's staging,
# manifest rendering and read-back checks are covered by the vitest suite.
param(
  [string]$BundleDir = '',
  [string]$Version = '',
  [string]$RepoRoot = '',
  [string]$OutputDir = '',
  [string]$SignOnly = '',
  [switch]$TestSign,
  [string]$TestSignPfx = '',
  [string]$TestSignPasswordEnv = '',
  [switch]$GenerateAssets
)
$ErrorActionPreference = 'Stop'

$RepoRoot = if ($RepoRoot) { (Resolve-Path $RepoRoot).Path } else { Split-Path $PSScriptRoot -Parent }
$identityName = 'AxpdevLab.AeroFTP'
$publisher = 'CN=101E0981-0CA4-49D3-9879-EA38A732E602'
# 1903: the first build that honors desktop6:FileSystemWriteVirtualization,
# without which user data would live in the package and die on uninstall.
$minVersion = '10.0.18362.0'

# Unique per-run temp dir, valid both inside Actions (RUNNER_TEMP) and on a
# plain Windows station (GetTempPath). Cleaned in finally, together with the
# stage, the unpack dir and any ephemeral pfx/cert.
$tmpRoot = if ($env:RUNNER_TEMP) { $env:RUNNER_TEMP } else { [IO.Path]::GetTempPath() }
$runTemp = Join-Path $tmpRoot ("aeroftp-msix-" + [System.Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $runTemp | Out-Null
$stage = $null
$unpack = $null
$ephemeralCert = $null
$ephemeralCerts = @()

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

# ImageMagick exits non-zero on failure without throwing (unless
# $PSNativeCommandUseErrorActionPreference is set), so every call goes
# through here and checks $LASTEXITCODE explicitly.
function Invoke-Magick([string]$Magick, [string[]]$MagickArgs) {
  & $Magick @MagickArgs
  if ($LASTEXITCODE -ne 0) { throw "magick failed ($LASTEXITCODE): $($MagickArgs -join ' ')" }
}

function Invoke-TestSign([string]$MsixPath, [string]$OutDir) {
  $signtool = Find-SdkTool 'signtool.exe'
  $cerPath = $null
  if ($TestSignPfx) {
    if (-not $TestSignPasswordEnv) { throw '-TestSignPasswordEnv is required with -TestSignPfx' }
    $pfx = (Resolve-Path $TestSignPfx).Path
    $pfxPwd = [Environment]::GetEnvironmentVariable($TestSignPasswordEnv, 'Process')
    if (-not $pfxPwd) { throw "Env var $TestSignPasswordEnv is empty" }
    # Import the PFX in-process with a SecureString so the password never
    # appears on a command line (Process Explorer / WMI / event 4688), then
    # drop the plain-text copy.
    $securePwd = ConvertTo-SecureString -String $pfxPwd -AsPlainText -Force
    Remove-Variable pfxPwd
    # Thumbprints the PFX carries: end-entity AND chain. Import-PfxCertificate
    # returns only the certs with private keys but imports the whole chain,
    # so the returned objects alone are not a safe cleanup list. Enumerate the
    # cert OBJECTS and drop nulls: member enumeration on an empty collection
    # yields $null, which must never reach the cleanup list.
    $pfxData = Get-PfxData -FilePath $pfx -Password $securePwd
    $pfxThumbs = @(@($pfxData.EndEntityCertificates) + @($pfxData.OtherCertificates) |
      Where-Object { $_ } | ForEach-Object { $_.Thumbprint })
    # Snapshot the store BEFORE importing, failing hard if it cannot be
    # enumerated: the finally block must never delete a pre-existing cert.
    $before = @(Get-ChildItem Cert:\CurrentUser\My -ErrorAction Stop | ForEach-Object { $_.Thumbprint })
    # Build the cleanup list before the import, as thumbprint strings: even a
    # half-failed import is cleaned up, and only certs this run added go.
    $script:ephemeralCerts = @($pfxThumbs | Where-Object { $before -notcontains $_ })
    $imported = @(Import-PfxCertificate -FilePath $pfx -CertStoreLocation Cert:\CurrentUser\My -Password $securePwd)
    # Sign with the cert that holds the private key and whose subject equals
    # the manifest Publisher.
    $signing = $imported | Where-Object { $_.HasPrivateKey -and $_.Subject -eq $publisher } | Select-Object -First 1
    if (-not $signing) { throw 'PFX subject does not match the manifest Publisher' }
    & $signtool sign /fd SHA256 /td SHA256 /sha1 $signing.Thumbprint $MsixPath
    if ($LASTEXITCODE -ne 0) { throw "signtool failed ($LASTEXITCODE)" }
    $cerPath = Join-Path $OutDir 'AeroFTP-test-sign.cer'
    Export-Certificate -Cert $signing -FilePath $cerPath | Out-Null
  } else {
    # self-signed cert whose subject equals the Publisher CN; sign by thumbprint
    # straight from the store, so no PFX (or password) ever hits the disk
    $script:ephemeralCert = New-SelfSignedCertificate -Type CodeSigningCert -Subject $publisher `
      -CertStoreLocation Cert:\CurrentUser\My -KeyUsage DigitalSignature
    & $signtool sign /fd SHA256 /td SHA256 /sha1 $script:ephemeralCert.Thumbprint $MsixPath
    if ($LASTEXITCODE -ne 0) { throw "signtool failed ($LASTEXITCODE); no cert exported" }
    $cerPath = Join-Path $OutDir 'AeroFTP-test-sign.cer'
    Export-Certificate -Cert $script:ephemeralCert -FilePath $cerPath | Out-Null
  }
  Write-Host "Test-signed: $MsixPath"
  if ($cerPath) { Write-Host "Sideload cert (trust in TrustedPeople first): $cerPath" }
}

try {
  if ($SignOnly) {
    # phase 4: test-sign a COPY of an existing (CI artifact) msix on W0/W2; the
    # unsigned original stays untouched for the Partner Center upload
    $target = (Resolve-Path $SignOnly).Path
    if (-not $TestSign) { throw '-SignOnly requires -TestSign' }
    $dir = Split-Path $target -Parent
    $signed = Join-Path $dir (([IO.Path]::GetFileNameWithoutExtension($target)) + '-test-signed.msix')
    Copy-Item $target $signed -Force
    Invoke-TestSign -MsixPath $signed -OutDir $dir
    Write-Host "Unsigned original kept: $target"
    exit 0
  }

  if (-not $BundleDir -or -not $Version) { throw 'Build mode requires -BundleDir and -Version' }
  $BundleDir = (Resolve-Path $BundleDir).Path
  if (-not $OutputDir) { $OutputDir = Join-Path $BundleDir 'bundle' }
  if ($Version -notmatch '^\d+\.\d+\.\d+$') {
    throw "Version must be X.Y.Z (got '$Version'); the Store revision '.0' is appended here"
  }
  $pkgVersion = "$Version.0"

  $makeappx = Find-SdkTool 'makeappx.exe'
  $makepri  = Find-SdkTool 'makepri.exe'

  # --- Stage exactly like the portable ZIP step in .github/workflows/build.yml ---
  # The stage lives under the per-run temp dir: a second concurrent run must
  # never delete the staging of the first. Only the final .msix lands in
  # $OutputDir.
  $stage = Join-Path $runTemp 'msix-stage'
  if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
  New-Item -ItemType Directory -Path $stage | Out-Null

  foreach ($bin in @('AeroFTP.exe', 'aeroftp-cli.exe')) {
    $src = Join-Path $BundleDir $bin
    if (-not (Test-Path $src)) { throw "Missing $bin in $BundleDir (run tauri build first)" }
    Copy-Item $src (Join-Path $stage $bin)
  }
  # `aftp` short-name launcher: a copy of the dispatcher, exactly as NSIS does
  # (installer/hooks.nsh); the dispatcher routes by argv[0]. The dispatcher
  # itself is NOT staged: no Application points at aeroftp-dispatch.exe (its
  # GUI route expects aeroftp-gui.exe, absent from the package); it only serves
  # as the copy source for aftp.exe.
  $dispatch = Join-Path $BundleDir 'aeroftp-dispatch.exe'
  if (-not (Test-Path $dispatch)) { throw "Missing aeroftp-dispatch.exe in $BundleDir (run tauri build first)" }
  Copy-Item $dispatch (Join-Path $stage 'aftp.exe')
  # Never staged: portable.marker, the portable README.txt, aeroftp-app.exe,
  # seed_test_profiles, aeroftp-dispatch.exe itself (in-place updater /
  # portable-only payloads; the dispatcher only feeds the aftp.exe copy).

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
  $icons = Join-Path $RepoRoot 'src-tauri/icons'
  $requiredAssets = @(
    'StoreLogo.png', 'Square44x44Logo.png', 'Square150x150Logo.png',
    'Wide310x150Logo.png', 'Square310x310Logo.png', 'SplashScreen.png',
    'Square44x44Logo.scale-200.png', 'Square150x150Logo.scale-200.png',
    'Wide310x150Logo.scale-200.png', 'Square310x310Logo.scale-200.png',
    'SplashScreen.scale-200.png', 'StoreLogo.scale-200.png'
  ) + @('Square44x44Logo.targetsize-16.png', 'Square44x44Logo.targetsize-24.png',
       'Square44x44Logo.targetsize-32.png', 'Square44x44Logo.targetsize-48.png',
       'Square44x44Logo.targetsize-256.png') +
    @('Square44x44Logo.targetsize-16_altform-unplated.png',
      'Square44x44Logo.targetsize-24_altform-unplated.png',
      'Square44x44Logo.targetsize-32_altform-unplated.png',
      'Square44x44Logo.targetsize-48_altform-unplated.png',
      'Square44x44Logo.targetsize-256_altform-unplated.png') +
    # association icons: the manifest points each FileTypeAssociation at
    # Assets\mimetypes\<mime>-256.png, so a missing one must trigger the same
    # -GenerateAssets regeneration as the base logos
    @(Get-ChildItem (Join-Path $icons 'mimetypes') -Filter 'application-x-*-256.png' -ErrorAction SilentlyContinue |
      ForEach-Object { "mimetypes/$($_.Name)" })
  $missing = @($requiredAssets | Where-Object { -not (Test-Path (Join-Path $assetsSrc $_)) })
  if ($missing.Count -gt 0) {
    if (-not $GenerateAssets) {
      throw "Missing MSIX assets: $($missing -join ', '). Regenerate with -GenerateAssets (needs ImageMagick) and commit them."
    }
    $magick = Get-Command magick -ErrorAction SilentlyContinue
    if (-not $magick) { throw 'ImageMagick (magick) not found; generate src-tauri/msix/Assets once and commit it' }
    New-Item -ItemType Directory -Path $assetsSrc -Force | Out-Null
    foreach ($f in @('Square44x44Logo.png','Square150x150Logo.png','Square310x310Logo.png','StoreLogo.png')) {
      Copy-Item (Join-Path $icons $f) (Join-Path $assetsSrc $f) -Force
    }
    Invoke-Magick $magick.Source @((Join-Path $assetsSrc 'Square44x44Logo.png'),   '-resize', '88x88',   (Join-Path $assetsSrc 'Square44x44Logo.scale-200.png'))
    Invoke-Magick $magick.Source @((Join-Path $assetsSrc 'Square150x150Logo.png'), '-resize', '300x300', (Join-Path $assetsSrc 'Square150x150Logo.scale-200.png'))
    Invoke-Magick $magick.Source @((Join-Path $assetsSrc 'Square310x310Logo.png'), '-resize', '620x620', (Join-Path $assetsSrc 'Square310x310Logo.scale-200.png'))
    Invoke-Magick $magick.Source @((Join-Path $assetsSrc 'StoreLogo.png'),         '-resize', '100x100', (Join-Path $assetsSrc 'StoreLogo.scale-200.png'))
    foreach ($n in @(16, 24, 32, 48, 256)) {
      Invoke-Magick $magick.Source @((Join-Path $icons 'icon.png'), '-resize', "${n}x${n}", (Join-Path $assetsSrc "Square44x44Logo.targetsize-$n.png"))
      # unplated variants: same pixels, no background plate, so taskbar/Start
      # show the icon without a boxed background at these target sizes
      Invoke-Magick $magick.Source @((Join-Path $icons 'icon.png'), '-resize', "${n}x${n}", (Join-Path $assetsSrc "Square44x44Logo.targetsize-${n}_altform-unplated.png"))
    }
    Invoke-Magick $magick.Source @((Join-Path $icons 'icon.png'), '-resize', '130x130', '-background', 'none', '-gravity', 'center', '-extent', '310x150',  (Join-Path $assetsSrc 'Wide310x150Logo.png'))
    Invoke-Magick $magick.Source @((Join-Path $icons 'icon.png'), '-resize', '260x260', '-background', 'none', '-gravity', 'center', '-extent', '620x300',  (Join-Path $assetsSrc 'Wide310x150Logo.scale-200.png'))
    Invoke-Magick $magick.Source @((Join-Path $icons 'icon.png'), '-resize', '240x240', '-background', 'none', '-gravity', 'center', '-extent', '620x300',  (Join-Path $assetsSrc 'SplashScreen.png'))
    Invoke-Magick $magick.Source @((Join-Path $icons 'icon.png'), '-resize', '480x480', '-background', 'none', '-gravity', 'center', '-extent', '1240x600', (Join-Path $assetsSrc 'SplashScreen.scale-200.png'))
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

  # every manifest-referenced asset must exist in the stage. Iterate the
  # Applications explicitly: with one GUI app plus one hidden app per CLI
  # alias, member enumeration over all Application elements would hit the
  # optional elements that only the GUI app declares (DefaultTile,
  # SplashScreen) and throw on the null values.
  $logoRefs = @()
  if ($doc.Package.Properties.Logo) { $logoRefs += $doc.Package.Properties.Logo }
  foreach ($app in @($doc.Package.Applications.Application)) {
    $ve = $app.VisualElements
    if ($ve) {
      foreach ($attr in @('Square150x150Logo', 'Square44x44Logo')) {
        $node = $ve.Attributes[$attr]
        if ($node -and $node.Value) { $logoRefs += $node.Value }
      }
      if ($ve.DefaultTile) {
        foreach ($attr in @('Wide310x150Logo', 'Square310x310Logo')) {
          $node = $ve.DefaultTile.Attributes[$attr]
          if ($node -and $node.Value) { $logoRefs += $node.Value }
        }
      }
      if ($ve.SplashScreen) {
        $node = $ve.SplashScreen.Attributes['Image']
        if ($node -and $node.Value) { $logoRefs += $node.Value }
      }
    }
    # association icons: Logo elements under FileTypeAssociation, any depth
    foreach ($logo in @($app.SelectNodes('.//*[local-name()="Logo"]'))) {
      $text = $logo.InnerText.Trim()
      if ($text) { $logoRefs += $text }
    }
  }
  foreach ($ref in @($logoRefs | Where-Object { $_ })) {
    $p = Join-Path $stage ($ref -replace '\\', '/')
    if (-not (Test-Path $p)) { throw "Manifest references missing asset: $ref" }
  }

  # --- PRI (en-us default) then pack ---
  # /of is mandatory: without it makepri writes resources.pri to its own
  # current directory and the package ships without the resource index, so
  # every scale-200 / targetsize asset would be dead weight.
  $priConfig = Join-Path $runTemp 'priconfig.xml'
  & $makepri createconfig /o /cf $priConfig /pv 10.0.0 /dq en-us
  if ($LASTEXITCODE -ne 0) { throw "makepri createconfig failed ($LASTEXITCODE)" }
  # single MSIX = single PRI: Microsoft guidance says to omit the packaging
  # node from the PRI config, so no resource pack ever splits off
  [xml]$priCfgDoc = Get-Content $priConfig -Raw
  # the MakePri config schema calls the node <packaging> all lowercase, direct
  # child of the <resources> root; match case-insensitively but stay anchored,
  # so a nested element with the same name is never touched
  $packagingXpath = "/*/*[translate(local-name(),'ABCDEFGHIJKLMNOPQRSTUVWXYZ','abcdefghijklmnopqrstuvwxyz')='packaging']"
  foreach ($packaging in @($priCfgDoc.SelectNodes($packagingXpath))) {
    $packaging.ParentNode.RemoveChild($packaging) | Out-Null
  }
  $priCfgDoc.Save($priConfig)
  $priPath = Join-Path $stage 'resources.pri'
  & $makepri new /cf $priConfig /pr $stage /of $priPath /o
  if ($LASTEXITCODE -ne 0) { throw "makepri new failed ($LASTEXITCODE)" }
  $stagedPri = @(Get-ChildItem $stage -Filter '*.pri')
  if ($stagedPri.Count -ne 1 -or $stagedPri[0].Name -ne 'resources.pri' -or $stagedPri[0].Length -eq 0) {
    throw 'makepri new must produce exactly one non-empty resources.pri in the stage'
  }
  # dump the index and require the qualified candidates under the
  # Square44x44Logo.png NamedResource; a plain substring search could match
  # file names anywhere in the dump instead of real qualifiers
  $priDump = Join-Path $runTemp 'resources.pri.xml'
  # Basic (the default) is the documented form: <Candidate qualifiers="Scale-200" ...>;
  # the Detailed format does not expose qualifiers as that attribute (NAS 3773)
  & $makepri dump /if $priPath /of $priDump /dt Basic
  if ($LASTEXITCODE -ne 0) { throw "makepri dump failed ($LASTEXITCODE)" }
  [xml]$dumpDoc = Get-Content $priDump -Raw
  $logoResources = @($dumpDoc.SelectNodes('//*[local-name()="NamedResource"]') |
    Where-Object { $_.name -and $_.name.ToLowerInvariant().EndsWith('square44x44logo.png') })
  if ($logoResources.Count -eq 0) { throw 'resources.pri dump has no NamedResource for Square44x44Logo.png' }
  # print the matched resources so a future red shows the real dump shape
  foreach ($nr in $logoResources) { Write-Host "  dump NamedResource: $($nr.OuterXml)" }
  $quals = @()
  foreach ($nr in $logoResources) {
    foreach ($c in @($nr.Candidate)) {
      # read the attribute explicitly (Sirio 3776): adapter property access is
      # what silently yields null when the format changes
      $q = $c.GetAttribute('qualifiers')
      if ($q) { $quals += $q.ToLowerInvariant() }
    }
  }
  Write-Host "  Square44x44Logo.png candidate qualifiers: $($quals -join '; ')"
  if (-not ($quals | Where-Object { $_ -match 'scale-200' })) {
    throw 'resources.pri: Square44x44Logo.png has no Scale-200 candidate'
  }
  if (-not ($quals | Where-Object { $_ -match 'targetsize-\d+' -and $_ -match 'unplated' })) {
    throw 'resources.pri: Square44x44Logo.png has no TargetSize+Unplated candidate'
  }

  $msix = Join-Path $OutputDir "AeroFTP-$pkgVersion-x64.msix"
  if (Test-Path $msix) { Remove-Item -Force $msix }
  & $makeappx pack /d $stage /p $msix /o
  if ($LASTEXITCODE -ne 0 -or -not (Test-Path $msix)) { throw "makeappx pack failed ($LASTEXITCODE)" }

  # --- Read the identity back from the produced package and fail on mismatch ---
  $unpack = Join-Path $runTemp 'unpack'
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
  $unpackPri = Join-Path $unpack 'resources.pri'
  if (-not (Test-Path $unpackPri) -or (Get-Item $unpackPri).Length -eq 0) {
    throw 'Packaged msix is missing a non-empty resources.pri'
  }

  # --- Optional test signing for phase-4 sideloading (never commit secrets) ---
  if ($TestSign) { Invoke-TestSign -MsixPath $msix -OutDir $OutputDir }

  $size = (Get-Item $msix).Length
  Write-Host "MSIX built: $msix ($size bytes)"
  Write-Host "Identity: $identityName, Version $pkgVersion, Publisher $publisher, MinVersion $minVersion"
} finally {
  if ($stage -and (Test-Path $stage)) { Remove-Item -Recurse -Force $stage -ErrorAction SilentlyContinue }
  if (Test-Path $runTemp) { Remove-Item -Recurse -Force $runTemp -ErrorAction SilentlyContinue }
  if ($ephemeralCert) { Remove-Item "Cert:\CurrentUser\My\$($ephemeralCert.Thumbprint)" -DeleteKey -Force -ErrorAction SilentlyContinue }
  # $ephemeralCerts holds thumbprint strings of certs this run added (built
  # before the import). -DeleteKey only where the cert has a private key;
  # SilentlyContinue stays only here so cleanup never masks the real error.
  # The 40-hex guard is belt and braces: a null or malformed entry must never
  # become "Cert:\CurrentUser\My\" (the whole store).
  foreach ($t in $ephemeralCerts) {
    if ($t -notmatch '^[0-9A-Fa-f]{40}$') { continue }
    $certPath = "Cert:\CurrentUser\My\$t"
    if (Test-Path $certPath) {
      $c = Get-Item $certPath -ErrorAction SilentlyContinue
      if ($c -and $c.HasPrivateKey) { Remove-Item $certPath -DeleteKey -Force -ErrorAction SilentlyContinue }
      else { Remove-Item $certPath -Force -ErrorAction SilentlyContinue }
    }
  }
}
