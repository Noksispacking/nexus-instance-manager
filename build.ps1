<#
.SYNOPSIS
    Builds Nexus Instance Manager in release mode, installs the build into %ProgramFiles%\nexus-instance-manager and opens
    the manager.
.DESCRIPTION
    Builds with your normal rights, then replaces the installed programs: `nexus-instance-manager-service
    install` copies nexus-instance-manager-service.exe, nexus-instance-manager-setup.exe, nexus-instance-manager-agent.exe and nexus-instance-manager.exe into
    %ProgramFiles%\nexus-instance-manager (only administrators can change it) and restarts the service so it
    runs the new build; the script fails, with the service's state and exit code, if the
    service does not come back up. That step needs administrator rights, so it asks for
    them through UAC each time (unless this PowerShell already runs elevated); nothing
    else runs elevated. The installed manager is then started with your normal rights.
    Each build is also packed into dist\nexus-instance-manager-<version>-windows-x64-local.zip, with its
    symbols in ...-local-pdb.zip (installer\package.ps1, the same zips the Release workflow
    publishes; "-local" marks a build of this checkout, not a release).
    With Inno Setup 7 (winget install JRSoftware.InnoSetup.7), each build also makes the
    installer, dist\Nexus-Setup.exe: one file with every program in target\release.
.PARAMETER NoInstall
    Only make the files in dist: install nothing, ask for no administrator rights and
    don't open the manager. Fails without Inno Setup 7.
.PARAMETER NoApp
    Don't open the manager afterwards.
.PARAMETER Test
    Run the test suite before building.
.PARAMETER Tracy
    Build with the Tracy profiler client. Not for everyday use;
    no zip is made of it.
.PARAMETER Graphics
    Also set how sessions send their screens: bitmaps, pipeline or h264.
    Kept until changed again.
#>
[CmdletBinding()]
param(
    [switch]$NoApp,
    [switch]$NoInstall,
    [switch]$Test,
    [switch]$Tracy,
    [ValidateSet('bitmaps', 'pipeline', 'h264')]
    [string]$Graphics,
    # Internal: the elevated install step, run by this script through UAC.
    [switch]$InstallOnly,
    [string]$User,
    [string]$ResultFile
)

$ErrorActionPreference = 'Stop'
$ServiceName = 'NexusInstanceManager'
$Root = $PSScriptRoot
$Release = Join-Path $Root 'target\release'
$Installed = Join-Path $env:ProgramFiles 'nexus-instance-manager'

