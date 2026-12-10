# Spike (issue #4): visibility of files created in a mapped folder while the
# sandbox runs, in both directions.
#
#   h2g: the host creates files in a folder mapped read-only (--map-ro);
#        a guest watcher reports when it sees them.
#   g2h: the guest creates files under C:\bridge\rx\spike (the read-write
#        mapping); a host watcher reports when it sees them.
#
# Cases: small file, large file, rename-after-write, burst of small files in
# a new subfolder, and (h2g) a file re-created under the same name after the
# guest read it.
#
# Times: both sides read GetSystemTimePreciseAsFileTime. The guest clock
# offset is estimated over the exec --stdin channel (NTP-style, minimum
# round trip kept), so every lag carries an error of up to half that round
# trip, reported with the results. Lags are measured from the end of the
# writer's last write (or rename).
#
# Usage: .\tests\sandbox\spike-mapped-files.ps1 [-Exe path\to\wsb-toolkit.exe]
#        [-SmallRuns 20] [-RenameRuns 10] [-RenameMiB 8] [-BigMiB 100]
#        [-BurstCount 1000] [-Out results.txt] [-GuestNoSmbCache]
# Needs no active session; starts one and stops it at the end.
# Host side needs PowerShell 7 (pwsh); the guest side runs on the Windows
# PowerShell 5.1 of the sandbox.
#Requires -Version 7.0
param(
    [string]$Exe = "$PSScriptRoot\..\..\tools\bin\wsb-toolkit.exe",
    [int]$SmallRuns = 20,
    [int]$RenameRuns = 10,
    [int]$RenameMiB = 8,
    [int]$BigMiB = 100,
    [int]$BurstCount = 1000,
    [int]$TimeoutMs = 30000,
    [string]$Out = '',
    # Set the guest SMB client caches (file-not-found, directory, file
    # info) to 0 before the cases, to test whether they cause the h2g lag.
    [switch]$GuestNoSmbCache
)
$ErrorActionPreference = 'Stop'
$Exe = (Resolve-Path $Exe).Path

# --- Code shared by host and guest (Windows PowerShell 5.1 compatible) ----
$common = @'
if (-not ('Spk.Clk' -as [type])) {
    Add-Type -Namespace Spk -Name Clk -MemberDefinition '[DllImport("kernel32.dll")] public static extern void GetSystemTimePreciseAsFileTime(out long t);'
}
function Now { $t = 0L; [Spk.Clk]::GetSystemTimePreciseAsFileTime([ref]$t); $t }
function T($v) { if ($null -eq $v) { '-' } else { "$v" } }

# Deterministic content: a 1 MiB block from System.Random(seed), repeated.
# Seeded System.Random gives the same bytes on .NET Framework and .NET.
function Block([int]$seed, [long]$size) {
    $b = New-Object byte[] ([Math]::Min($size, 1048576))
    (New-Object Random $seed).NextBytes($b)
    , $b
}
function Write-Content([string]$path, [long]$size, [int]$seed) {
    $b = Block $seed $size
    $fs = [IO.File]::Open($path, 'CreateNew', 'Write', 'Read')
    try {
        $left = $size
        while ($left -gt 0) {
            $n = [int][Math]::Min($left, $b.Length)
            $fs.Write($b, 0, $n)
            $left -= $n
        }
    } finally { $fs.Dispose() }
}
function Expected-Sha([long]$size, [int]$seed) {
    $b = Block $seed $size
    $h = [Security.Cryptography.SHA256]::Create()
    $left = $size
    while ($left -gt 0) {
        $n = [int][Math]::Min($left, $b.Length)
        [void]$h.TransformBlock($b, 0, $n, $null, 0)
        $left -= $n
    }
    [void]$h.TransformFinalBlock($b, 0, 0)
    [BitConverter]::ToString($h.Hash).Replace('-', '')
}
# Rename with retries: returns "attempts/ms" (1/0 = first try worked).
function Move-Retry([string]$from, [string]$to) {
    $n = 0; $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($true) {
        $n++
        try { [IO.File]::Move($from, $to); return "$n/$($sw.ElapsedMilliseconds)" }
        catch { if ($sw.ElapsedMilliseconds -gt 10000) { throw } ; Start-Sleep -Milliseconds 2 }
    }
}
function Sha([string]$p) {
    $s = [IO.File]::Open($p, 'Open', 'Read', 'ReadWrite, Delete')
    try {
        $h = [Security.Cryptography.SHA256]::Create()
        [BitConverter]::ToString($h.ComputeHash($s)).Replace('-', '')
    } finally { $s.Dispose() }
}

