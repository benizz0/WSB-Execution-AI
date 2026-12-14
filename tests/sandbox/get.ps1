# get scenarios against a real Windows Sandbox session (issue #9).
# Usage: .\tests\sandbox\get.ps1 [-Exe path\to\wsb-toolkit.exe] [-LargeMiB 100]
# Needs no active session: starts its own, runs the scenarios, prints one
# PASS/FAIL line per check, then stops it and removes the quarantine folder
# of its own session.
# Written for Windows PowerShell 5.1.
param(
    [string]$Exe = "$PSScriptRoot\..\..\target\release\wsb-toolkit.exe",
    [int]$LargeMiB = 100
)
$ErrorActionPreference = 'Continue'
$Exe = (Resolve-Path $Exe).Path
& $Exe status *> $null
if ($LASTEXITCODE -eq 0) { throw 'a session is already active; stop it first' }

$work = Join-Path ([IO.Path]::GetTempPath()) "wsb-get-$PID"
$dest = Join-Path $work 'dest'
New-Item -ItemType Directory -Force $dest | Out-Null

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
function Guest([string]$Script) { Run @('exec', '--shell', 'powershell', $Script) }

$r = Run @('start')
Check 'start' ($r.Code -eq 0) "($($r.Secs) s)"
Show $r
if ($r.Code -ne 0) { exit 1 }
$r = Run @('status')
$session = (($r.Out | Where-Object { $_ -like 'session: *' } | Select-Object -First 1) -replace '^session: ', '')
$home_ = Split-Path (Split-Path $session)
$quarantine = Join-Path $home_ ("quarantine\" + (Split-Path -Leaf $session) + '-get')
$out = Join-Path $session 'rx\out'
"    session: $session"
"    quarantine: $quarantine"

# 1. Small text file written in the sandbox.
$r = Guest "New-Item -ItemType Directory -Force C:\wsb-get | Out-Null; [IO.File]::WriteAllText('C:\wsb-get\result.txt', 'hello from the sandbox' + [char]13 + [char]10)"
Check 'guest file written' ($r.Code -eq 0)
$r = Run @('get', 'C:\wsb-get\result.txt')
Check 'get small file' ($r.Code -eq 0) "($($r.Secs) s)"
Show $r
$p1 = Field $r 'path'
Check 'path under the quarantine folder of the session' ($p1 -like "$quarantine\*\result.txt") $p1
Check 'same content on the host' ((Test-Path -LiteralPath $p1) -and [IO.File]::ReadAllText($p1) -eq "hello from the sandbox`r`n")
$zone = Get-Content -LiteralPath $p1 -Stream Zone.Identifier -ErrorAction SilentlyContinue
Check 'marked as Internet content (ZoneId=3)' (($zone -join "`n") -match 'ZoneId=3')
Check 'nothing left in rx\out' (@(Get-ChildItem -Force -LiteralPath $out -ErrorAction SilentlyContinue).Count -eq 0)

# 2. Large file: hash of get, of the host copy and in the sandbox agree.
$r = Guest "`$b = New-Object byte[] (1MB); `$g = New-Object Random 8; `$f = [IO.File]::Create('C:\wsb-get\large.bin'); for (`$i = 0; `$i -lt $LargeMiB; `$i++) { `$g.NextBytes(`$b); `$f.Write(`$b, 0, `$b.Length) }; `$f.Close(); (Get-FileHash -Algorithm SHA256 C:\wsb-get\large.bin).Hash.ToLower()"
$guestHash = ($r.Out -join '').Trim()
Check "guest file of $LargeMiB MiB written" ($r.Code -eq 0 -and $guestHash.Length -eq 64) "($($r.Secs) s)"
$r = Run @('get', 'C:\wsb-get\large.bin')
$pl = Field $r 'path'
Check "get $LargeMiB MiB" ($r.Code -eq 0 -and (Field $r 'sha256') -eq $guestHash) "($($r.Secs) s)"
Show $r
$hostHash = if ($pl -and (Test-Path -LiteralPath $pl)) { (Get-FileHash -Algorithm SHA256 -LiteralPath $pl).Hash.ToLower() } else { '' }
Check 'same SHA-256 on the host' ($hostHash -eq $guestHash)

# 3. To a host folder: moved there, an existing file is never replaced.
$r = Run @('get', 'C:\wsb-get\result.txt', $dest)
$pd = Field $r 'path'
Check 'get into a host folder' ($r.Code -eq 0 -and $pd -eq (Join-Path $dest 'result.txt')) $pd
$zone = Get-Content -LiteralPath $pd -Stream Zone.Identifier -ErrorAction SilentlyContinue
Check 'the moved file keeps its zone mark' (($zone -join "`n") -match 'ZoneId=3')
$before = @(Get-ChildItem -LiteralPath $quarantine).Count
$r = Run @('get', 'C:\wsb-get\result.txt', $dest)
Check 'existing host file not replaced' ($r.Code -eq 1 -and ($r.Out -join "`n") -match 'stays in')
Show $r
Check 'the refused copy stays in the quarantine' (@(Get-ChildItem -LiteralPath $quarantine).Count -eq $before + 1)

# 4. A link in the sandbox is copied as plain content.
$r = Guest "cmd /c mklink C:\wsb-get\link.txt C:\wsb-get\result.txt"
Check 'guest symbolic link created' ($r.Code -eq 0)
$r = Run @('get', 'C:\wsb-get\link.txt')
$pk = Field $r 'path'
$item = if ($pk) { Get-Item -LiteralPath $pk -ErrorAction SilentlyContinue } else { $null }
Check 'get of a guest link brings its content' ($r.Code -eq 0 -and $item -and -not ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) -and [IO.File]::ReadAllText($pk) -eq "hello from the sandbox`r`n") $pk

