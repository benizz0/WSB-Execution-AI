# Long session, idle and active (issue #10, gap 12).
# Usage: .\tests\sandbox\long-session.ps1 [-Exe path\to\wsb-toolkit.exe]
#        [-Hours 3] [-ActiveMinutes 5] [-IdleMinutes 10] [-Csv FILE]
# Needs no active session: starts one with --desktop and stops it at the
# end. Alternates an active phase (exec, 1 MiB of output, screenshots,
# window lists, without pause) and an idle phase (nothing sent), for
# -Hours in all. At the end of each phase it takes one sample:
#   - time of `exec exit 0` and of one JPEG screenshot;
#   - working set and handle count of the wsb-agent processes in the
#     sandbox;
#   - size of the session folder on the host and transport segment of exec.
# Samples go to -Csv (default: a file in %TEMP%, path printed) and one INFO
# line each. Checks: no operation failed, the last probe answers, stop.
# Drift (first sample against last) is written down, not judged.
# Prints one "=== [PASS|FAIL|INFO]" line per check or measurement.
# Written for Windows PowerShell 5.1.
param(
    [string]$Exe = "$PSScriptRoot\..\..\target\release\wsb-toolkit.exe",
    [double]$Hours = 3,
    [double]$ActiveMinutes = 5,
    [double]$IdleMinutes = 10,
    [string]$Csv = (Join-Path ([IO.Path]::GetTempPath()) ("wsb-long-session-{0:yyyyMMdd-HHmmss}.csv" -f (Get-Date)))
)
$ErrorActionPreference = 'Continue'
# Numbers in the output do not depend on the host language.
[Threading.Thread]::CurrentThread.CurrentCulture = [Globalization.CultureInfo]::InvariantCulture
$Exe = (Resolve-Path $Exe).Path
& $Exe status *> $null
if ($LASTEXITCODE -eq 0) { throw 'a session is already active; stop it first' }

$work = Join-Path ([IO.Path]::GetTempPath()) "wsb-long-session-$PID"
New-Item -ItemType Directory -Force $work | Out-Null

$script:fail = 0
function Check([string]$Label, [bool]$Ok, [string]$Detail = '') {
    $tag = if ($Ok) { 'PASS' } else { $script:fail++; 'FAIL' }
    "=== [$tag] $Label $Detail"
}
function Info([string]$Text) { "=== [INFO] $Text" }
function Run([string[]]$CaseArgs) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $out = & $Exe @CaseArgs 2>&1 | ForEach-Object { "$_" }
    [pscustomobject]@{ Code = $LASTEXITCODE; Out = $out; Ms = $sw.Elapsed.TotalMilliseconds }
}
function Field($r, [string]$Key) {
    ($r.Out | Where-Object { $_ -like "${Key}: *" } | Select-Object -First 1) -replace "^${Key}: ", ''
}
function Show($r) { $r.Out | Select-Object -First 6 | ForEach-Object { "    $_" } }

# exec hands it to powershell.exe -Command, which drops double quotes.
$AgentQuery = 'Get-Process wsb-agent -ErrorAction SilentlyContinue | ForEach-Object { ''agent: {0} {1} {2}'' -f $_.Id, $_.WorkingSet64, $_.HandleCount }'
$shot = Join-Path $work 'shot.jpg'
$script:ops = 0
$script:failed = 0
$script:lastError = ''
function Op([string[]]$CaseArgs, [scriptblock]$Ok = { $r.Code -eq 0 }) {
    $r = Run $CaseArgs
    $script:ops++
    if (-not (& $Ok)) { $script:failed++; $script:lastError = "$($CaseArgs -join ' '): exit=$($r.Code) $(($r.Out | Select-Object -First 2) -join ' ')" }
}

