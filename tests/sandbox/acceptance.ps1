# Acceptance scenarios against a real Windows Sandbox session.
# Usage: .\tests\sandbox\acceptance.ps1 [-Exe path\to\wsb-toolkit.exe] [-KeepSession]
# Starts a session (unless one is active), runs the scenarios, prints the
# exit code and duration of each one, then stops the session.
param(
    [string]$Exe = "$PSScriptRoot\..\..\target\release\wsb-toolkit.exe",
    [switch]$KeepSession
)
$ErrorActionPreference = 'Continue'
$Exe = (Resolve-Path $Exe).Path

function Invoke-Case([string]$Label, [int]$Expected, [string[]]$CaseArgs) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $out = & $Exe @CaseArgs 2>&1 | ForEach-Object { "$_" }
    $code = $LASTEXITCODE
    $ok = if ($Expected -lt 0 -or $code -eq $Expected) { 'PASS' } else { 'FAIL' }
    "=== [$ok] $Label (exit=$code, expected=$Expected, $([math]::Round($sw.Elapsed.TotalSeconds, 2)) s)"
    $out | Select-Object -First 15 | ForEach-Object { "    $_" }
}

& $Exe status *> $null
if ($LASTEXITCODE -ne 0) { Invoke-Case 'start' 0 @('start') }
Invoke-Case 'status' 0 @('status')
Invoke-Case 'whoami' 0 @('exec', 'whoami')
Invoke-Case 'hostname' 0 @('exec', 'hostname')
Invoke-Case 'dir C:\' 0 @('exec', 'dir C:\')
Invoke-Case 'stdout/stderr' 0 @('exec', 'echo out& echo err 1>&2')
Invoke-Case 'exit 42' 42 @('exec', 'exit 42')
Invoke-Case 'powershell exit 7' 7 @('exec', '--shell', 'powershell', 'exit 7')
Invoke-Case 'direct' 0 @('exec', '--direct', 'cmd.exe', '/c', 'echo', 'direct')
Invoke-Case 'spawn failure' 127 @('exec', '--direct', 'no-such-program.exe')
Invoke-Case 'timeout 2' 124 @('exec', '--timeout', '2', 'ping -n 30 127.0.0.1')

# Streaming: each line must appear about one second after the previous one.
"=== streaming (timestamps on arrival)"
$sw = [Diagnostics.Stopwatch]::StartNew()
& $Exe exec --shell powershell '1..10 | % { $_; Start-Sleep 1 }' 2>&1 |
    ForEach-Object { "    t=$([math]::Round($sw.Elapsed.TotalSeconds, 2))s  $_" }
"    exit=$LASTEXITCODE"

# Network must be disabled inside the sandbox.
Invoke-Case 'network disabled (adapters with IPv4 except loopback)' 0 @(
    'exec', '--shell', 'powershell',
    "(Get-NetIPAddress -AddressFamily IPv4 | ? IPAddress -ne '127.0.0.1' | Measure-Object).Count")
Invoke-Case 'network disabled (ping 1.1.1.1, expected failure)' 1 @('exec', 'ping -n 1 -w 1000 1.1.1.1')

if (-not $KeepSession) {
    Invoke-Case 'stop' 0 @('stop')
    Invoke-Case 'status after stop' 1 @('status')
}
