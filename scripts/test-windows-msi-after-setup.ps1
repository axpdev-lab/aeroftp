# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (c) 2024-2026 axpnet: AI-assisted (see AI-TRANSPARENCY.md)
# The MSI on a computer that has, or had, the setup exe (tracker Requested 256).
# It installs and removes AeroFTP: disposable hosted runner, or -AllowMachineChanges.
param(
    [Parameter(Mandatory = $true)][string]$OldSetup,   # published AeroFTP_<old>_x64-setup.exe
    [Parameter(Mandatory = $true)][string]$OldMsi,     # published AeroFTP_<old>_x64_en-US.msi
    [Parameter(Mandatory = $true)][string]$NewMsi,     # the MSI under test
    [string]$EvidencePath = 'msi-association-evidence',
    [switch]$AllowMachineChanges
)
$ErrorActionPreference = 'Stop'
if ($env:OS -ne 'Windows_NT') { throw 'This test requires native Windows.' }
if (-not $AllowMachineChanges -and -not ($env:GITHUB_ACTIONS -eq 'true' -and $env:RUNNER_ENVIRONMENT -eq 'github-hosted')) {
    throw 'Use a disposable GitHub-hosted runner or pass -AllowMachineChanges.'
}
$OldSetup = (Resolve-Path -LiteralPath $OldSetup).Path
$OldMsi = (Resolve-Path -LiteralPath $OldMsi).Path
$NewMsi = (Resolve-Path -LiteralPath $NewMsi).Path
$evidence = (New-Item -ItemType Directory -Force -Path $EvidencePath).FullName
$uninstall = 'Software\Microsoft\Windows\CurrentVersion\Uninstall'
$userDir = Join-Path $env:LOCALAPPDATA 'AeroFTP'
$machineDir = Join-Path $env:ProgramFiles 'AeroFTP'