function Test-Administrator {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal $identity
    $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

# The service's state and exit codes, for a failure message.
function Get-ServiceReport {
    $service = Get-CimInstance Win32_Service -Filter "Name='$ServiceName'" -ErrorAction SilentlyContinue
    if (-not $service) { return "$ServiceName is not installed" }
    $report = "$ServiceName is $($service.State), exit code $($service.ExitCode)"
    # 1066 (ERROR_SERVICE_SPECIFIC_ERROR): the service set its own code.
    if ($service.ExitCode -eq 1066) { $report += ", service-specific code $($service.ServiceSpecificExitCode)" }
    $report
}

# Waits until the service runs and still runs a moment later (a service that fails
# on startup can reach Running before it exits); throws with its state otherwise.
function Wait-ServiceRunning {
    param([int]$Seconds = 30)
    $deadline = (Get-Date).AddSeconds($Seconds)
    $runningSince = $null
    while ($true) {
        $status = (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue).Status
        if ($status -eq 'Running') {
            if (-not $runningSince) { $runningSince = Get-Date }
            elseif (((Get-Date) - $runningSince).TotalSeconds -ge 2) { return }
        }
        else {
            $runningSince = $null
            if ($status -eq 'Stopped' -or -not $status) {
                throw "the service did not start: $(Get-ServiceReport)"
            }
        }
        if ((Get-Date) -ge $deadline) { throw "the service did not start in $Seconds s: $(Get-ServiceReport)" }
        Start-Sleep -Milliseconds 250
    }
}

# The elevated part: replace the installed programs and restart the service on them.
function Install-Build {
    param([string]$ForUser, [string]$Graphics)
    # A service installed before it ran from %ProgramFiles%\nexus-instance-manager runs from
    # target\release: stop it so install can point it at the installed copy.
    $service = Get-CimInstance Win32_Service -Filter "Name='$ServiceName'" -ErrorAction SilentlyContinue
    if ($service -and $service.State -ne 'Stopped' -and $service.PathName -like "*$Release*") {
        Write-Host 'Stopping the service (it still runs from the build folder)...'
        Stop-Service -Name $ServiceName -Force
        (Get-Service -Name $ServiceName).WaitForStatus('Stopped', [TimeSpan]::FromSeconds(30))
    }
    Write-Host "Installing the build into $Installed..."
    # --restart: restart the service even when install sees no changed program, so it
    # always runs this build. Install copies the programs over the ones the service
    # runs (setting the running copies aside), points the service at them, and waits
    # for it to stop and start again.
    $arguments = @('install', '--restart')
    if ($ForUser) { $arguments += @('--user', $ForUser) }
    & (Join-Path $Release 'nexus-instance-manager-service.exe') @arguments
    if ($LASTEXITCODE -ne 0) { throw "service install failed (exit code $LASTEXITCODE): $(Get-ServiceReport)" }
    if ($Graphics) {
        & (Join-Path $Installed 'nexus-instance-manager-service.exe') graphics $Graphics
        if ($LASTEXITCODE -ne 0) { throw 'setting the graphics mode failed' }
        Restart-Service -Name $ServiceName
    }
    Write-Host 'Waiting for the service to run...'
    Wait-ServiceRunning
}

if ($InstallOnly) {
    try {
        Install-Build -ForUser $User -Graphics $Graphics
        if ($ResultFile) { Set-Content -LiteralPath $ResultFile -Value 'ok' -Encoding utf8 }
        exit 0
    }
    catch {
        if ($ResultFile) { Set-Content -LiteralPath $ResultFile -Value "$_" -Encoding utf8 }
        Write-Host "Failed: $_" -ForegroundColor Red
        Read-Host 'Press Enter to close'
        exit 1
    }
}

try {
    Set-Location $Root

    if ($NoInstall -and ($Tracy -or $Graphics)) { throw '-NoInstall cannot be used with -Tracy or -Graphics' }
    $innoSetup = & (Join-Path $Root 'installer\find-inno-setup.ps1')
    if ($NoInstall -and -not $innoSetup) {
        throw 'Inno Setup 7 is not installed: winget install JRSoftware.InnoSetup.7'
    }

    # A global CC or CXX such as MinGW gcc/g++ breaks the C and C++ dependencies on the
    # MSVC target (SQLite, Tracy); without them, cc-rs finds MSVC by itself.
    Remove-Item Env:CC, Env:CXX -ErrorAction SilentlyContinue
    # RUSTFLAGS would replace the flags in .cargo\config.toml (target-cpu=x86-64-v3).
    if ($env:RUSTFLAGS) {
        Write-Host "Ignoring RUSTFLAGS ($env:RUSTFLAGS): .cargo\config.toml sets the build's flags."
        Remove-Item Env:RUSTFLAGS
    }

    # No folder of this PC, and so no user name, in the programs or their symbols, as in the
    # Release workflow. TOML's single quotes, so that a folder may have spaces.
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
    $rust = rustc --print sysroot
    if ($LASTEXITCODE -ne 0) { throw 'rustc not found' }
    $remap = @('--config', ("target.x86_64-pc-windows-msvc.rustflags=['--remap-path-prefix={0}=nim','--remap-path-prefix={1}=cargo','--remap-path-prefix={2}=rust']" -f $Root, $cargoHome, $rust))

    # A manager running from target\release locks nexus-instance-manager.exe, which the build replaces;
    # one running from Program Files is replaced by the install.
    Write-Host 'Closing the manager...'
    Get-Process -Name 'nexus-instance-manager' -ErrorAction SilentlyContinue | Stop-Process -Force
    Start-Sleep -Milliseconds 500

    if ($Test) {
        cargo test @remap --workspace
        if ($LASTEXITCODE -ne 0) { throw 'tests failed' }
    }
    $features = @()
    if ($Tracy) { $features = @('--features', 'nim-service/tracy nim-app/tracy') }
    cargo build --release @remap @features
    if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }

    if (-not $Tracy) {
        Write-Host 'Packing...'
        $zip, $pdb, $setup = & (Join-Path $Root 'installer\package.ps1') -Local -Installer:([bool]$innoSetup)
        Write-Host "Zip: $zip (symbols: $pdb)"
        if ($innoSetup) {
            Write-Host "Installer: $setup" -ForegroundColor Green
        }
        else {
            Write-Host 'Nexus-Setup.exe was not made: it needs Inno Setup 7. Run "winget install JRSoftware.InnoSetup.7", then build again.' -ForegroundColor Yellow
        }
    }
    if ($NoInstall) { exit 0 }

    # The service allows the user who runs this script, even when UAC elevates
    # another account.
    $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    if (Test-Administrator) {
        Install-Build -ForUser $sid -Graphics $Graphics
    }
    else {
        Write-Host 'Installing needs administrator rights: accept the UAC prompt.'
        $result = Join-Path ([IO.Path]::GetTempPath()) "nim-install-$PID.txt"
        Remove-Item -LiteralPath $result -ErrorAction SilentlyContinue
        $shell = (Get-Process -Id $PID).Path
        $arguments = @('-NoProfile', '-ExecutionPolicy', 'Bypass', '-File', "`"$PSCommandPath`"",
            '-InstallOnly', '-User', $sid, '-ResultFile', "`"$result`"")
        if ($Graphics) { $arguments += @('-Graphics', $Graphics) }
        try {
            Start-Process -FilePath $shell -Verb RunAs -Wait -ArgumentList $arguments
        }
        catch {
            throw "the install was not allowed (UAC): $_"
        }
        $outcome = if (Test-Path -LiteralPath $result) { (Get-Content -LiteralPath $result -Raw).Trim() } else { '' }
        Remove-Item -LiteralPath $result -ErrorAction SilentlyContinue
        if ($outcome -ne 'ok') {
            if ($outcome) { throw "install failed: $outcome" }
            throw 'install failed: the elevated step reported nothing'
        }
    }
    $state = (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue).Status
    Write-Host "Installed in $Installed; the service is $state."

    if (-not $NoApp) {
        # Started through Explorer so the manager runs with your unelevated token.
        # The installed copy: the service answers only programs in Program Files.
        Start-Process -FilePath 'explorer.exe' -ArgumentList "`"$(Join-Path $Installed 'nexus-instance-manager.exe')`""
    }
    if ($Tracy) {
        Write-Host 'Profiling build: open the Tracy v0.14.1 viewer and connect to nexus-instance-manager-service and nexus-instance-manager.' -ForegroundColor Yellow
    }
    Write-Host 'Done.' -ForegroundColor Green
}
catch {
    Write-Host "Failed: $_" -ForegroundColor Red
    exit 1
}
