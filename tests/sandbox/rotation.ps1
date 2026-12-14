# Transport segment rotation in a real Windows Sandbox session (issue #6).
# Usage: .\tests\sandbox\rotation.ps1 [-Exe path\to\wsb-toolkit.exe] [-OutputMiB 8]
# Needs no active session: starts its own with 1 MiB transport files, so
# that a few MiB of output or input force many rotations, prints one
# PASS/FAIL line per check, then stops it.
# Written for Windows PowerShell 5.1.
param(
    [string]$Exe = "$PSScriptRoot\..\..\target\release\wsb-toolkit.exe",
    [int]$OutputMiB = 8
)
$ErrorActionPreference = 'Continue'
$Exe = (Resolve-Path $Exe).Path
& $Exe status *> $null
if ($LASTEXITCODE -eq 0) { throw 'a session is already active; stop it first' }

$work = Join-Path ([IO.Path]::GetTempPath()) "wsb-rotation-$PID"
New-Item -ItemType Directory -Force $work | Out-Null
$fileSize = 1048576

$script:fail = 0
function Check([string]$Label, [bool]$Ok, [string]$Detail = '') {
    $tag = if ($Ok) { 'PASS' } else { $script:fail++; 'FAIL' }
    "=== [$tag] $Label $Detail"
}
function Run([string[]]$CaseArgs) {
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $out = & $Exe @CaseArgs 2>&1 | ForEach-Object { "$_" }
    [pscustomobject]@{ Code = $LASTEXITCODE; Out = $out; Secs = [math]::Round($sw.Elapsed.TotalSeconds, 2) }
}
function Field($r, [string]$Key) {
    ($r.Out | Where-Object { $_ -like "${Key}: *" } | Select-Object -First 1) -replace "^${Key}: ", ''
}
function Show($r) { $r.Out | Select-Object -First 10 | ForEach-Object { "    $_" } }
# Run one exec with its stdout in a file (bytes kept as they are).
function Start-Exec([string]$Name, [string[]]$ExecArgs, [string]$StdinFile = '') {
    $out = Join-Path $work "$Name.out"
    $err = Join-Path $work "$Name.err"
    $quoted = $ExecArgs | ForEach-Object { '"' + ($_ -replace '"', '\"') + '"' }
    $p = @{
        FilePath               = $Exe
        ArgumentList           = @('exec') + $quoted
        RedirectStandardOutput = $out
        RedirectStandardError  = $err
        NoNewWindow            = $true
        PassThru               = $true
    }
    if ($StdinFile) { $p.RedirectStandardInput = $StdinFile }
    $proc = Start-Process @p
    # Windows PowerShell 5.1 only reports ExitCode if the handle was read
    # while the process ran.
    $null = $proc.Handle
    [pscustomobject]@{ Proc = $proc; Out = $out; Err = $err }
}
function Wait-Exec($e, [int]$Seconds = 300) {
    if (-not $e.Proc.WaitForExit($Seconds * 1000)) { $e.Proc.Kill(); return -1 }
    $e.Proc.ExitCode
}
function Segment {
    $s = Field (Run @('status')) 'transport'
    if ($s -match '^segment (\d+),') { [int]$Matches[1] } else { -1 }
}
function AgentLog { Get-Content -Raw -ErrorAction SilentlyContinue (Join-Path $root 'rx\agent.log') }
function Switches([string]$Direction) {
    ([regex]::Matches((AgentLog), "$Direction switched to segment (\d+)") | ForEach-Object { [int]$_.Groups[1].Value })
}

$r = Run @('start', '--max-file-size', "$fileSize")
Check 'start with 1 MiB transport files' ($r.Code -eq 0) "($($r.Secs) s)"
Show $r
if ($r.Code -ne 0) { exit 1 }
$root = Field $r 'session'

