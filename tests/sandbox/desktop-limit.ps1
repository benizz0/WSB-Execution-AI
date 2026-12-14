# Desktop transport limit in a real Windows Sandbox (issue #10, gap 12).
# Usage: .\tests\sandbox\desktop-limit.ps1 [-Exe path\to\wsb-toolkit.exe]
#        [-PocExe path\to\poc\wsb-bridge.exe] [-MaxMinutes 30] [-Workers 8]
# Needs no active session. Every part starts its own session with the
# smallest desktop transport file (16 MiB) and stops it.
#
# 1. Before per-file screenshots (#5): the POC build carried each PNG in the
#    desktop transport file. Screenshots are taken until one fails; the
#    count and the bytes carried are written down. Skipped if the POC build
#    is missing.
# 2. After: the same screenshots go through rx\shots and never fill the
#    transport file.
# 3. The bytes each desktop request writes in both directions are measured,
#    and from them the number of requests before the transport moves to its
#    next segment (#6).
# 4. `desktop info` requests are sent by -Workers clients at once until the
#    desktop transport moves to segment 1 or -MaxMinutes pass; if it moved,
#    the desktop must still answer.
# Prints one "=== [PASS|FAIL|INFO|SKIP]" line per check or measurement.
# Written for Windows PowerShell 5.1.
param(
    [string]$Exe = "$PSScriptRoot\..\..\target\release\wsb-toolkit.exe",
    [string]$PocExe = "$PSScriptRoot\..\..\poc\target\release\wsb-bridge.exe",
    [double]$MaxMinutes = 30,
    [int]$Workers = 8,
    [int]$MaxShots = 200
)
$ErrorActionPreference = 'Continue'
# Numbers in the output do not depend on the host language.
[Threading.Thread]::CurrentThread.CurrentCulture = [Globalization.CultureInfo]::InvariantCulture
$Exe = (Resolve-Path $Exe).Path
& $Exe status *> $null
if ($LASTEXITCODE -eq 0) { throw 'a session is already active; stop it first' }

$Limit = 16777216
$work = Join-Path ([IO.Path]::GetTempPath()) "wsb-desktop-limit-$PID"
New-Item -ItemType Directory -Force $work | Out-Null

$script:fail = 0
function Check([string]$Label, [bool]$Ok, [string]$Detail = '') {
    $tag = if ($Ok) { 'PASS' } else { $script:fail++; 'FAIL' }
    "=== [$tag] $Label $Detail"
}
function Info([string]$Text) { "=== [INFO] $Text" }
function Run([string]$Bin, [string[]]$CaseArgs) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $out = & $Bin @CaseArgs 2>&1 | ForEach-Object { "$_" }
    [pscustomobject]@{ Code = $LASTEXITCODE; Out = $out; Ms = $sw.Elapsed.TotalMilliseconds }
}
function Field($r, [string]$Key) {
    ($r.Out | Where-Object { $_ -like "${Key}: *" } | Select-Object -First 1) -replace "^${Key}: ", ''
}
function Show($r) { $r.Out | Select-Object -First 6 | ForEach-Object { "    $_" } }
# Returns the start result; its session folder is in .Root ('' if it failed).
function Start-Desktop([string]$Bin) {
    $r = Run $Bin @('start', '--desktop', '--desktop-max-file-size', "$Limit")
    $root = if ($r.Code -eq 0) { Field $r 'session' } else { '' }
    $r | Add-Member -NotePropertyName Root -NotePropertyValue $root -PassThru
}
function Show-Start([string]$Bin, $r) {
    Check "start --desktop with a $Limit-byte desktop transport ($(Split-Path -Leaf $Bin))" ($r.Root -ne '') ("exit={0} ({1:N1} s)" -f $r.Code, ($r.Ms / 1000))
    if ($r.Root -eq '') { Show $r }
}
function Stop-Desktop([string]$Bin) {
    $r = Run $Bin @('stop')
    Check "stop ($(Split-Path -Leaf $Bin))" ($r.Code -eq 0) ("exit={0} ({1:N1} s)" -f $r.Code, ($r.Ms / 1000))
}
# PNG screenshots until one fails, 2 x the transport size, or -MaxShots.
function Take-Shots([string]$Bin) {
    $f = Join-Path $work 'shot.png'
    $n = 0; $bytes = 0; $err = ''
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($bytes -lt 2 * $Limit -and $n -lt $MaxShots) {
        Remove-Item $f -ErrorAction SilentlyContinue
        $r = Run $Bin @('desktop', 'screenshot', '-o', $f)
        if ($r.Code -ne 0 -or -not (Test-Path $f)) { $err = ($r.Out -join ' ').Trim(); break }
        $bytes += (Get-Item $f).Length; $n++
    }
    Remove-Item $f -ErrorAction SilentlyContinue
    [pscustomobject]@{ Count = $n; Bytes = $bytes; Error = $err; Secs = [math]::Round($sw.Elapsed.TotalSeconds, 1) }
}
# Committed length of a host-to-guest (log format) transport file.
function Committed([string]$Path) {
    try {
        $fs = [IO.File]::Open($Path, 'Open', 'Read', 'ReadWrite, Delete')
        try {
            $b = New-Object byte[] 16
            if ($fs.Read($b, 0, 16) -ne 16) { return -1 }
            [BitConverter]::ToInt64($b, 8)
        } finally { $fs.Dispose() }
    } catch { -1 }
}
function Appended([string]$Path) {
    $i = New-Object IO.FileInfo $Path
    if ($i.Exists) { $i.Length } else { -1 }
}
# Desktop transport segments past 0 seen so far: from the segment files
# (desktop.N.bin in tx\ or rx\) and from desktop.log ("switched to
# transport segment N"). The log alone is not enough: it is capped at
# 1 MiB and each desktop request adds a line, so later lines are dropped.
function DesktopSwitches([string]$Root) {
    $seen = @(Get-ChildItem (Join-Path $Root 'tx'), (Join-Path $Root 'rx') -Filter 'desktop.*.bin' -ErrorAction SilentlyContinue |
            ForEach-Object { if ($_.Name -match '^desktop\.(\d+)\.bin$') { [int]$Matches[1] } })
    $log = Get-Content -Raw -ErrorAction SilentlyContinue (Join-Path $Root 'rx\desktop.log')
    $seen += @([regex]::Matches("$log", 'switched to (?:transport )?segment (\d+)') | ForEach-Object { [int]$_.Groups[1].Value })
    @($seen | Where-Object { $_ -ge 1 } | Sort-Object -Unique)
}