# Polls one file until it exists, has the expected size and the expected
# SHA-256. Records the first time of each, the distinct sizes seen and how
# many full-size reads had the wrong content.
function Watch-File([string]$p, [long]$size, [string]$sha, [int]$timeoutMs, [scriptblock]$onReady) {
    $tE = $null; $tF = $null; $tO = $null; $mm = 0; $polls = 0; $err = 0
    $sizes = New-Object 'Collections.Generic.List[long]'
    & $onReady
    $sw = [Diagnostics.Stopwatch]::StartNew()
    while ($sw.ElapsedMilliseconds -lt $timeoutMs) {
        $polls++
        $fi = New-Object IO.FileInfo $p
        if (-not $fi.Exists) { continue }
        if ($null -eq $tE) { $tE = Now }
        $len = $fi.Length
        if (($sizes.Count -eq 0 -or $sizes[$sizes.Count - 1] -ne $len) -and $sizes.Count -lt 40) { $sizes.Add($len) }
        if ($len -ne $size) { continue }
        if ($null -eq $tF) { $tF = Now }
        try { $h = Sha $p } catch { $err++; continue }
        if ($h -eq $sha) { $tO = Now; break }
        $mm++
    }
    "exists={0} full={1} ok={2} sizes={3} mismatches={4} errors={5} polls={6}" -f (T $tE), (T $tF), (T $tO), ($sizes -join ','), $mm, $err, $polls
}

# Polls a folder until it holds $count files, then until every file has the
# expected content (file i: Block(seed + i), first $size bytes).
function Watch-Dir([string]$dir, [int]$count, [int]$size, [int]$seed, [int]$timeoutMs, [scriptblock]$onReady) {
    $tFirst = $null; $tAll = $null; $tOk = $null; $polls = 0; $bad = 0
    $want = @{}
    for ($i = 0; $i -lt $count; $i++) {
        $b = Block ($seed + $i) $size
        $want[('f{0:D5}.bin' -f $i)] = [BitConverter]::ToString($b, 0, $size)
    }
    & $onReady
    $sw = [Diagnostics.Stopwatch]::StartNew()
    $okNames = @{}
    while ($sw.ElapsedMilliseconds -lt $timeoutMs) {
        $polls++
        if (-not [IO.Directory]::Exists($dir)) { continue }
        $names = [IO.Directory]::GetFiles($dir)
        if ($names.Length -gt 0 -and $null -eq $tFirst) { $tFirst = Now }
        if ($names.Length -lt $count) { continue }
        if ($null -eq $tAll) { $tAll = Now }
        foreach ($n in $names) {
            $leaf = [IO.Path]::GetFileName($n)
            if ($okNames.ContainsKey($leaf) -or -not $want.ContainsKey($leaf)) { continue }
            try { $got = [BitConverter]::ToString([IO.File]::ReadAllBytes($n)) } catch { continue }
            if ($got -eq $want[$leaf]) { $okNames[$leaf] = 1 } else { $bad++ }
        }
        if ($okNames.Count -eq $count) { $tOk = Now; break }
    }
    "first={0} all={1} ok={2} verified={3}/{4} badreads={5} polls={6}" -f (T $tFirst), (T $tAll), (T $tOk), $okNames.Count, $count, $bad, $polls
}
'@

