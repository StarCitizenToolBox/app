# Starts the program as a user does and looks at it for some seconds: a missing
# library or a fault at the start ends it at once.
param([Parameter(Mandatory)] [string] $Program)

$ErrorActionPreference = "Stop"
$Seconds = 20
$Run = Start-Process (Resolve-Path $Program) -PassThru
# Without it the exit code is lost.
$null = $Run.Handle
if ($Run.WaitForExit($Seconds * 1000)) {
    $Code = "0x{0:X8}" -f $Run.ExitCode
    Write-Output "::error::$Program ended by itself with $Code. 0xC0000135 is a missing library, 0xC0000005 a crash."
} else {
    Write-Output "$Program still runs after $Seconds seconds."
    $Run.Kill()
}
Get-ChildItem $env:APPDATA, $env:LOCALAPPDATA -Recurse -Filter "sctoolbox*.log" -ErrorAction SilentlyContinue |
    ForEach-Object { Write-Output "--- $_"; Get-Content $_ }
if ($Code) { exit 1 }
