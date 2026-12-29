<#
.SYNOPSIS
    Prints the path of Inno Setup 6's compiler, ISCC.exe, or nothing if it is not installed.
#>
$command = Get-Command ISCC.exe -ErrorAction SilentlyContinue
if ($command) { return $command.Source }
foreach ($folder in ${env:ProgramFiles(x86)}, $env:ProgramFiles, (Join-Path $env:LOCALAPPDATA 'Programs')) {
    $path = Join-Path $folder 'Inno Setup 6\ISCC.exe'
    if (Test-Path -LiteralPath $path) { return $path }
}