$t0 = Get-Date
function Sample([string]$Phase) {
    $e = Run @('exec', 'exit 0')
    Remove-Item $shot -ErrorAction SilentlyContinue
    $s = Run @('desktop', 'screenshot', '--format', 'jpeg', '-o', $shot)
    $a = Run @('exec', '--shell', 'powershell', $AgentQuery)
    $ws = 0; $handles = 0; $n = 0
    foreach ($l in @($a.Out | Where-Object { $_ -match '^agent: \d+ \d+ \d+$' })) {
        $p = ($l -replace '^agent: ', '') -split ' '
        $ws += [long]$p[1]; $handles += [int]$p[2]; $n++
    }
    $size = (Get-ChildItem -Recurse -Force -File $root -ErrorAction SilentlyContinue | Measure-Object -Sum Length).Sum
    $seg = if ((Field (Run @('status')) 'transport') -match '^segment (\d+),') { [int]$Matches[1] } else { -1 }
    [pscustomobject]@{
        time          = (Get-Date).ToString('s')
        phase         = $Phase
        minutes       = [math]::Round(((Get-Date) - $t0).TotalMinutes, 1)
        ops           = $script:ops
        failed        = $script:failed
        exec_ok       = ($e.Code -eq 0)
        exec_ms       = [math]::Round($e.Ms)
        shot_ok       = ($s.Code -eq 0)
        shot_ms       = [math]::Round($s.Ms)
        agents        = $n
        agent_ws_mb   = [math]::Round($ws / 1MB, 1)
        agent_handles = $handles
        session_mb    = [math]::Round([double]$size / 1MB, 1)
        exec_segment  = $seg
    }
}
function Show-Sample($x) {
    Info ("{0,6} min {1,-6} ops {2} failed {3} | exec {4} ms, screenshot {5} ms | {6} agents {7} MB {8} handles | session {9} MB, exec segment {10}" -f `
            $x.minutes, $x.phase, $x.ops, $x.failed, $x.exec_ms, $x.shot_ms, $x.agents, $x.agent_ws_mb, $x.agent_handles, $x.session_mb, $x.exec_segment)
}

$r = Run @('start', '--desktop')
$root = if ($r.Code -eq 0) { Field $r 'session' } else { '' }
Check 'start --desktop' ($root -ne '') ("exit={0} ({1:N1} s)" -f $r.Code, ($r.Ms / 1000))
if ($root -eq '') { Show $r; exit 1 }
$samples = @()
try {
    $x = Sample 'start'; $samples += $x; Show-Sample $x
    $end = $t0.AddHours($Hours)
    while ((Get-Date) -lt $end) {
        $stop = (Get-Date).AddMinutes($ActiveMinutes)
        if ($stop -gt $end) { $stop = $end }
        while ((Get-Date) -lt $stop) {
            Op @('exec', 'echo active')
            Op @('exec', '--shell', 'powershell', "[Console]::Out.Write('y' * 1048576)") { $r.Code -eq 0 -and (-join $r.Out).Length -eq 1048576 }
            Op @('desktop', 'screenshot', '--format', 'jpeg', '-o', $shot)
            Op @('desktop', 'windows')
        }
        $x = Sample 'active'; $samples += $x; Show-Sample $x
        if ((Get-Date) -ge $end) { break }
        $stop = (Get-Date).AddMinutes($IdleMinutes)
        if ($stop -gt $end) { $stop = $end }
        while ((Get-Date) -lt $stop) { Start-Sleep 5 }
        $x = Sample 'idle'; $samples += $x; Show-Sample $x
    }
    $samples | Export-Csv -NoTypeInformation -Path $Csv
    Info "samples written to $Csv"
    $first = $samples[0]; $last = $samples[-1]
    Info ("over {0} min: exec {1} -> {2} ms, screenshot {3} -> {4} ms, agents {5} -> {6} MB, {7} -> {8} handles, session folder {9} -> {10} MB" -f `
            $last.minutes, $first.exec_ms, $last.exec_ms, $first.shot_ms, $last.shot_ms, $first.agent_ws_mb, $last.agent_ws_mb, `
            $first.agent_handles, $last.agent_handles, $first.session_mb, $last.session_mb)
    Check 'no operation failed during the session' ($script:failed -eq 0) "$script:failed of $script:ops failed $script:lastError"
    $bad = @($samples | Where-Object { -not $_.exec_ok -or -not $_.shot_ok }).Count
    Check 'every sample answered (exec and screenshot)' ($bad -eq 0) "$bad of $($samples.Count) samples failed"
    Check 'both agents still running at the end' ($last.agents -eq 2) "$($last.agents) wsb-agent processes"
} catch {
    # An error of the script itself is a failure, not a silent stop.
    Check 'script ran to the end' $false "$_"
} finally {
    $r = Run @('stop')
    Check 'stop' ($r.Code -eq 0) ("exit={0} ({1:N1} s)" -f $r.Code, ($r.Ms / 1000))
    Check 'session folder removed' (-not (Test-Path $root)) $root
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
"=== $script:fail failure(s)"
exit $script:fail
