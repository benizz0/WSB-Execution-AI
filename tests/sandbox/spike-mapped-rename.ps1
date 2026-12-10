# Spike (issue #4): which renames and moves work on the host side of a
# folder mapped read-only while the sandbox runs. Starts a session with one
# --map-ro folder, tries each case (2 s of retries), prints what the guest
# sees, tries a guest rename in C:\bridge\rx, then stops the session.
# Usage: .\tests\sandbox\spike-mapped-rename.ps1 [-Exe path\to\wsb-toolkit.exe]
# Needs no active session.
param([string]$Exe = "$PSScriptRoot\..\..\tools\bin\wsb-toolkit.exe")
$ErrorActionPreference = 'Stop'
function Try-Move($label, $from, $to) {
    $sw = [Diagnostics.Stopwatch]::StartNew(); $n = 0; $err = ''
    while ($sw.ElapsedMilliseconds -lt 2000) {
        $n++
        try { [IO.File]::Move($from, $to); "{0,-60} ok (attempts {1})" -f $label, $n; return }
        catch { $err = $_.Exception.InnerException.HResult; Start-Sleep -Milliseconds 20 }
    }
    "{0,-60} FAILED after 2 s, HRESULT 0x{1:X8}" -f $label, $err
}
function Try-MoveDir($label, $from, $to) {
    try { [IO.Directory]::Move($from, $to); "{0,-60} ok" -f $label } catch { "{0,-60} FAILED 0x{1:X8}" -f $label, $_.Exception.InnerException.HResult }
}
# Work folders: not under %LOCALAPPDATA% (wsb.exe cannot map folders there,
# see core/src/host/sandbox.rs, and the default %TEMP% is there), and not
# under the bridge home (start refuses mappings that overlap it).
$workBase = if ($env:WSB_SPIKE_DIR) { $env:WSB_SPIKE_DIR } else { Join-Path $env:USERPROFILE '.wsb-spikes' }
function Start-Session([string[]]$StartArgs) {
    & $Exe status *> $null
    if ($LASTEXITCODE -eq 0) { throw 'a session is already active; stop it first' }
    $o = & $Exe start @StartArgs 2>&1 | ForEach-Object { "$_" }
    $code = $LASTEXITCODE
    $o | ForEach-Object { Write-Host $_ }
    if ($code -ne 0) { throw "start failed ($code)" }
    $line = $o | Where-Object { $_ -match '^session: (.+)$' } | Select-Object -First 1
    if (-not $line) { throw 'start did not print the session folder' }
    ($line -replace '^session: ', '').Trim()
}
$root = Join-Path $workBase "rename-$PID"
$data = Join-Path $root 'spkdata'; $stage = Join-Path $root 'staging'
New-Item -ItemType Directory -Force $data, $stage | Out-Null
$b = New-Object byte[] 4096
[IO.File]::WriteAllBytes((Join-Path $data 'pre.bin'), $b)
Try-Move 'before start: rename in folder to be mapped' (Join-Path $data 'pre.bin') (Join-Path $data 'pre2.bin')
[IO.File]::WriteAllBytes((Join-Path $data 'old.bin'), $b)
try { $sessDir = Start-Session @('--map-ro', $data) }
catch { Remove-Item -Recurse -Force $root -ErrorAction SilentlyContinue; throw }
# Only now does the session belong to this script: stop it in finally.
try {
    $rx = Join-Path $sessDir 'rx'
    [IO.File]::WriteAllBytes((Join-Path $data 'a.tmp'), $b)
    Try-Move 'running: rename new file in mapped RO root' (Join-Path $data 'a.tmp') (Join-Path $data 'a.bin')
    Try-Move 'running: rename file created before start' (Join-Path $data 'old.bin') (Join-Path $data 'old2.bin')
    New-Item -ItemType Directory (Join-Path $data 'sub') | Out-Null
    [IO.File]::WriteAllBytes((Join-Path $data 'sub\b.tmp'), $b)
    Try-Move 'running: rename in subfolder created after start' (Join-Path $data 'sub\b.tmp') (Join-Path $data 'sub\b.bin')
    [IO.File]::WriteAllBytes((Join-Path $stage 'c.bin'), $b)
    Try-Move 'running: move from unmapped staging into mapped root' (Join-Path $stage 'c.bin') (Join-Path $data 'c.bin')
    [IO.File]::WriteAllBytes((Join-Path $stage 'd.bin'), $b)
    Try-Move 'running: move from staging into mapped subfolder' (Join-Path $stage 'd.bin') (Join-Path $data 'sub\d.bin')
    [IO.File]::WriteAllBytes((Join-Path $data 'e.bin'), $b)
    Try-Move 'running: move from mapped root out to staging' (Join-Path $data 'e.bin') (Join-Path $stage 'e.bin')
    New-Item -ItemType Directory (Join-Path $stage 'dirin') | Out-Null
    [IO.File]::WriteAllBytes((Join-Path $stage 'dirin\f.bin'), $b)
    Try-MoveDir 'running: move a whole folder from staging into mapped root' (Join-Path $stage 'dirin') (Join-Path $data 'dirin')
    [IO.File]::WriteAllBytes((Join-Path $rx 'g.tmp'), $b)
    Try-Move 'running: host rename in session rx (RW mapping)' (Join-Path $rx 'g.tmp') (Join-Path $rx 'g.bin')
    Remove-Item (Join-Path $rx 'g.*') -ErrorAction SilentlyContinue
    $seen = & $Exe exec --shell powershell 'Get-ChildItem -Recurse C:\bridge\in\spkdata | % { $_.FullName + " " + $_.Length }'
    'guest sees:'; $seen | ForEach-Object { "    $_" }
    $g = & $Exe exec --shell powershell 'New-Item -ItemType Directory C:\bridge\rx\spk | Out-Null; [IO.File]::WriteAllBytes("C:\bridge\rx\spk\h.tmp", (New-Object byte[] 4096)); try { [IO.File]::Move("C:\bridge\rx\spk\h.tmp", "C:\bridge\rx\spk\h.bin"); "guest rename in rx: ok" } catch { "guest rename in rx: FAILED " + $_.Exception.InnerException.HResult }; Remove-Item -Recurse C:\bridge\rx\spk'
    $g
} finally {
    & $Exe stop | Out-Null
}
Try-Move 'after stop: rename the new file left in the mapped folder' (Join-Path $data 'a.tmp') (Join-Path $data 'a-after.bin')
Remove-Item -Recurse -Force $root -ErrorAction SilentlyContinue
