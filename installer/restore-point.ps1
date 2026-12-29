# Makes a System Restore point before Nexus Instance Manager is first installed.
# Exits with 0 once a new one is there, or on Windows Server, which has no System
# Restore. Exits with 1 after printing why there is none: the install then stops.
#
# Used by the installer (nexus-instance-manager.iss) and by `nexus-instance-manager-service
# install` (crates\nim-service\src\restore_point.rs), which run its text as a command, so that
# no execution policy stops it. Needs Windows PowerShell 5.1 and administrator rights.

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$WarningPreference = 'SilentlyContinue'
# Windows PowerShell's own modules: started from PowerShell 7, it would find that one's.
$env:PSModulePath = "$PSHOME\Modules"

$Description = 'Before installing Nexus Instance Manager'
$Settings = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\SystemRestore'
$Frequency = 'SystemRestorePointCreationFrequency'

function Get-Newest {
    $newest = 0
    foreach ($point in @(Get-ComputerRestorePoint)) {
        if ($point.SequenceNumber -gt $newest) { $newest = $point.SequenceNumber }
    }
    $newest
}

# Makes the restore point and checks that it is there: Windows can report success
# without making one.
function New-RestorePoint {
    $before = Get-Newest
    Checkpoint-Computer -Description $Description -RestorePointType APPLICATION_INSTALL
    for ($try = 0; $try -lt 20; $try++) {
        $made = @(Get-ComputerRestorePoint | Where-Object {
                $_.SequenceNumber -gt $before -and $_.Description -eq $Description
            })
        if ($made.Count -gt 0) { return $made[0].SequenceNumber }
        Start-Sleep -Milliseconds 500
    }
    throw 'Windows reported success, but the restore point is not there'
}

# ProductType 1 is a client edition of Windows.
if ((Get-CimInstance -ClassName Win32_OperatingSystem).ProductType -ne 1) {
    'Windows Server has no System Restore: no restore point was made.'
    exit 0
}

$hadKey = Test-Path -LiteralPath $Settings
$old = $null
$wasOn = $false
if ($hadKey) {
    $old = (Get-Item -LiteralPath $Settings).GetValue($Frequency, $null)
    # 1 while System Protection is on for some drive.
    $wasOn = (Get-Item -LiteralPath $Settings).GetValue('RPSessionInterval', 0) -eq 1
}
try {
    # By default Windows makes no new restore point within 24 hours of the last one.
    if (-not $hadKey) { New-Item -Path $Settings -Force | Out-Null }
    New-ItemProperty -LiteralPath $Settings -Name $Frequency -Value 0 -PropertyType DWord -Force | Out-Null
    $turnedOn = ''
    try {
        $number = New-RestorePoint
    }
    catch {
        # Most often because System Protection is off, as it is on many PCs.
        Enable-ComputerRestore -Drive "$env:SystemDrive\"
        if (-not $wasOn) { $turnedOn = ' System Protection was turned on for it.' }
        $number = New-RestorePoint
    }
    "System Restore point #$number was made.$turnedOn"
    $code = 0
}
catch {
    "$($_.Exception.Message)".Trim()
    $code = 1
}
finally {
    if ($null -eq $old) {
        Remove-ItemProperty -LiteralPath $Settings -Name $Frequency -ErrorAction SilentlyContinue
    }
    else {
        Set-ItemProperty -LiteralPath $Settings -Name $Frequency -Value $old -ErrorAction SilentlyContinue
    }
}
exit $code
