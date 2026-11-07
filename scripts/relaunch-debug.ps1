# Relaunch the installed FVP in a debug console, cleanly.
#
#   pwsh -File scripts\relaunch-debug.ps1
#
# 1. Stops any running fvp.exe.
# 2. Closes EVERY old fvp-debug.bat console (they otherwise sit at
#    "press any key" forever and pile up).
# 3. Starts one new debug console logging to the next
#    %TEMP%\fvp_sessionN.log, and prints that path.

$ErrorActionPreference = 'SilentlyContinue'

Get-Process -Name fvp | Stop-Process -Force
Get-CimInstance Win32_Process -Filter "Name='cmd.exe'" |
    Where-Object { $_.CommandLine -match 'fvp-debug\.bat' } |
    ForEach-Object { Stop-Process -Id $_.ProcessId -Force }

$tmp = $env:TEMP
$last = Get-ChildItem "$tmp\fvp_session*.log" |
    ForEach-Object { if ($_.BaseName -match 'fvp_session(\d+)$') { [int]$Matches[1] } } |
    Sort-Object | Select-Object -Last 1
$n = if ($last) { $last + 1 } else { 1 }
$log = "$tmp\fvp_session$n.log"

Start-Process cmd -ArgumentList "/c `"set FVP_LOG_FILE=$log&& C:\Users\User\Desktop\fvp-debug.bat`""
Write-Output $log