# 5. The sandbox cannot plant a link in rx\ (the mapping refuses to create
# reparse points; the host checks for that case are covered by the unit
# tests of host::retrieve), and it can remove rx\out: get recreates it.
$r = Guest "New-Item -ItemType Directory -Force C:\wsb-get\elsewhere | Out-Null; cmd /c mklink /J C:\bridge\rx\jx C:\wsb-get\elsewhere; if (`$LASTEXITCODE -eq 0) { exit 0 }; cmd /c mklink /D C:\bridge\rx\dx C:\wsb-get\elsewhere; exit `$LASTEXITCODE"
Check 'sandbox cannot create a junction or symbolic link in rx' ($r.Code -ne 0)
$links = @(Get-ChildItem -Force -LiteralPath (Join-Path $session 'rx') | Where-Object { $_.Attributes -band [IO.FileAttributes]::ReparsePoint })
Check 'no reparse point in rx on the host' ($links.Count -eq 0)
$r = Guest "Remove-Item -Recurse -Force C:\bridge\rx\out -ErrorAction Stop"
Check 'sandbox removes rx\out' ($r.Code -eq 0)
$r = Run @('get', 'C:\wsb-get\result.txt')
Check 'get recreates rx\out' ($r.Code -eq 0)

# 6. Refusals.
$r = Run @('get', '--max-size', '1024', 'C:\wsb-get\large.bin')
Check 'file over --max-size refused' ($r.Code -eq 1)
$r = Run @('get', 'C:\Windows')
Check 'folder refused' ($r.Code -eq 1)
$r = Run @('get', 'C:\wsb-get\missing.txt')
Check 'missing file refused' ($r.Code -eq 1)
$r = Run @('get', 'C:\wsb-get\CON')
Check 'device name refused' ($r.Code -eq 1)
$r = Run @('get', 'C:\wsb-get\result.txt', (Join-Path $work 'nofolder'))
Check 'missing host folder refused' ($r.Code -eq 1)
Check 'nothing left in rx\out after the refusals' (@(Get-ChildItem -Force -LiteralPath $out -ErrorAction SilentlyContinue).Count -eq 0)

# 7. Stop: the session goes, the quarantine stays for the user.
$r = Run @('stop')
Check 'stop' ($r.Code -eq 0) "($($r.Secs) s)"
Check 'session folder removed' (-not (Test-Path -LiteralPath $session)) $session
Check 'quarantine kept after stop' (Test-Path -LiteralPath $p1)

Remove-Item -Recurse -Force -LiteralPath $quarantine -ErrorAction SilentlyContinue
Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
"get.ps1: $script:fail failure(s)"
exit [int]($script:fail -ne 0)