# 1. Before: the POC build.
if (Test-Path $PocExe) {
    $PocExe = (Resolve-Path $PocExe).Path
    # The POC sometimes reads a desktop frame before it is fully visible
    # ("bad frame magic"), a POC defect apart from the limit: a second
    # session is tried once, and the other failure written down.
    for ($attempt = 1; $attempt -le 2; $attempt++) {
        $start = Start-Desktop $PocExe
        Show-Start $PocExe $start
        if ($start.Root -eq '') { break }
        $s = Take-Shots $PocExe
        $limitHit = $s.Error -match 'transport limit'
        Info ("POC attempt {0}: {1} PNG screenshots, {2:N0} bytes in {3} s; first failure: {4}" -f $attempt, $s.Count, $s.Bytes, $s.Secs, $(if ($s.Error) { $s.Error } else { 'none' }))
        if ($limitHit -or $attempt -eq 2) {
            Check 'POC: the desktop transport file fills up with screenshots' ($limitHit -and $s.Bytes -ge $Limit / 2) ("after {0:N0} bytes, transport limit {1:N0}" -f $s.Bytes, $Limit)
            $r = Run $PocExe @('desktop', 'info')
            Info ("POC: desktop info after the limit: exit={0} {1}" -f $r.Code, (($r.Out | Select-Object -First 2) -join ' | '))
            $r = Run $PocExe @('exec', 'exit 5')
            Check 'POC: exec still works after the desktop limit' ($r.Code -eq 5) "exit=$($r.Code)"
        }
        Stop-Desktop $PocExe
        if ($limitHit) { break }
    }
} else {
    "=== [SKIP] POC build not found ($PocExe): the before-#5 case is not measured"
}

