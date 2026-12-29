<#
.SYNOPSIS
    Packs a release build into dist\nexus-instance-manager-<version>-windows-x64.zip and its symbols
    into dist\nexus-instance-manager-<version>-windows-x64-pdb.zip, with dist\SHA256SUMS.txt.
    With -Installer, also makes the installer, dist\Nexus-Setup.exe.
.DESCRIPTION
    Used by build.ps1 and by the Release workflow, so both make the same zip:
    nexus-instance-manager.exe, nexus-instance-manager-service.exe, nexus-instance-manager-setup.exe, nexus-instance-manager-agent.exe, README.md, LICENSE
    and THIRD_PARTY_NOTICES.txt (installer\third-party-notices.ps1) from a finished
    `cargo build --release`. The programs' .pdb files go in a zip of their own,
    for reading crash dumps; users need only the first. Prints the paths of the
    zips (then of the installer) and writes nothing else.
.PARAMETER Version
    The version in the name. Defaults to nim-service's version in the workspace.
.PARAMETER Local
    Adds "-local" to the names of the zips: a build of this PC's checkout, not a release.
    Nexus-Setup.exe keeps its name.
.PARAMETER Installer
    Also makes the installer (installer\nexus-instance-manager.iss). Needs Inno Setup
    6.4 or later 6.x (winget install JRSoftware.InnoSetup; GitHub's Windows runners have it).
#>
[CmdletBinding()]
param([string]$Version, [switch]$Local, [switch]$Installer)

$ErrorActionPreference = 'Stop'
$Root = Split-Path -Parent $PSScriptRoot
$Release = Join-Path $Root 'target\release'
$Dist = Join-Path $Root 'dist'
$Files = @('nexus-instance-manager.exe', 'nexus-instance-manager-service.exe', 'nexus-instance-manager-setup.exe', 'nexus-instance-manager-agent.exe')

if (-not $Version) {
    Push-Location $Root
    try { $metadata = cargo metadata --no-deps --format-version 1 | ConvertFrom-Json }
    finally { Pop-Location }
    $Version = ($metadata.packages | Where-Object name -eq 'nim-service').version
    if (-not $Version) { throw 'cannot read the version of nim-service' }
}

$name = "nexus-instance-manager-$Version-windows-x64"
# No version in this one: "latest" links to it keep working, and the updater
# (nim_core::update::INSTALLER) finds the installer by its name.
$setupName = 'Nexus-Setup'
if ($Local) {
    $name += '-local'
}
if ($Installer) {
    $compiler = & (Join-Path $PSScriptRoot 'find-inno-setup.ps1')
    if (-not $compiler) { throw 'Inno Setup 6 is not installed: winget install JRSoftware.InnoSetup' }
}
New-Item -ItemType Directory -Force -Path $Dist | Out-Null

# Compiles installer\<Script> around copies of the files in Paths.
function New-Installer {
    param([string]$Script, [string]$Name, [string[]]$Paths)
    $stage = Join-Path $Dist $Name
    if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $stage | Out-Null
    foreach ($path in $Paths) { Copy-Item -LiteralPath $path -Destination $stage }
    $output = & $compiler /Q "/DAppVersion=$Version" "/DSourceFolder=$stage" "/DOutputName=$Name" "/O$Dist" `
        (Join-Path $Root "installer\$Script") 2>&1
    if ($LASTEXITCODE -ne 0) { throw "installer\$Script did not compile: $($output -join [Environment]::NewLine)" }
    Remove-Item -LiteralPath $stage -Recurse -Force
    Join-Path $Dist "$Name.exe"
}

# Makes Windows ask for administrator rights before Setup starts. Inno Setup's own loader
# starts without them and unpacks Setup to the user's Temp folder first, which fails where
# that folder can't be written to. The new text is as long as the old one, which the loader's
# manifest leaves room for, so nothing in the file moves.
function Set-RequireAdministrator {
    param([string]$Path)
    $old = 'level="asInvoker"            uiAccess="false"'
    $new = 'level="requireAdministrator" uiAccess="false"'
    $encoding = [Text.Encoding]::GetEncoding(28591) # one character for each byte
    $bytes = [IO.File]::ReadAllBytes($Path)
    $text = $encoding.GetString($bytes)
    $at = $text.IndexOf($old, [StringComparison]::Ordinal)
    if ($at -lt 0 -or $text.IndexOf($old, $at + 1, [StringComparison]::Ordinal) -ge 0) {
        throw "cannot mark $Path as needing administrator rights: this Inno Setup's manifest is different"
    }
    $encoding.GetBytes($new).CopyTo($bytes, $at)
    [IO.File]::WriteAllBytes($Path, $bytes)
}

function New-Zip {
    param([string]$Name, [string[]]$Paths)
    $stage = Join-Path $Dist $Name
    $zip = Join-Path $Dist "$Name.zip"
    if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $stage | Out-Null
    foreach ($path in $Paths) { Copy-Item -LiteralPath $path -Destination $stage -Recurse }
    Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip -Force
    Remove-Item -LiteralPath $stage -Recurse -Force
    $zip
}

$programs = foreach ($file in $Files) {
    $path = Join-Path $Release $file
    if (-not (Test-Path -LiteralPath $path)) { throw "$file is missing from target\release: build first" }
    $path
}
# Cargo names a program's symbols after the program: nexus-instance-manager-service.exe, nexus_instance_manager_service.pdb.
$symbols = foreach ($file in $Files) {
    $path = Join-Path $Release (($file -replace '\.exe$', '.pdb') -replace '-', '_')
    if (-not (Test-Path -LiteralPath $path)) { throw "$(Split-Path -Leaf $path) is missing from target\release" }
    $path
}
$notices = & (Join-Path $PSScriptRoot 'third-party-notices.ps1') -Out (Join-Path $Dist 'THIRD_PARTY_NOTICES.txt')

$zip = New-Zip -Name $name -Paths (@($programs) + (Join-Path $Root 'README.md') + (Join-Path $Root 'LICENSE') + $notices)
$pdb = New-Zip -Name "$name-pdb" -Paths $symbols
$made = @($zip, $pdb)
if ($Installer) {
    $setup = New-Installer -Script 'nexus-instance-manager.iss' -Name $setupName -Paths (@($programs) + (Join-Path $Root 'README.md') + $notices)
    Set-RequireAdministrator -Path $setup
    $made += $setup
}
Remove-Item -LiteralPath $notices

$sums = foreach ($file in $made) {
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $file).Hash.ToLower()
    "$hash  $(Split-Path -Leaf $file)"
}
$sums | Set-Content -Encoding ascii -LiteralPath (Join-Path $Dist 'SHA256SUMS.txt')
$made
