<#
.SYNOPSIS
    Prints the path of Inno Setup 7's compiler, ISCC.exe, or nothing if it is not installed.
#>
# Inno Setup 6 may be installed too, and be the one on the PATH. Its editor is Compil32.exe,
# not ISIDE.exe; ISCC.exe itself names no version.
$command = Get-Command ISCC.exe -All -ErrorAction SilentlyContinue |
    Where-Object { Test-Path -LiteralPath (Join-Path (Split-Path $_.Source) 'ISIDE.exe') } |
    Select-Object -First 1
if ($command) { return $command.Source }
# Installed for one user only, its 32-bit edition has a folder of its own.
foreach ($path in "$env:ProgramFiles\Inno Setup 7", "${env:ProgramFiles(x86)}\Inno Setup 7",
    "$env:LOCALAPPDATA\Programs\Inno Setup 7", "$env:LOCALAPPDATA\Programs\Inno Setup 7 (32-bit)") {
    if (Test-Path -LiteralPath "$path\ISCC.exe") { return "$path\ISCC.exe" }
}