function Get-Msi {
    Get-ItemProperty "HKLM:\$uninstall\*" -ErrorAction SilentlyContinue |
        Where-Object { $_.PSObject.Properties['DisplayName'] -and $_.DisplayName -eq 'AeroFTP' }
}
function Get-MsiDir { (Get-Msi).InstallLocation.TrimEnd('\') }
function Test-SetupEntry { Test-Path "HKCU:\$uninstall\AeroFTP" }
function Test-App([string]$Dir) { Test-Path -LiteralPath (Join-Path $Dir 'aeroftp.exe') }
function Assert([bool]$Ok, [string]$What) {
    if (-not $Ok) { throw "FAIL $script:scenario - $What" }
    Write-Host "ok   $script:scenario - $What"
}
function Invoke-Installer([string]$File, [string]$Arguments, [int[]]$Expected = @(0, 3010)) {
    $process = Start-Process -FilePath $File -ArgumentList $Arguments -PassThru
    $null = $process.Handle   # without it ExitCode can stay empty
    if (-not $process.WaitForExit(300000)) { throw "Timed out: $File $Arguments" }
    if ($process.ExitCode -notin $Expected) { throw "Exit $($process.ExitCode), expected $($Expected -join ' or '): $File $Arguments" }
}
function Invoke-Msi([string]$Label, [string]$Arguments, [int[]]$Expected = @(0, 3010)) {
    Invoke-Installer 'msiexec.exe' ($Arguments + ' /qn REBOOT=ReallySuppress /l*v "' + (Join-Path $evidence "after-setup-$Label.log") + '"') $Expected
}
# _?= keeps the uninstaller in the foreground, so the checks run after it. It cannot
# delete itself then, so that file goes here.
function Remove-Setup {
    Invoke-Installer (Join-Path $userDir 'uninstall.exe') "/S _?=$userDir"
    Remove-Item -LiteralPath (Join-Path $userDir 'uninstall.exe') -ErrorAction SilentlyContinue
}

# What a failed scenario left installed. Each step is tried even if another fails, and
# none hides the failure of the scenario.
function Remove-Leftovers {
    try { Get-Msi | ForEach-Object { Invoke-Msi 'cleanup' ('/x ' + $_.PSChildName) } }
    catch { Write-Warning "The MSI is still installed: $_" }
    try {
        if (Test-SetupEntry) {
            # An entry without its uninstaller needs the setup exe once more.
            if (-not (Test-Path -LiteralPath (Join-Path $userDir 'uninstall.exe'))) { Invoke-Installer $OldSetup '/S' }
            Remove-Setup
        }
    } catch { Write-Warning "The setup exe copy is still installed: $_" }
}

if ((Get-Msi) -or (Test-SetupEntry)) { throw 'AeroFTP is installed. Refusing to replace it.' }

try {
    $script:scenario = 'setup exe still installed'
    Invoke-Installer $OldSetup '/S'
    $before = (Get-FileHash -LiteralPath (Join-Path $userDir 'aeroftp.exe')).Hash
    Invoke-Msi 'blocked' ('/i "' + $NewMsi + '"') @(1603)
    Assert ([bool](Select-String -LiteralPath (Join-Path $evidence 'after-setup-blocked.log') -SimpleMatch 'already installed with the setup program' -Quiet)) 'the log says why'
    Assert (-not (Get-Msi)) 'no MSI is registered'
    Assert (-not (Test-App $machineDir)) 'nothing is in Program Files'
    Assert ((Get-FileHash -LiteralPath (Join-Path $userDir 'aeroftp.exe')).Hash -eq $before) 'the program of the setup exe is untouched'
    Assert (Test-SetupEntry) 'and so is its entry in Installed apps'

    $script:scenario = 'setup exe uninstalled'
    Remove-Setup
    Assert (-not (Test-SetupEntry)) 'its entry is gone'
    Assert ((Get-Item 'HKCU:\Software\aeroftp\AeroFTP').GetValue('') -eq $userDir) 'its folder is still in the registry'
    Invoke-Msi 'after-uninstall' ('/i "' + $NewMsi + '"')
    Assert ((Get-MsiDir) -eq $machineDir) 'the MSI goes to Program Files'
    Assert (Test-App $machineDir) 'the program is there'
    Invoke-Msi 'after-uninstall-remove' ('/x ' + (Get-Msi).PSChildName)

    $script:scenario = 'entry left behind, no uninstaller'
    Invoke-Installer $OldSetup '/S'
    Remove-Item -LiteralPath (Join-Path $userDir 'uninstall.exe')
    Invoke-Msi 'orphan-entry' ('/i "' + $NewMsi + '"')
    Assert ((Get-MsiDir) -eq $machineDir) 'the MSI is not blocked'
    Invoke-Msi 'orphan-entry-remove' ('/x ' + (Get-Msi).PSChildName)
    Invoke-Installer $OldSetup '/S'
    Remove-Setup

    $script:scenario = 'MSI on MSI, in a chosen folder'
    $chosen = Join-Path $env:SystemDrive 'AeroFTP chosen folder'
    Invoke-Msi 'chosen-old' ('/i "' + $OldMsi + '" INSTALLDIR="' + $chosen + '"')
    Invoke-Msi 'chosen-new' ('/i "' + $NewMsi + '"')
    Assert (@(Get-Msi).Count -eq 1) 'one MSI is registered'
    Assert ((Get-MsiDir) -eq $chosen) 'the folder is kept'
    Assert (Test-App $chosen) 'the program is there'
    Invoke-Msi 'chosen-remove' ('/x ' + (Get-Msi).PSChildName)

    $script:scenario = 'one folder shared with the setup exe'
    Invoke-Installer $OldSetup '/S'
    Invoke-Msi 'shared-old' ('/i "' + $OldMsi + '"')
    Assert ((Get-MsiDir) -eq $userDir) 'the old MSI goes into the folder of the setup exe'
    Invoke-Msi 'shared-new' ('/i "' + $NewMsi + '"')
    Assert (@(Get-Msi).Count -eq 1) 'the update is not blocked'
    Assert ((Get-MsiDir) -eq $userDir) 'the folder is kept'
    Assert (Test-App $userDir) 'the program is there'
    Assert (Test-SetupEntry) 'the setup exe still has its entry (known limit)'
    Invoke-Msi 'shared-maintenance' ('/i ' + (Get-Msi).PSChildName + ' REINSTALL=ALL')
    Invoke-Msi 'shared-remove' ('/x ' + (Get-Msi).PSChildName)
    Assert (-not (Get-Msi)) 'maintenance and removal are not blocked'
    Remove-Setup
} finally {
    Remove-Leftovers
}

Write-Host 'PASS the MSI after the setup exe'
