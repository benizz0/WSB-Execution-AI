# put scenarios against a real Windows Sandbox session (issue #8).
# Usage: .\tests\sandbox\put.ps1 [-Exe path\to\wsb-toolkit.exe] [-LargeMiB 100]
# Needs no active session: starts its own (with a --map-ro folder named
# "staging", to check that the staging mount point stays reserved), runs
# the scenarios, prints one PASS/FAIL line per check, then stops it.
# Written for Windows PowerShell 5.1.
param(
    [string]$Exe = "$PSScriptRoot\..\..\target\release\wsb-toolkit.exe",
    [int]$LargeMiB = 100
)
$ErrorActionPreference = 'Continue'
$Exe = (Resolve-Path $Exe).Path
& $Exe status *> $null
if ($LASTEXITCODE -eq 0) { throw 'a session is already active; stop it first' }

$work = Join-Path ([IO.Path]::GetTempPath()) "wsb-put-$PID"
$mapped = Join-Path $work 'staging'
New-Item -ItemType Directory -Force $mapped | Out-Null
Set-Content -Path (Join-Path $mapped 'mapped.txt') -Value 'from --map-ro' -Encoding ASCII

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

$r = Run @('start', '--map-ro', $mapped)
Check 'start with --map-ro of a folder named staging' ($r.Code -eq 0) "($($r.Secs) s)"
Show $r
if ($r.Code -ne 0) { exit 1 }
Check 'the --map-ro folder is not mounted on the staging folder' (($r.Out -join "`n") -match 'C:\\bridge\\in\\staging-2')

# 1. Small text file: put, then read it at once in the sandbox.
$small = Join-Path $work 'hello.txt'
[IO.File]::WriteAllText($small, "hello from the host`r`n")
$r = Run @('put', $small)
Check 'put small file' ($r.Code -eq 0) "($($r.Secs) s)"
Show $r
$p1 = Field $r 'path'
Check 'path under C:\bridge\in\staging\<transfer>\hello.txt' ($p1 -match '^C:\\bridge\\in\\staging\\[^\\]+\\hello\.txt$') $p1
$r = Run @('exec', 'type', "`"$p1`"")
Check 'read at once in the sandbox' ($r.Code -eq 0 -and ($r.Out -join '') -eq 'hello from the host') "($($r.Secs) s)"
$r = Run @('exec', 'type C:\bridge\in\staging-2\mapped.txt')
Check 'the --map-ro folder is still readable' ($r.Code -eq 0 -and ($r.Out -join '') -eq 'from --map-ro')

# 2. Same file twice: two transfer folders, a name is never reused.
$r = Run @('put', $small)
$p2 = Field $r 'path'
Check 'second put of the same file gets a new path' ($r.Code -eq 0 -and $p2 -and $p2 -ne $p1) $p2

# 3. Other name.
$r = Run @('put', $small, 'renamed input.txt')
$p3 = Field $r 'path'
Check 'put with a name' ($r.Code -eq 0 -and $p3 -like '*\renamed input.txt') $p3

# 4. Large file: hash checked by put, then again by PowerShell in the sandbox.
$large = Join-Path $work 'large.bin'
$buf = New-Object byte[] (1MB)
$rng = New-Object Random 8
$fs = [IO.File]::Create($large)
for ($i = 0; $i -lt $LargeMiB; $i++) { $rng.NextBytes($buf); $fs.Write($buf, 0, $buf.Length) }
$fs.Close()
$hostHash = (Get-FileHash -Algorithm SHA256 $large).Hash.ToLower()
$r = Run @('put', $large)
Check "put $LargeMiB MiB" ($r.Code -eq 0 -and (Field $r 'sha256') -eq $hostHash) "($($r.Secs) s)"
Show $r
$pl = Field $r 'path'
$r = Run @('exec', '--shell', 'powershell', "(Get-FileHash -Algorithm SHA256 '$pl').Hash.ToLower()")
Check 'same SHA-256 in the sandbox' ($r.Code -eq 0 -and ($r.Out -join '') -eq $hostHash) "($($r.Secs) s)"

# 5. The sandbox cannot change the staging folder.
$dir1 = Split-Path $p1
$r = Run @('exec', '--shell', 'powershell', "Set-Content -Path '$dir1\w.txt' -Value x -ErrorAction Stop")
Check 'sandbox cannot create a file in a transfer folder' ($r.Code -ne 0)
$r = Run @('exec', '--shell', 'powershell', "Set-Content -Path 'C:\bridge\in\staging\w.txt' -Value x -ErrorAction Stop")
Check 'sandbox cannot create a file in the staging root' ($r.Code -ne 0)
$r = Run @('exec', '--shell', 'powershell', "Remove-Item -LiteralPath '$p1' -ErrorAction Stop")
Check 'sandbox cannot delete a staged file' ($r.Code -ne 0)
$r = Run @('exec', '--shell', 'powershell', "Set-Content -Path '$p1' -Value x -ErrorAction Stop")
Check 'sandbox cannot overwrite a staged file' ($r.Code -ne 0)
$r = Run @('exec', 'type', "`"$p1`"")
Check 'staged file unchanged' ($r.Code -eq 0 -and ($r.Out -join '') -eq 'hello from the host')

# 6. Refusals.
$r = Run @('put', $small, 'a\b')
Check 'name with a separator refused' ($r.Code -eq 1)
$r = Run @('put', $small, 'CON.txt')
Check 'device name refused' ($r.Code -eq 1)
$r = Run @('put', '--max-size', '1024', $large)
Check 'file over --max-size refused' ($r.Code -eq 1)
$r = Run @('put', $work)
Check 'folder refused' ($r.Code -eq 1)

# 7. Stop removes the staging folder with the session.
$r = Run @('status')
$session = (($r.Out | Where-Object { $_ -like 'session: *' } | Select-Object -First 1) -replace '^session: ', '')
$r = Run @('stop')
Check 'stop' ($r.Code -eq 0) "($($r.Secs) s)"
Check 'session folder removed, staging included' (-not (Test-Path -LiteralPath $session)) $session

Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
"put.ps1: $script:fail failure(s)"
exit [int]($script:fail -ne 0)