# --- Guest controller: reads one command per line on stdin -----------------
$guest = @'
$ErrorActionPreference = 'Stop'
. (Join-Path $PSScriptRoot 'common.ps1')
function Say($s) { [Console]::Out.WriteLine($s); [Console]::Out.Flush() }
$ready = { Say 'READY' }
Say 'HELLO'
while ($true) {
    $line = [Console]::In.ReadLine()
    if ($null -eq $line -or $line -eq 'quit') { break }
    $a = $line.Split(' ')
    try {
        switch ($a[0]) {
            'clock' { Say "CLOCK $(Now)" }
            'smbinfo' {
                $c = Get-SmbClientConfiguration
                Say "SMB FileNotFoundCacheLifetime=$($c.FileNotFoundCacheLifetime) DirectoryCacheLifetime=$($c.DirectoryCacheLifetime) FileInfoCacheLifetime=$($c.FileInfoCacheLifetime)"
            }
            'smbnocache' {
                Set-SmbClientConfiguration -FileNotFoundCacheLifetime 0 -DirectoryCacheLifetime 0 -FileInfoCacheLifetime 0 -Force -Confirm:$false
                Say 'SMB set'
            }
            'watch' { Say ('WATCH ' + (Watch-File $a[1] ([long]$a[2]) $a[3] ([int]$a[4]) $ready)) }
            # Same as watch, but the first lookup happens only now: used after
            # the host has already written the file (notify-then-open).
            'check' { Say ('CHECK ' + (Watch-File $a[1] ([long]$a[2]) $a[3] ([int]$a[4]) {})) }
            'watchdir' { Say ('WATCHDIR ' + (Watch-Dir $a[1] ([int]$a[2]) ([int]$a[3]) ([int]$a[4]) ([int]$a[5]) $ready)) }
            'write' {
                # write PATH SIZE SEED direct|rename
                $target = if ($a[4] -eq 'rename') { "$($a[1]).tmp" } else { $a[1] }
                $t0 = Now
                Write-Content $target ([long]$a[2]) ([int]$a[3])
                $mv = if ($a[4] -eq 'rename') { Move-Retry $target $a[1] } else { '-' }
                Say "WRITE start=$t0 end=$(Now) rename=$mv"
            }
            'writedir' {
                # writedir DIR COUNT SIZE SEED
                $t0 = Now
                [void][IO.Directory]::CreateDirectory($a[1])
                for ($i = 0; $i -lt [int]$a[2]; $i++) {
                    Write-Content (Join-Path $a[1] ('f{0:D5}.bin' -f $i)) ([long]$a[3]) ([int]$a[4] + $i)
                }
                Say "WRITE start=$t0 end=$(Now)"
            }
            'deltree' {
                # Only below C:\bridge\rx\spike, never follows links.
                $root = 'C:\bridge\rx\spike'
                if (Test-Path $root) { cmd /c rmdir /s /q $root }
                Say "DELETED $(-not (Test-Path $root))"
            }
            default { Say "ERROR unknown command $($a[0])" }
        }
    } catch { Say "ERROR $($_.Exception.Message)" }
}
'@

. ([scriptblock]::Create($common))

$lines = New-Object 'Collections.Generic.List[string]'
function Log([string]$s) { $lines.Add($s); Write-Host $s }

# --- Folders and session ---------------------------------------------------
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
$root = Join-Path $workBase "files-$PID"
$ctl = Join-Path $root 'spkctl'
$data = Join-Path $root 'spkdata'
New-Item -ItemType Directory -Force $ctl, $data | Out-Null
Set-Content -Path (Join-Path $ctl 'common.ps1') -Value $common -Encoding UTF8
Set-Content -Path (Join-Path $ctl 'guest.ps1') -Value $guest -Encoding UTF8
$gData = 'C:\bridge\in\spkdata'
$gSpike = 'C:\bridge\rx\spike'

$swStart = [Diagnostics.Stopwatch]::StartNew()
try { $sessDir = Start-Session @('--map-ro', $ctl, '--map-ro', $data) }
catch { Remove-Item -Recurse -Force $root -ErrorAction SilentlyContinue; throw }
Log "start: $([math]::Round($swStart.Elapsed.TotalSeconds, 1)) s"

