# Failure scenarios against a real Windows Sandbox session.
# Usage: .\tests\sandbox\robustness.ps1 [-Exe path\to\wsb-toolkit.exe]
# Each scenario starts its own session and stops it at the end.
param([string]$Exe = "$PSScriptRoot\..\..\target\release\wsb-toolkit.exe")
$ErrorActionPreference = 'Continue'
$Exe = (Resolve-Path $Exe).Path

function Start-Session([string[]]$Extra) {
    & $Exe status *> $null
    if ($LASTEXITCODE -eq 0) { & $Exe stop *> $null }
    $out = & $Exe start @Extra 2>&1 | ForEach-Object { "$_" }
    if ($LASTEXITCODE -ne 0) { throw "start failed: $out" }
    ($out | Select-String '^session: (.*)$').Matches[0].Groups[1].Value
}

function Show([string]$Label, [bool]$Ok, [string]$Detail) {
    $s = if ($Ok) { 'PASS' } else { 'FAIL' }
    "=== [$s] $Label - $Detail"
}

# 1. Agent crash: a command kills the agent from inside the sandbox; the CLI
#    must give up with exit code 125 after the peer-silence limit (20 s).
$null = Start-Session @()
$sw = [Diagnostics.Stopwatch]::StartNew()
$p = Start-Process -FilePath $Exe -ArgumentList 'exec', '"ping -n 120 127.0.0.1 >nul"' -NoNewWindow -PassThru `
    -RedirectStandardError "$env:TEMP\wsbb-rob-err.txt"
# Windows PowerShell 5.1 only reports ExitCode if the handle was opened
# before the process exits.
$null = $p.Handle
Start-Sleep 2
& $Exe exec 'taskkill /F /IM wsb-agent.exe' *> $null
$p.WaitForExit(60000) | Out-Null
$err = (Get-Content "$env:TEMP\wsbb-rob-err.txt" -Raw)
Show 'agent crash' ($p.ExitCode -eq 125) "exit=$($p.ExitCode) after $([math]::Round($sw.Elapsed.TotalSeconds,1)) s; $($err.Trim())"
$t = Measure-Command { & $Exe stop 2>&1 | Out-Null }
Show 'stop after agent crash' ($LASTEXITCODE -eq 0) "exit=$LASTEXITCODE in $([math]::Round($t.TotalSeconds,1)) s"

# 2. Client crash: the CLI is killed; the agent must kill the remote process
#    after --client-timeout (here 5 s) and keep serving.
$root = Start-Session @('--client-timeout', '5')
$p = Start-Process -FilePath $Exe -ArgumentList 'exec', '"ping -n 120 127.0.0.1 >nul"' -NoNewWindow -PassThru
Start-Sleep 2
Stop-Process -Id $p.Id -Force
$sw = [Diagnostics.Stopwatch]::StartNew()
$log = ''
while ($sw.Elapsed.TotalSeconds -lt 30) {
    $log = Get-Content "$root\rx\agent.log" -Raw -ErrorAction SilentlyContinue
    if ($log -match 'client lost') { break }
    Start-Sleep -Milliseconds 250
}
Show 'client crash' ($log -match 'client lost') "detected $([math]::Round($sw.Elapsed.TotalSeconds,1)) s after the kill"
& $Exe exec 'exit 3' *> $null
Show 'session usable after client crash' ($LASTEXITCODE -eq 3) "exit=$LASTEXITCODE"
& $Exe stop *> $null

# 3. Transport files full: 64 KiB files; a large output goes on in new
#    transport segments (issue #6) and arrives whole. (The limit is now only
#    reported when no segment comes within 15 s: unit-tested in the agent.)
$null = Start-Session @('--max-file-size', '65536')
$out = & $Exe exec --shell powershell "[Console]::Out.Write('y' * 300000)" 2> "$env:TEMP\wsbb-rob-err.txt"
$code = $LASTEXITCODE
$err = (Get-Content "$env:TEMP\wsbb-rob-err.txt" -Raw)
$text = -join $out
Show 'output past the transport file size' ($code -eq 0 -and $text.Length -eq 300000 -and $text.Replace('y', '').Length -eq 0) "exit=$code, stdout=$($text.Length) chars; $("$err".Trim())"
$t = Measure-Command { & $Exe stop 2>&1 | Out-Null }
Show 'stop after transport rotations' ($LASTEXITCODE -eq 0) "exit=$LASTEXITCODE in $([math]::Round($t.TotalSeconds,1)) s"