# 2-4. After: the current build.
$start = Start-Desktop $Exe
Show-Start $Exe $start
$root = $start.Root
if ($root -eq '') { Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue; exit 1 }
try {
    $s = Take-Shots $Exe
    Check 'PNG screenshots of twice the transport size go through' ($s.Error -eq '' -and $s.Bytes -ge 2 * $Limit) ("{0} screenshots, {1:N0} bytes in {2} s {3}" -f $s.Count, $s.Bytes, $s.Secs, $s.Error)
    $left = @(Get-ChildItem -Force (Join-Path $root 'rx\shots') -ErrorAction SilentlyContinue)
    Check 'rx\shots empty after the screenshots' ($left.Count -eq 0) "($($left.Count) left)"

    # 3. Bytes per request, in both directions, at segment 0.
    $tx = Join-Path $root 'tx\desktop.bin'
    $rx = Join-Path $root 'rx\desktop.bin'
    $per = @{}
    foreach ($cmd in 'info', 'windows', 'screenshot') {
        $a = if ($cmd -eq 'screenshot') { @('desktop', 'screenshot', '--format', 'jpeg', '-o', (Join-Path $work 'm.jpg')) } else { @('desktop', $cmd) }
        $t0 = Committed $tx; $r0 = Appended $rx
        $n = 30; $bad = 0
        $sw = [Diagnostics.Stopwatch]::StartNew()
        for ($i = 0; $i -lt $n; $i++) { if ((Run $Exe $a).Code -ne 0) { $bad++ } }
        $ms = $sw.Elapsed.TotalMilliseconds / $n
        $h2g = ((Committed $tx) - $t0) / $n
        $g2h = ((Appended $rx) - $r0) / $n
        $per[$cmd] = [pscustomobject]@{ H2G = $h2g; G2H = $g2h; Ms = $ms }
        # The host starts the next segment once one of the two files is half full.
        $toRotate = [math]::Floor(($Limit / 2) / [math]::Max(1, [math]::Max($h2g, $g2h)))
        Info ("desktop {0}: {1:N0} B host->guest, {2:N0} B guest->host per request, {3:N0} ms per call; about {4:N0} such requests fill half a {5:N0}-byte file ({6:N1} h at this rate); {7} failed" -f $cmd, $h2g, $g2h, $ms, $toRotate, $Limit, ($toRotate * $ms / 3600000), $bad)
    }
    Remove-Item (Join-Path $work 'm.jpg') -ErrorAction SilentlyContinue

    # 4. Requests until the desktop transport moves to segment 1. `desktop
    #    info` writes the most bytes per request (measured above); several
    #    clients at once, since one call is mostly process start-up.
    $before = @(DesktopSwitches $root).Count
    $deadline = (Get-Date).AddMinutes($MaxMinutes)
    $flag = Join-Path $work 'stop.flag'
    $loop = {
        param($Bin, $Flag, $Until)
        $n = 0; $bad = 0; $err = ''
        while ((Get-Date) -lt $Until -and -not (Test-Path $Flag)) {
            $out = & $Bin desktop info 2>&1 | ForEach-Object { "$_" }
            if ($LASTEXITCODE -ne 0) { $bad++; $err = ($out -join ' ').Trim() }
            $n++
        }
        [pscustomobject]@{ N = $n; Bad = $bad; Err = $err }
    }
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $jobs = foreach ($i in 1..$Workers) {
        $ps = [powershell]::Create().AddScript($loop).AddArgument($Exe).AddArgument($flag).AddArgument($deadline)
        [pscustomobject]@{ PS = $ps; Handle = $ps.BeginInvoke() }
    }
    while ((Get-Date) -lt $deadline -and @(DesktopSwitches $root).Count -le $before) { Start-Sleep 2 }
    New-Item -ItemType File $flag | Out-Null
    $n = 0; $bad = 0; $lastErr = ''
    foreach ($j in $jobs) {
        foreach ($x in $j.PS.EndInvoke($j.Handle)) {
            $n += $x.N; $bad += $x.Bad
            if ($x.Err) { $lastErr = $x.Err }
        }
        $j.PS.Dispose()
    }
    $switches = @(DesktopSwitches $root)
    $moved = $switches.Count -gt $before
    Check 'no desktop request failed while filling the transport' ($bad -eq 0) "$bad of $n failed $lastErr"
    $asked = ([regex]::Matches("$(Get-Content -Raw -ErrorAction SilentlyContinue (Join-Path $root 'rx\desktop.log'))", 'asking for transport segment')).Count
    Info ("guest-to-host desktop file of segment 0: {0:N0} bytes (the agent asks for the next segment above {1:N0}); requests for a segment in desktop.log (capped at 1 MiB): {2}" -f (Appended $rx), ($Limit / 2), $asked)
    if ($moved) {
        Info ("desktop transport moved to segment {0} after {1:N0} more requests from {2} clients in {3:N0} s" -f ($switches | Measure-Object -Maximum).Maximum, $n, $Workers, $sw.Elapsed.TotalSeconds)
        $f = Join-Path $work 'after.png'
        $r = Run $Exe @('desktop', 'screenshot', '-o', $f)
        Check 'screenshot after the desktop rotation' ($r.Code -eq 0 -and (Test-Path $f)) "exit=$($r.Code)"
        $r = Run $Exe @('desktop', 'windows')
        Check 'windows after the desktop rotation' ($r.Code -eq 0) "exit=$($r.Code)"
        $r = Run $Exe @('status')
        Check 'status after the desktop rotation' ($r.Code -eq 0) "exit=$($r.Code)"
        $files = @(Get-ChildItem (Join-Path $root 'tx'), (Join-Path $root 'rx') -Filter 'desktop*.bin' | ForEach-Object { $_.Name })
        Info ("desktop transport files left: {0}" -f ($files -join ', '))
    } else {
        Info ("desktop transport still in segment 0 after {0:N0} requests from {1} clients in {2:N0} s (-MaxMinutes {3}); see the projection above" -f $n, $Workers, $sw.Elapsed.TotalSeconds, $MaxMinutes)
    }
} catch {
    # An error of the script itself is a failure, not a silent stop.
    Check 'script ran to the end' $false "$_"
} finally {
    Stop-Desktop $Exe
    Check 'session folder removed' (-not (Test-Path $root)) $root
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
"=== $script:fail failure(s)"
exit $script:fail
