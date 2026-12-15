# Repeated start / exec / stop against a real Windows Sandbox (issue #50).
# Usage: .\tests\sandbox\start-loop.ps1 [-Exe path\to\wsb-toolkit.exe]
#        [-Count 200] [-PauseAfterStop 0]
# Now and then the agent did not answer the handshake although the sandbox
# was up, mostly right after a stop. Each round starts a session, runs
# `exit 0`, and stops it; -PauseAfterStop waits that many seconds after
# each stop (0: start again at once, the case seen in #50).
# Prints a line for each round that failed or needed the agent launched
# again, then one PASS/FAIL line per check. A failed start, and one that
# needed the agent launched again, keeps its logs in
# <bridge home>\failed-starts (the path is in the round's line).
# Needs no active session. Lasts about 15 s per round.
# Written for Windows PowerShell 5.1.
param(
    [string]$Exe = "$PSScriptRoot\..\..\target\release\wsb-toolkit.exe",
    [int]$Count = 200,
    [int]$PauseAfterStop = 0
)
$ErrorActionPreference = 'Continue'
$Exe = (Resolve-Path $Exe).Path
& $Exe status *> $null
if ($LASTEXITCODE -eq 0) { throw 'a session is already active; stop it first' }

$script:fail = 0
function Check([string]$Label, [bool]$Ok, [string]$Detail = '') {
    $tag = if ($Ok) { 'PASS' } else { $script:fail++; 'FAIL' }
    "=== [$tag] $Label $Detail"
}
function Run([string[]]$CaseArgs) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $out = & $Exe @CaseArgs 2>&1 | ForEach-Object { "$_" }
    [pscustomobject]@{ Code = $LASTEXITCODE; Out = $out; Secs = [math]::Round($sw.Elapsed.TotalSeconds, 1) }
}

$failedStarts = 0
$relaunched = 0
$execFailed = 0
$stopFailed = 0
$startSecs = @()
for ($i = 1; $i -le $Count; $i++) {
    $s = Run @('start')
    $again = @($s.Out | Where-Object { $_ -match 'launching it again' }).Count
    if ($s.Code -ne 0) {
        $failedStarts++
        $kept = ($s.Out | ForEach-Object {
                if ($_ -match 'logs of the failed start kept in (.*)$') { $Matches[1] }
            } | Select-Object -First 1)
        $last = ($s.Out | Select-Object -Last 1)
        "round ${i}: start FAILED after $($s.Secs) s ($again relaunch(es)); $last; logs: $kept"
        # A failed start cleans up after itself; make sure before the next round.
        & $Exe stop *> $null
    } else {
        $startSecs += $s.Secs
        if ($again -gt 0) {
            $relaunched++
            $kept = ($s.Out | ForEach-Object {
                    if ($_ -match 'answered after \d+ launches; logs kept in (.*)$') { $Matches[1] }
                } | Select-Object -First 1)
            "round ${i}: start ok after $($s.Secs) s with $again relaunch(es) of the agent; logs: $kept"
        }
        $e = Run @('exec', 'exit 0')
        if ($e.Code -ne 0) {
            $execFailed++
            "round ${i}: exec exit=$($e.Code): $($e.Out | Select-Object -Last 1)"
        }
        $t = Run @('stop')
        if ($t.Code -ne 0) {
            $stopFailed++
            "round ${i}: stop exit=$($t.Code): $($t.Out | Select-Object -Last 1)"
        }
    }
    if ($PauseAfterStop -gt 0) { Start-Sleep -Seconds $PauseAfterStop }
    if ($i % 10 -eq 0) {
        Write-Host "... $i/$Count rounds, $failedStarts failed start(s), $relaunched with relaunch"
    }
}

$avg = if ($startSecs.Count) { [math]::Round(($startSecs | Measure-Object -Average).Average, 1) } else { 0 }
$max = if ($startSecs.Count) { ($startSecs | Measure-Object -Maximum).Maximum } else { 0 }
"rounds: $Count, pause after stop: $PauseAfterStop s, successful start: average $avg s, max $max s"
Check 'every start succeeded' ($failedStarts -eq 0) "($failedStarts failed of $Count)"
Check 'agent launched again' $true "($relaunched start(s) of $Count needed it)"
Check 'every exec succeeded' ($execFailed -eq 0) "($execFailed failed)"
Check 'every stop succeeded' ($stopFailed -eq 0) "($stopFailed failed)"
exit $script:fail
