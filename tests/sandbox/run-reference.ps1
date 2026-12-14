# Runs the sandbox scripts (acceptance, robustness, desktop, put, get, rotation)
# one after the other and archives their full output as reference files under
# tests\sandbox\reference\<date>\, each with a header (date, git commit,
# build id, Windows and PowerShell versions) and the PASS/FAIL counts.
# The user profile path is replaced by %USERPROFILE% in the outputs.
#
# Usage: .\tests\sandbox\run-reference.ps1 [-Exe path\to\wsb-toolkit.exe]
#        [-Include desktop-limit,display,host-power,long-session]
# Needs no active session. Each script starts and stops its own sessions.
# desktop.ps1 drives the sandbox desktop: the Windows Sandbox window opens
# on the host screen while it runs.
# -Include adds the scenarios of issue #10, run after the default ones with
# their default parameters. host-power.ps1 and display.ps1 (with -Passes)
# wait for a person at the host, long-session.ps1 lasts hours: they are not
# run by default. Output lines are shown as they come, so their prompts
# can be read.
param(
    [string]$Exe = "$PSScriptRoot\..\..\target\release\wsb-toolkit.exe",
    [string]$Date = (Get-Date -Format 'yyyy-MM-dd'),
    [string[]]$Include = @()
)
$ErrorActionPreference = 'Stop'
# "a,b" arrives as one string through powershell.exe -File.
$Include = @($Include | ForEach-Object { $_ -split ',' } | ForEach-Object { $_.Trim() } | Where-Object { $_ })
foreach ($i in $Include) {
    if ($i -notin 'desktop-limit', 'display', 'host-power', 'long-session') { throw "unknown -Include scenario: $i" }
}
$Exe = (Resolve-Path $Exe).Path
& $Exe status *> $null
if ($LASTEXITCODE -eq 0) { throw 'a session is already active; stop it first' }

$dir = Join-Path $PSScriptRoot "reference\$Date"
New-Item -ItemType Directory -Force $dir | Out-Null
$shots = Join-Path ([IO.Path]::GetTempPath()) "wsb-reference-desktop-$PID"

$cv = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
# ProductName still says "Windows 10" on Windows 11 (build 22000 and later).
$product = if ([int]$cv.CurrentBuildNumber -ge 22000) { $cv.ProductName -replace '^Windows 10', 'Windows 11' } else { $cv.ProductName }
$windows = "$product $($cv.DisplayVersion), build $($cv.CurrentBuildNumber).$($cv.UBR)"
$commit = (git -C $PSScriptRoot rev-parse --short HEAD 2>$null)
$dirty = if (git -C $PSScriptRoot status --porcelain --untracked-files=no 2>$null) { ' (working tree has changes)' } else { '' }
$build = (& $Exe --version)
$ps = "Windows PowerShell $((powershell.exe -NoProfile -Command '$PSVersionTable.PSVersion.ToString()'))"

$summary = @()
foreach ($name in @('acceptance', 'robustness', 'desktop', 'put', 'get', 'rotation') + $Include) {
    $script = Join-Path $PSScriptRoot "$name.ps1"
    $scriptArgs = if ($name -eq 'desktop') { @('-Bin', $Exe, '-OutDir', $shots) } else { @('-Exe', $Exe) }
    Write-Host "=== running $name.ps1"
    $sw = [Diagnostics.Stopwatch]::StartNew()
    # Run under Windows PowerShell 5.1, the shell available everywhere the
    # toolkit runs; the scripts are written for it.
    $out = & powershell.exe -NoProfile -ExecutionPolicy Bypass -File $script @scriptArgs 2>&1 | ForEach-Object { $l = "$_"; Write-Host $l; $l }
    $code = $LASTEXITCODE
    # The outputs are committed: replace the user profile path.
    $out = $out | ForEach-Object { $_.Replace($env:USERPROFILE, '%USERPROFILE%') }
    $secs = [math]::Round($sw.Elapsed.TotalSeconds, 1)
    $pass = @($out | Where-Object { $_ -match '\[PASS\]|^\s*PASS\b' }).Count
    $fail = @($out | Where-Object { $_ -match '\[FAIL\]|^\s*FAIL\b' }).Count
    $header = @(
        "# $name.ps1 reference output",
        "# date: $Date",
        "# commit: $commit$dirty",
        "# build: $build",
        "# host: $windows",
        "# shell: $ps",
        "# duration: $secs s, script exit code: $code",
        "# counted lines: PASS $pass, FAIL $fail",
        ''
    )
    ($header + $out) | Set-Content -Path (Join-Path $dir "$name.txt") -Encoding UTF8
    $summary += "{0,-11} PASS {1,3}  FAIL {2,3}  exit {3}  {4} s" -f $name, $pass, $fail, $code, $secs
    Write-Host $summary[-1]
}
& $Exe status *> $null
if ($LASTEXITCODE -eq 0) { Write-Host 'warning: a session is still active after the scripts' }
Remove-Item -Recurse -Force $shots -ErrorAction SilentlyContinue
$summary | Set-Content -Path (Join-Path $dir 'summary.txt') -Encoding UTF8
''
$summary
