# Makes a System Restore point before Nexus Instance Manager is first installed.
# Prints what was done, or why there is no new restore point, and exits with
#   0  once a new one is there, or on Windows Server, which has no System Restore;
#   1  when Windows did not make one;
#   3  when System Protection is off for the Windows drive: only the person turns it on;
#   4  when Windows took longer than $Limit seconds.
#
# Used by the installer (nexus-instance-manager.iss) and by `nexus-instance-manager-service
# install` (crates\nim-service\src\restore_point.rs), which run its text as a command, so that
# no execution policy stops it. Needs Windows PowerShell 5.1 and administrator rights.

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$WarningPreference = 'SilentlyContinue'
# Windows PowerShell's own modules: started from PowerShell 7, it would find that one's.
$env:PSModulePath = "$PSHOME\Modules"

$Limit = 300
$Settings = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion\SystemRestore'
$Frequency = 'SystemRestorePointCreationFrequency'

# Runs beside the script, which stops waiting for it after $Limit seconds: Windows' own
# commands can wait for the Volume Shadow Copy service for ever.
$Work = {
    $ErrorActionPreference = 'Stop'
    $ProgressPreference = 'SilentlyContinue'
    $WarningPreference = 'SilentlyContinue'
    $Description = 'Before installing Nexus Instance Manager'

    # ProductType 1 is a client edition of Windows.
    function Test-Server {
        (Get-CimInstance -ClassName Win32_OperatingSystem).ProductType -ne 1
    }

    # Whether these registry values mean that drive $Letter is protected. $Interval is 0
    # while no drive is. Windows lists the protected ones as \\?\Volume{...}\:(C%3A).
    # ProtectionOn in the installer does the same.
    function Test-Listed($Interval, $Drives, $Letter) {
        if ($Interval -eq 0) { return $false }
        if ($null -eq $Drives) { return $Interval -eq 1 }
        ($Drives -join '|') -like "*($Letter%3A)*"
    }

    function Test-Protection {
        $current = 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
        $interval = $drives = $null
        $key = Get-Item -LiteralPath "$current\SystemRestore" -ErrorAction SilentlyContinue
        if ($key) { $interval = $key.GetValue('RPSessionInterval') }
        $key = Get-Item -LiteralPath "$current\SPP\Clients" -ErrorAction SilentlyContinue
        if ($key) { $drives = $key.GetValue('{09F7EDC5-294E-4180-AF6A-FB0E6A0E9513}') }
        Test-Listed $interval $drives $env:SystemDrive[0]
    }

    # (test stand-ins)

    function Get-Newest {
        $newest = 0
        foreach ($point in @(Get-ComputerRestorePoint)) {
            if ($point.SequenceNumber -gt $newest) { $newest = $point.SequenceNumber }
        }
        $newest
    }

    try {
        if (Test-Server) {
            return 0, 'Windows Server has no System Restore: no restore point was made.'
        }
        if (-not (Test-Protection)) {
            return 3, "System Protection is off for the Windows drive ($env:SystemDrive)"
        }
        $before = Get-Newest
        Checkpoint-Computer -Description $Description -RestorePointType APPLICATION_INSTALL
        # Windows can report success without making one.
        for ($try = 0; $try -lt 20; $try++) {
            $made = @(Get-ComputerRestorePoint | Where-Object {
                    $_.SequenceNumber -gt $before -and $_.Description -eq $Description
                })
            if ($made.Count -gt 0) {
                return 0, "System Restore point #$($made[0].SequenceNumber) was made."
            }
            Start-Sleep -Milliseconds 500
        }
        return 1, 'Windows reported success, but the restore point is not there'
    }
    catch {
        $why = "$($_.Exception.Message)".Trim()
        if (-not $why) { $why = "Windows gave no reason ($($_.FullyQualifiedErrorId))" }
        return 1, $why
    }
}

$code = 1
$said = 'Windows gave no reason'
$old = $null
$set = $false
try {
    # By default Windows makes no new restore point within 24 hours of the last one.
    if (Test-Path -LiteralPath $Settings) {
        $old = (Get-Item -LiteralPath $Settings).GetValue($Frequency, $null)
        New-ItemProperty -LiteralPath $Settings -Name $Frequency -Value 0 -PropertyType DWord -Force | Out-Null
        $set = $true
    }
    $shell = [PowerShell]::Create().AddScript($Work.ToString())
    $running = $shell.BeginInvoke()
    if ($running.AsyncWaitHandle.WaitOne($Limit * 1000)) {
        $result = @($shell.EndInvoke($running))
        if ($result.Count -ge 2) { $code, $said = $result[-2], $result[-1] }
    }
    else {
        $code = 4
        $said = "Windows did not finish within $([math]::Ceiling($Limit / 60)) minutes"
    }
}
catch {
    $said = "$($_.Exception.Message)".Trim()
}
finally {
    if ($set) {
        if ($null -eq $old) {
            Remove-ItemProperty -LiteralPath $Settings -Name $Frequency -ErrorAction SilentlyContinue
        }
        else {
            Set-ItemProperty -LiteralPath $Settings -Name $Frequency -Value $old -ErrorAction SilentlyContinue
        }
    }
}
$said
# Its thread may still wait for Windows, which could keep `exit` from ending.
if ($code -eq 4) { [Environment]::Exit($code) }
exit $code