# 1. Output of several times the file size, in one exec.
$bytes = $OutputMiB * 1MB
$e = Start-Exec 'output' @('--shell', 'powershell', "[Console]::Out.Write('y' * $bytes)")
$sw = [Diagnostics.Stopwatch]::StartNew()
$code = Wait-Exec $e
$secs = [math]::Round($sw.Elapsed.TotalSeconds, 1)
$data = [IO.File]::ReadAllBytes($e.Out)
$allY = [Text.Encoding]::ASCII.GetString($data).Replace('y', '').Length -eq 0
Check "$OutputMiB MiB of output through 1 MiB files" ($code -eq 0 -and $data.Length -eq $bytes -and $allY) "exit=$code, $($data.Length) bytes in $secs s; $(Get-Content -Raw $e.Err)"
$seg = Segment
$minSeg = [math]::Floor($bytes / $fileSize)
Check 'status shows the transport moved to later segments' ($seg -ge $minSeg) "segment $seg (at least $minSeg expected)"
Start-Sleep -Milliseconds 500
$g2h = @(Switches 'guest-to-host')
$h2g = @(Switches 'host-to-guest')
$inOrder = ($g2h.Count -gt 0) -and (($g2h -join ',') -eq ((1..$g2h.Count) -join ',')) -and (($h2g -join ',') -eq ((1..$h2g.Count) -join ','))
Check 'agent switched segments in order, both directions' ($inOrder -and $g2h.Count -eq $h2g.Count) "guest-to-host 1..$($g2h.Count), host-to-guest 1..$($h2g.Count)"
$files = @(Get-ChildItem (Join-Path $root 'tx'), (Join-Path $root 'rx') -Filter 'stream*.bin' | ForEach-Object { $_.Name })
Check 'left segments are deleted' ($files.Count -le 4 -and -not ($files -contains 'stream.bin')) ($files -join ', ')
$r = Run @('exec', 'exit 3')
Check 'session usable after the rotations' ($r.Code -eq 3) "exit=$($r.Code)"

# 2. Input of several times the file size: host-to-guest rotations.
$in = Join-Path $work 'input.txt'
$line = ('z' * 998) + "`r`n"
$lines = 3 * 1024
[IO.File]::WriteAllText($in, ($line * $lines))
$before = @(Switches 'host-to-guest').Count
$e = Start-Exec 'input' @('--stdin', '--shell', 'powershell', '$n=0; while(($l=[Console]::In.ReadLine()) -ne $null){$n+=$l.Length}; $n') $in
$code = Wait-Exec $e
$got = (Get-Content -Raw $e.Out).Trim()
$after = @(Switches 'host-to-guest').Count
Check '3 MiB of stdin through 1 MiB files' ($code -eq 0 -and $got -eq "$(998 * $lines)") "exit=$code, read $got characters; $(Get-Content -Raw $e.Err)"
Check 'stdin moved the host-to-guest file to new segments' ($after - $before -ge 2) "$($after - $before) rotations"

# 3. Concurrent clients reading the same rotating stream.
$size = 2 * 1MB
$jobs = 0..3 | ForEach-Object { Start-Exec "client$_" @('--shell', 'powershell', "[Console]::Out.Write('$_' * $size)") }
$ok = 0
foreach ($i in 0..3) {
    $code = Wait-Exec $jobs[$i]
    $data = [IO.File]::ReadAllBytes($jobs[$i].Out)
    $same = [Text.Encoding]::ASCII.GetString($data).Replace("$i", '').Length -eq 0
    if ($code -eq 0 -and $data.Length -eq $size -and $same) { $ok++ }
    else { "    client ${i}: exit=$code, $($data.Length) bytes; $(Get-Content -Raw $jobs[$i].Err)" }
}
Check 'four concurrent clients get their whole output' ($ok -eq 4) "$ok / 4"

$r = Run @('stop')
Check 'stop' ($r.Code -eq 0) "($($r.Secs) s)"
Check 'session folder removed' (-not (Test-Path $root)) $root
Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
"=== $script:fail failure(s)"
exit $script:fail