# From here on the session must be stopped whatever fails (see finally).
$proc = $null
try {
$hRx = Join-Path $sessDir 'rx'
$hSpike = Join-Path $hRx 'spike'
if (-not (Test-Path (Join-Path $hRx 'stream.bin'))) { throw "rx folder not found under $sessDir" }

$psi = New-Object Diagnostics.ProcessStartInfo
$psi.FileName = $Exe
foreach ($x in @('exec', '--stdin', '--direct', 'powershell.exe', '-NoProfile', '-NonInteractive',
        '-ExecutionPolicy', 'Bypass', '-File', 'C:\bridge\in\spkctl\guest.ps1')) { $psi.ArgumentList.Add($x) }
$psi.UseShellExecute = $false
$psi.RedirectStandardInput = $true
$psi.RedirectStandardOutput = $true
$proc = [Diagnostics.Process]::Start($psi)
$script:pending = $null
function Recv([int]$ms = 120000) {
    if ($null -eq $script:pending) { $script:pending = $proc.StandardOutput.ReadLineAsync() }
    if (-not $script:pending.Wait($ms)) { throw "no reply from the guest in $ms ms" }
    $r = $script:pending.Result; $script:pending = $null
    if ($null -eq $r) { throw 'guest controller exited' }
    if ($r.StartsWith('ERROR')) { throw "guest: $r" }
    $r
}
function Send([string]$s) { $proc.StandardInput.WriteLine($s); $proc.StandardInput.Flush() }
function Parse([string]$r) {
    $h = @{}
    foreach ($kv in ($r.Split(' ') | Select-Object -Skip 1)) { $p = $kv.Split('=', 2); $h[$p[0]] = $p[1] }
    $h
}

    if ((Recv) -ne 'HELLO') { throw 'unexpected first line from the guest' }
    Send 'smbinfo'; Log "guest $(Recv)"
    if ($GuestNoSmbCache) { Send 'smbnocache'; [void](Recv); Send 'smbinfo'; Log "guest after change: $(Recv)" }

    # --- Clock offset (guest - host), minimum round trip kept -------------
    $best = $null
    for ($i = 0; $i -lt 40; $i++) {
        $t1 = Now; Send 'clock'; $g = [long]((Recv).Split(' ')[1]); $t3 = Now
        $rtt = $t3 - $t1
        if ($null -eq $best -or $rtt -lt $best.rtt) { $best = @{ rtt = $rtt; off = $g - ($t1 + $t3) / 2 } }
    }
    $off = [long]$best.off
    $errMs = [math]::Round($best.rtt / 2 / 10000, 2)
    Log ("clock: guest - host = {0} ms, min round trip {1} ms, so lags are +/- {2} ms" -f [math]::Round($off / 10000, 2), [math]::Round($best.rtt / 10000, 2), $errMs)

    function Ms($t, $ref) { if ($null -eq $t -or $t -eq '-') { $null } else { ([long]$t - $ref) / 10000.0 } }
    $results = New-Object 'Collections.Generic.List[object]'
    function Add-Result($case, $dir, $run, $h, $wEnd, $guestTimes) {
        $conv = if ($guestTimes) { $off } else { 0 }
        $o = [ordered]@{ case = $case; dir = $dir; run = $run }
        foreach ($k in 'exists', 'full', 'ok', 'first', 'all') {
            if ($h.ContainsKey($k)) { $o[$k] = if ($h[$k] -eq '-') { $null } else { Ms ([long]$h[$k] - $conv) $wEnd } }
        }
        foreach ($k in 'sizes', 'mismatches', 'errors', 'verified', 'badreads', 'polls', 'rename') { if ($h.ContainsKey($k)) { $o[$k] = $h[$k] } }
        $results.Add([pscustomobject]$o)
    }

    # --- h2g ---------------------------------------------------------------
    function H2G-File($case, $run, $name, [long]$size, [int]$seed, [bool]$rename) {
        $sha = Expected-Sha $size $seed
        $hp = Join-Path $data $name
        Send "watch $gData\$name $size $sha $TimeoutMs"
        if ((Recv) -ne 'READY') { throw 'guest watcher not ready' }
        $mv = '-'
        if ($rename) { Write-Content "$hp.tmp" $size $seed; $mv = Move-Retry "$hp.tmp" $hp } else { Write-Content $hp $size $seed }
        $wEnd = Now
        $h = Parse (Recv ($TimeoutMs + 60000)); $h['rename'] = $mv
        Add-Result $case 'h2g' $run $h $wEnd $true
    }
    for ($i = 0; $i -lt $SmallRuns; $i++) { H2G-File 'small 4 KiB' $i ("s{0:D3}.bin" -f $i) 4096 (1000 + $i) $false }
    # Rename into the root of a read-only mapping fails while the sandbox
    # runs (sharing violation); record it, then rename inside a subfolder.
    $tmp = Join-Path $data 'root.tmp'; Write-Content $tmp 4096 1
    try { [IO.File]::Move($tmp, (Join-Path $data 'root.bin')); Log 'h2g rename into the mapped root: ok' }
    catch { Log ('h2g rename into the mapped root: FAILED, HRESULT 0x{0:X8}' -f $_.Exception.InnerException.HResult) }
    New-Item -ItemType Directory (Join-Path $data 'pub') | Out-Null
    for ($i = 0; $i -lt $RenameRuns; $i++) { H2G-File "rename $RenameMiB MiB (subfolder)" $i ("pub\r{0:D3}.bin" -f $i) ($RenameMiB * 1MB) (2000 + $i) $true }
    H2G-File "large $BigMiB MiB" 0 'big.bin' ($BigMiB * 1MB) 3000 $false

    # Notify-then-open: the host writes the file first, then tells the guest,
    # which looks the name up for the first time. Lag includes the stdin
    # message delivery.
    function H2G-Notify($case, $run, $name, [long]$size, [int]$seed) {
        $sha = Expected-Sha $size $seed
        $hp = Join-Path $data $name
        $tmp = Join-Path $data ("pub\n{0}.tmp" -f [guid]::NewGuid().ToString('N'))
        Write-Content $tmp $size $seed; $mv = Move-Retry $tmp $hp
        $wEnd = Now
        Send "check $gData\$name $size $sha $TimeoutMs"
        $h = Parse (Recv ($TimeoutMs + 60000)); $h['rename'] = $mv
        Add-Result $case 'h2g' $run $h $wEnd $true
    }
    for ($i = 0; $i -lt $SmallRuns; $i++) { H2G-Notify 'notify-then-open 4 KiB' $i ("pub\n{0:D3}.bin" -f $i) 4096 (6000 + $i) }
    for ($i = 0; $i -lt $RenameRuns; $i++) { H2G-Notify "notify-then-open $RenameMiB MiB" $i ("pub\m{0:D3}.bin" -f $i) ($RenameMiB * 1MB) (7000 + $i) }
    H2G-Notify "notify-then-open $BigMiB MiB" 0 'pub\nbig.bin' ($BigMiB * 1MB) 8000

    # Burst of small files in a new subfolder.
    Send "watchdir $gData\burst $BurstCount 1024 4000 $TimeoutMs"
    if ((Recv) -ne 'READY') { throw 'guest watcher not ready' }
    $bdir = Join-Path $data 'burst'
    New-Item -ItemType Directory $bdir | Out-Null
    for ($i = 0; $i -lt $BurstCount; $i++) { Write-Content (Join-Path $bdir ('f{0:D5}.bin' -f $i)) 1024 (4000 + $i) }
    $wEnd = Now
    Add-Result "burst $BurstCount x 1 KiB" 'h2g' 0 (Parse (Recv ($TimeoutMs + 60000))) $wEnd $true

    # Same name re-created after the guest read the first version (s000.bin).
    Remove-Item (Join-Path $data 's000.bin')
    H2G-File 'recreate same name 4 KiB' 0 's000.bin' 4096 5000 $false

    # --- g2h ---------------------------------------------------------------
    function G2H-File($case, $run, $name, [long]$size, [int]$seed, [string]$mode) {
        $sha = Expected-Sha $size $seed
        $hp = Join-Path $hSpike $name
        $r = Watch-File $hp $size $sha $TimeoutMs { Send "write $gSpike\$name $size $seed $mode" }
        $w = Parse (Recv ($TimeoutMs + 60000))
        $h = Parse "X $r"; $h['rename'] = $w['rename']
        Add-Result $case 'g2h' $run $h ([long]$w['end'] - $off) $false
    }
    Send "writedir $gSpike\mk 1 16 1"; [void](Recv)   # creates C:\bridge\rx\spike
    for ($i = 0; $i -lt $SmallRuns; $i++) { G2H-File 'small 4 KiB' $i ("s{0:D3}.bin" -f $i) 4096 (1000 + $i) 'direct' }
    for ($i = 0; $i -lt $RenameRuns; $i++) { G2H-File "rename $RenameMiB MiB" $i ("r{0:D3}.bin" -f $i) ($RenameMiB * 1MB) (2000 + $i) 'rename' }
    G2H-File "large $BigMiB MiB" 0 'big.bin' ($BigMiB * 1MB) 3000 'direct'

    $r = Watch-Dir (Join-Path $hSpike 'burst') $BurstCount 1024 4000 $TimeoutMs { Send "writedir $gSpike\burst $BurstCount 1024 4000" }
    $w = Parse (Recv ($TimeoutMs + 60000))
    Add-Result "burst $BurstCount x 1 KiB" 'g2h' 0 (Parse "X $r") ([long]$w['end'] - $off) $false

    Send 'deltree'; Log "guest cleanup: $(Recv)"
    Send 'quit'
    [void]$proc.WaitForExit(30000)

    # --- Report ------------------------------------------------------------
    Log ''
    Log "Lags in ms after the end of the writer's last write (negative = seen before the write ended, or clock error of +/- $errMs ms)."
    Log 'never = not seen within the timeout.'
    foreach ($g in ($results | Group-Object dir, case)) {
        $rs = $g.Group
        $parts = @()
        foreach ($k in 'exists', 'full', 'ok', 'first', 'all') {
            if (-not ($rs[0].PSObject.Properties.Name -contains $k)) { continue }
            $vals = @($rs | ForEach-Object { $_.$k } | Where-Object { $null -ne $_ } | Sort-Object)
            $never = $rs.Count - $vals.Count
            if ($vals.Count -eq 0) { $parts += "$k never $never/$($rs.Count)"; continue }
            $p50 = $vals[[int][math]::Floor(($vals.Count - 1) / 2)]
            $s = "$k min {0:N1} p50 {1:N1} max {2:N1}" -f $vals[0], $p50, $vals[-1]
            if ($never -gt 0) { $s += " never $never/$($rs.Count)" }
            $parts += $s
        }
        $extra = @()
        $multi = @($rs | Where-Object { $_.PSObject.Properties.Name -contains 'sizes' -and ($_.sizes -split ',').Count -gt 1 })
        if ($rs[0].PSObject.Properties.Name -contains 'sizes') { $extra += "runs with partial sizes seen $($multi.Count)/$($rs.Count)" }
        $mm = ($rs | Where-Object { $_.PSObject.Properties.Name -contains 'mismatches' } | Measure-Object -Property mismatches -Sum).Sum
        if ($null -ne $mm) { $extra += "full-size reads with wrong content $mm" }
        $mvs = @($rs | Where-Object { $_.PSObject.Properties.Name -contains 'rename' -and $_.rename -and $_.rename -ne '-' })
        if ($mvs.Count -gt 0) {
            $retried = @($mvs | Where-Object { -not $_.rename.StartsWith('1/') })
            $extra += "renames retried $($retried.Count)/$($mvs.Count) (attempts/ms: $(($retried | ForEach-Object rename) -join ' '))"
        }
        if ($rs[0].PSObject.Properties.Name -contains 'verified') { $extra += "verified $($rs[0].verified), bad reads $($rs[0].badreads)" }
        Log ("{0,-4} {1,-26} n={2,-3} {3}; {4}" -f $rs[0].dir, $rs[0].case, $rs.Count, ($parts -join '; '), ($extra -join '; '))
    }
    Log ''
    Log 'Raw:'
    $results | ForEach-Object { Log ($_ | ConvertTo-Json -Compress) }
} finally {
    if ($proc -and -not $proc.HasExited) { try { $proc.Kill() } catch {} }
    & $Exe stop
    Remove-Item -Recurse -Force $root -ErrorAction SilentlyContinue
    if ($Out) { $lines | Set-Content -Path $Out -Encoding UTF8 }
}
