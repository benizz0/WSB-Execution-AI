# Host lock and host sleep during a session (issue #10, gap 12).
# Usage: .\tests\sandbox\host-power.ps1 [-Exe path\to\wsb-toolkit.exe]
#        [-Scenario lock,sleep] [-WaitMinutes 10] [-NonInteractive]
# Needs no active session: starts one with --desktop and stops it at the
# end. Needs a person at the host:
#   - lock: the script locks the host itself (LockWorkStation) and probes
#     the session while it is locked; the person unlocks it, the script
#     goes on alone once the lock screen is gone;
#   - sleep: the person puts the host to sleep, wakes it and signs in; the
#     script notices the gap in its own clock and goes on alone.
# With -NonInteractive both scenarios are skipped (nobody to unlock).
# Each probe runs exec, desktop info, a screenshot and status. After the
# lock or the sleep, exec is retried for up to 60 s and the time to the
# first success is written down; if the desktop does not answer,
# `desktop reconnect` is tried once.
# Prints one "=== [PASS|FAIL|INFO|SKIP]" line per check or measurement.
# Written for Windows PowerShell 5.1.
param(
    [string]$Exe = "$PSScriptRoot\..\..\target\release\wsb-toolkit.exe",
    [ValidateSet('lock', 'sleep')]
    [string[]]$Scenario = @('lock', 'sleep'),
    [double]$WaitMinutes = 10,
    [switch]$NonInteractive
)
$ErrorActionPreference = 'Continue'
# Numbers in the output do not depend on the host language.
[Threading.Thread]::CurrentThread.CurrentCulture = [Globalization.CultureInfo]::InvariantCulture
$Exe = (Resolve-Path $Exe).Path
& $Exe status *> $null
if ($LASTEXITCODE -eq 0) { throw 'a session is already active; stop it first' }

$work = Join-Path ([IO.Path]::GetTempPath()) "wsb-host-power-$PID"
New-Item -ItemType Directory -Force $work | Out-Null
Add-Type -Namespace WsbPower -Name User32 -MemberDefinition '[DllImport("user32.dll")] public static extern bool LockWorkStation();'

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
function Locked { $null -ne (Get-Process LogonUI -ErrorAction SilentlyContinue) }
function Wait-Until([scriptblock]$Cond, [double]$Seconds) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.Elapsed.TotalSeconds -lt $Seconds) {
        if (& $Cond) { return $true }
        Start-Sleep -Milliseconds 500
    }
    & $Cond
}

# One probe of the session. With -Strict every step is a check; without
# it (host still locked) the desktop steps are only written down.
function Probe([string]$When, [switch]$Strict, [switch]$Retry) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $r = Run @('exec', 'exit 0')
    if ($Retry) {
        while ($r.Code -ne 0 -and $sw.Elapsed.TotalSeconds -lt 60) { Start-Sleep 2; $r = Run @('exec', 'exit 0') }
    }
    Check "exec $When" ($r.Code -eq 0) ("exit={0}, first success after {1:N1} s" -f $r.Code, $sw.Elapsed.TotalSeconds)
    if ($r.Code -ne 0) { Show $r }

    $f = Join-Path $work 'probe.jpg'
    Remove-Item $f -ErrorAction SilentlyContinue
    $i = Run @('desktop', 'info')
    $s = Run @('desktop', 'screenshot', '--format', 'jpeg', '-o', $f)
    $ok = $i.Code -eq 0 -and $s.Code -eq 0 -and (Test-Path $f)
    $detail = "info exit=$($i.Code), input desktop $((Field $i 'input desktop').Trim()); screenshot exit=$($s.Code)"
    if (-not $ok -and $Strict) {
        Info "desktop $When before reconnect: $detail $(($s.Out | Select-Object -First 1) -join '')"
        $c = Run @('desktop', 'reconnect')
        Info ("desktop reconnect {0}: exit={1} {2}" -f $When, $c.Code, (($c.Out | Select-Object -Last 1) -join ''))
        $i = Run @('desktop', 'info')
        $s = Run @('desktop', 'screenshot', '--format', 'jpeg', '-o', $f)
        $ok = $i.Code -eq 0 -and $s.Code -eq 0 -and (Test-Path $f)
        $detail = "after reconnect: info exit=$($i.Code), screenshot exit=$($s.Code)"
    }
    if ($Strict) { Check "desktop info and screenshot $When" $ok $detail } else { Info "desktop $When`: $detail" }

    $st = Run @('status')
    $line = (Field $st 'desktop client').Trim()
    if ($Strict) { Check "status $When" ($st.Code -eq 0) "exit=$($st.Code), client $line" } else { Info "status $When`: exit=$($st.Code), client $line" }
}

