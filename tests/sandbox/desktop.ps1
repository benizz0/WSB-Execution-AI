# Desktop agent scenario against a real Windows Sandbox.
# Starts a session with --desktop, drives the desktop (keyboard, mouse,
# windows), simulates a client disconnection, reconnects and stops.
# Screenshots are written to -OutDir. Uses the release build by default.
# The desktop transport file is set to its minimum (16 MiB) and more PNG
# screenshots than it can hold are taken: each screenshot travels in its
# own file in rx\shots\ (#5), removed by the host once read.
param(
    [string]$Bin = "$PSScriptRoot\..\..\target\release\wsb-toolkit.exe",
    [string]$OutDir = "$env:TEMP\wsb-bridge-desktop",
    [int]$MaxShots = 1000
)
# Native stderr must not become terminating errors (Windows PowerShell 5.1).
$ErrorActionPreference = 'Continue'
New-Item -ItemType Directory -Force $OutDir | Out-Null
$failures = 0

function Invoke-Bridge([string[]]$a) {
    $t = [Diagnostics.Stopwatch]::StartNew()
    # "$_" keeps only the message of stderr lines (no ErrorRecord noise).
    $out = & $Bin @a 2>&1 | ForEach-Object { "$_" } | Out-String
    [pscustomobject]@{ Code = $LASTEXITCODE; Out = $out.Trim(); Ms = $t.Elapsed.TotalMilliseconds }
}

function Step([string]$name, [string[]]$a, [scriptblock]$check = { $r.Code -eq 0 }) {
    $r = Invoke-Bridge $a
    $ok = & $check
    if (-not $ok) { $script:failures++ }
    '{0} {1} ({2:N0} ms)' -f $(if ($ok) { 'PASS' } else { 'FAIL' }), $name, $r.Ms
    $r.Out -split "`n" | Select-Object -First 6 | ForEach-Object { "    $_" }
}

$DesktopLimit = 16777216
Step 'start --desktop' @('start', '--desktop', '--desktop-max-file-size', "$DesktopLimit") { $r.Code -eq 0 -and $r.Out -match 'desktop: agent pid' }
try {
    $session = ((Invoke-Bridge @('status')).Out -split "`n" | Where-Object { $_ -match '^session: ' } | Select-Object -First 1) -replace '^session: ', ''
    $session = $session.Trim()
    Step 'info' @('desktop', 'info') { $r.Out -match 'input desktop: Default' }
    Step 'screenshot png' @('desktop', 'screenshot', '-o', "$OutDir\1-initial.png")

    # More screenshots than the desktop transport file holds (#5): at least
    # twice its size in PNG bytes.
    $t = [Diagnostics.Stopwatch]::StartNew()
    $total = 0; $n = 0; $err = ''
    while ($total -lt 2 * $DesktopLimit -and $n -lt $MaxShots) {
        $f = "$OutDir\many.png"
        $r = Invoke-Bridge @('desktop', 'screenshot', '-o', $f)
        if ($r.Code -ne 0) { $err = $r.Out; break }
        $total += (Get-Item $f).Length; $n++
    }
    Remove-Item "$OutDir\many.png" -ErrorAction SilentlyContinue
    $ok = $err -eq '' -and $total -ge 2 * $DesktopLimit
    if (-not $ok) { $failures++ }
    '{0} {1} PNG screenshots, {2:N0} bytes through a {3:N0}-byte desktop transport ({4:N0} ms)' -f $(if ($ok) { 'PASS' } else { 'FAIL' }), $n, $total, $DesktopLimit, $t.Elapsed.TotalMilliseconds
    if ($err) { "    $err" }
    $left = @(Get-ChildItem -Force "$session\rx\shots" -ErrorAction SilentlyContinue)
    $ok = $session -ne '' -and $left.Count -eq 0
    if (-not $ok) { $failures++ }
    '{0} rx\shots empty after the screenshots ({1} left)' -f $(if ($ok) { 'PASS' } else { 'FAIL' }), $left.Count
    Step 'key win+r' @('desktop', 'key', 'win+r'); Start-Sleep 1.5
    Step 'type cmd' @('desktop', 'type', 'cmd')
    Step 'key enter' @('desktop', 'key', 'enter'); Start-Sleep 2.5
    Step 'windows (cmd open)' @('desktop', 'windows') { $r.Out -match 'cmd\.exe' }
    $r = "echo héllo from wsb-bridge`nver`n" | & $Bin desktop type --stdin 2>&1 | ForEach-Object { "$_" } | Out-String
    "INFO type --stdin: $($r.Trim())"; Start-Sleep 1
    Step 'screenshot jpeg' @('desktop', 'screenshot', '--format', 'jpeg', '-o', "$OutDir\2-cmd.jpg")
    # Drag the cmd window by its title bar (position read from `windows`).
    $w = (Invoke-Bridge @('desktop', 'windows')).Out -split "`n" | Where-Object { $_ -match 'cmd\.exe' } | Select-Object -First 1
    if ($w -match ' (\d+),(\d+) (\d+)x(\d+)') {
        $before = " $($Matches[1]),$($Matches[2]) "
        $x = [int]$Matches[1] + 120; $y = [int]$Matches[2] + 8
        Step 'drag cmd title bar' @('desktop', 'drag', "$x", "$y", "$($x + 400)", "$($y + 100)")
        Step 'cmd window moved' @('desktop', 'windows') { $r.Out -match 'cmd\.exe' -and -not $r.Out.Contains($before) }
    } else { $failures++; 'FAIL cmd window not found' }
    Step 'double-click Recycle Bin' @('desktop', 'click', '20', '15', '--double'); Start-Sleep 2.5
    Step 'activate cmd' @('desktop', 'activate', 'cmd.exe') { $r.Out -match 'activated' }
    Step 'scroll up' @('desktop', 'scroll', '760', '260', '-5')
    Step 'right-click desktop' @('desktop', 'click', '1100', '300', '--button', 'right'); Start-Sleep 0.8
    Step 'screenshot jpeg' @('desktop', 'screenshot', '--format', 'jpeg', '-o', "$OutDir\3-menu.jpg")
    Step 'key esc' @('desktop', 'key', 'esc')
    Step 'click outside the screen is refused' @('desktop', 'click', '5000', '10') { $r.Code -ne 0 -and $r.Out -match 'outside the screen' }

    # Disconnection: the client window is closed (here: its process killed).
    Get-Process WindowsSandboxRemoteSession -ErrorAction SilentlyContinue | Stop-Process -Force
    Start-Sleep 3
    Step 'screenshot while disconnected fails' @('desktop', 'screenshot', '-o', "$OutDir\x.png") { $r.Code -ne 0 -and $r.Out -match 'no input desktop' }
    Step 'status shows the client is gone' @('status') { $r.Out -match 'NOT CONNECTED' }
    Step 'reconnect' @('desktop', 'reconnect') { $r.Code -eq 0 -and $r.Out -match 'desktop available' }
    Step 'windows preserved' @('desktop', 'windows') { $r.Out -match 'cmd\.exe' }
    Step 'screenshot after reconnect' @('desktop', 'screenshot', '--format', 'jpeg', '-o', "$OutDir\4-reconnected.jpg")
    Step 'status' @('status') { $r.Code -eq 0 -and $r.Out -match 'window hidden' }
} finally {
    Step 'stop' @('stop') { $r.Code -eq 0 -and $r.Out -match 'desktop agent shutdown acknowledged' }
}
"screenshots: $OutDir"
"failures: $failures"
exit $failures