$r = Run @('start', '--desktop')
$root = if ($r.Code -eq 0) { Field $r 'session' } else { '' }
Check 'start --desktop' ($root -ne '') ("exit={0} ({1:N1} s)" -f $r.Code, ($r.Ms / 1000))
if ($root -eq '') { Show $r; exit 1 }
try {
    Probe 'before any power change' -Strict

    if ($Scenario -contains 'lock') {
        if ($NonInteractive) {
            '=== [SKIP] lock: -NonInteractive, nobody to unlock the host'
        } elseif (Locked) {
            '=== [SKIP] lock: the lock screen is already shown'
        } else {
            ''
            'LOCK: the host locks in 5 s. Unlock it after about 30 s; the script goes on alone.'
            Start-Sleep 5
            $t0 = Get-Date
            [void][WsbPower.User32]::LockWorkStation()
            Check 'host locked' (Wait-Until { Locked } 15) ''
            Start-Sleep 10
            Probe 'while the host is locked'
            $unlocked = Wait-Until { -not (Locked) } ($WaitMinutes * 60)
            Check 'host unlocked' $unlocked ("locked for {0:N0} s" -f ((Get-Date) - $t0).TotalSeconds)
            Start-Sleep 3
            Probe 'after unlock' -Strict -Retry
        }
    }

    if ($Scenario -contains 'sleep') {
        if ($NonInteractive) {
            '=== [SKIP] sleep: -NonInteractive, nobody to put the host to sleep'
        } else {
            ''
            "SLEEP: put the host to sleep now (Start > Power > Sleep), wait at least one minute,"
            "wake it and sign in. The script notices the resume by itself (up to $WaitMinutes min)."
            $t0 = Get-Date
            $last = Get-Date
            $gap = 0
            while (((Get-Date) - $t0).TotalMinutes -lt $WaitMinutes) {
                Start-Sleep 1
                $now = Get-Date
                $d = ($now - $last).TotalSeconds
                $last = $now
                if ($d -gt 15) { $gap = $d; break }
            }
            Check 'host sleep noticed (gap in the script clock)' ($gap -gt 0) ("gap {0:N0} s" -f $gap)
            if ($gap -gt 0) {
                $null = Wait-Until { -not (Locked) } ($WaitMinutes * 60)
                $ev = Get-WinEvent -FilterHashtable @{ LogName = 'System'; StartTime = $t0; Id = 42, 1, 107 } -ErrorAction SilentlyContinue |
                    Where-Object { $_.ProviderName -match 'Kernel-Power|Power-Troubleshooter' } | Sort-Object TimeCreated
                foreach ($e in $ev) { Info ("host event {0:HH:mm:ss} {1} id {2}" -f $e.TimeCreated, $e.ProviderName, $e.Id) }
                $r = Run @('status')
                Info ("status right after resume: exit={0}, sandbox {1}" -f $r.Code, (Field $r 'sandbox'))
                Start-Sleep 3
                Probe 'after resume' -Strict -Retry
                $log = Get-Content (Join-Path $root 'rx\agent.log') -ErrorAction SilentlyContinue | Select-String 'lost|error|silen' | Select-Object -Last 5
                foreach ($l in $log) { Info "agent.log: $l" }
            }
        }
    }
} catch {
    # An error of the script itself is a failure, not a silent stop.
    Check 'script ran to the end' $false "$_"
} finally {
    $r = Run @('stop')
    Check 'stop' ($r.Code -eq 0) "exit=$($r.Code)"
    Check 'session folder removed' (-not (Test-Path $root)) $root
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
"=== $script:fail failure(s)"
exit $script:fail
