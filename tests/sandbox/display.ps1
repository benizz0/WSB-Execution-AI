# Host display setups and the sandbox desktop geometry (issue #10, gap 12):
# several monitors on the host, host display scaling other than 100 %.
# Usage: .\tests\sandbox\display.ps1 [-Exe path\to\wsb-toolkit.exe] [-Passes 1]
# Needs no active session: starts one with --desktop, shows the Windows
# Sandbox window, then runs one pass of checks per host setup:
#   - host monitors (position, size, DPI, primary) and the monitor, size and
#     DPI of the Windows Sandbox window, written down;
#   - display mode and DPI inside the sandbox, written down;
#   - the screen size the desktop agent reports equals the sandbox display
#     mode;
#   - a screenshot has the logical size;
#   - the cursor lands where it is moved (centre, last pixel);
#   - a point just outside the logical screen is refused.
# With -Passes N (N > 1), the script stops between passes and asks the
# person at the host to change the setup: display scale, monitor of the
# Windows Sandbox window, monitor plugged or unplugged. This part cannot be
# automated. Stops the session at the end.
# Prints one "=== [PASS|FAIL|INFO]" line per check or measurement.
# Written for Windows PowerShell 5.1.
param(
    [string]$Exe = "$PSScriptRoot\..\..\target\release\wsb-toolkit.exe",
    [int]$Passes = 1
)
$ErrorActionPreference = 'Continue'
# Numbers in the output do not depend on the host language.
[Threading.Thread]::CurrentThread.CurrentCulture = [Globalization.CultureInfo]::InvariantCulture
$Exe = (Resolve-Path $Exe).Path
& $Exe status *> $null
if ($LASTEXITCODE -eq 0) { throw 'a session is already active; stop it first' }

$work = Join-Path ([IO.Path]::GetTempPath()) "wsb-display-$PID"
New-Item -ItemType Directory -Force $work | Out-Null

Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Diagnostics;
using System.Runtime.InteropServices;
public static class WsbDisplay {
    [StructLayout(LayoutKind.Sequential)]
    public struct RECT { public int L, T, R, B; }
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    public struct MONITORINFOEX {
        public int cbSize; public RECT rcMonitor; public RECT rcWork; public uint dwFlags;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string szDevice;
    }
    public delegate bool MonitorEnumProc(IntPtr h, IntPtr hdc, ref RECT r, IntPtr d);
    [DllImport("user32.dll")] static extern bool EnumDisplayMonitors(IntPtr hdc, IntPtr clip, MonitorEnumProc cb, IntPtr d);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern bool GetMonitorInfo(IntPtr h, ref MONITORINFOEX mi);
    [DllImport("shcore.dll")] static extern int GetDpiForMonitor(IntPtr h, int type, out uint x, out uint y);
    [DllImport("user32.dll")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr ctx);
    [DllImport("user32.dll")] static extern IntPtr MonitorFromWindow(IntPtr w, uint flags);
    [DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr w, out RECT r);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr w);
    [DllImport("user32.dll")] static extern uint GetDpiForWindow(IntPtr w);

    static string Describe(IntPtr h) {
        MONITORINFOEX mi = new MONITORINFOEX();
        mi.cbSize = Marshal.SizeOf(typeof(MONITORINFOEX));
        GetMonitorInfo(h, ref mi);
        uint dx, dy;
        if (GetDpiForMonitor(h, 0, out dx, out dy) != 0) { dx = 0; }
        RECT r = mi.rcMonitor;
        return String.Format("{0} {1}x{2} at {3},{4}, {5} dpi ({6} %){7}",
            mi.szDevice, r.R - r.L, r.B - r.T, r.L, r.T, dx, dx * 100 / 96,
            (mi.dwFlags & 1) != 0 ? ", primary" : "");
    }

    // Monitors in physical pixels (per-monitor DPI aware thread).
    public static List<string> Monitors() {
        List<string> list = new List<string>();
        IntPtr old = SetThreadDpiAwarenessContext(new IntPtr(-4));
        try {
            MonitorEnumProc cb = delegate(IntPtr h, IntPtr hdc, ref RECT r, IntPtr d) {
                list.Add(Describe(h));
                return true;
            };
            EnumDisplayMonitors(IntPtr.Zero, IntPtr.Zero, cb, IntPtr.Zero);
            GC.KeepAlive(cb);
        } finally { SetThreadDpiAwarenessContext(old); }
        return list;
    }

    // Visible main window of each Windows Sandbox client process.
    public static List<string> ClientWindows() {
        List<string> list = new List<string>();
        IntPtr old = SetThreadDpiAwarenessContext(new IntPtr(-4));
        try {
            foreach (Process p in Process.GetProcessesByName("WindowsSandboxRemoteSession")) {
                IntPtr w = p.MainWindowHandle;
                if (w == IntPtr.Zero || !IsWindowVisible(w)) { continue; }
                RECT r;
                GetWindowRect(w, out r);
                list.Add(String.Format("window {0}x{1} at {2},{3}, window dpi {4}, on {5}",
                    r.R - r.L, r.B - r.T, r.L, r.T, GetDpiForWindow(w),
                    Describe(MonitorFromWindow(w, 2))));
            }
        } finally { SetThreadDpiAwarenessContext(old); }
        return list;
    }
}
'@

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
# Width and height of a PNG file (IHDR, big endian).
function PngSize([string]$Path) {
    $b = [IO.File]::ReadAllBytes($Path)
    if ($b.Length -lt 24) { return '' }
    $w = ([int]$b[16] -shl 24) -bor ([int]$b[17] -shl 16) -bor ([int]$b[18] -shl 8) -bor [int]$b[19]
    $h = ([int]$b[20] -shl 24) -bor ([int]$b[21] -shl 16) -bor ([int]$b[22] -shl 8) -bor [int]$b[23]
    "${w}x${h}"
}
# Display mode and applied DPI inside the sandbox (read as SYSTEM).
# exec hands it to powershell.exe -Command, which drops double quotes:
# single quotes only, joined into one line.
$GuestDisplay = (@'
$m = Get-CimInstance Win32_VideoController | Where-Object { $_.CurrentHorizontalResolution } | Select-Object -First 1;
'mode: {0}x{1}' -f $m.CurrentHorizontalResolution, $m.CurrentVerticalResolution;
Get-ChildItem Registry::HKEY_USERS | Where-Object { $_.PSChildName -match '^S-1-5-21-[\d-]+$' } | ForEach-Object {
    $d = (Get-ItemProperty ('Registry::' + $_.Name + '\Control Panel\Desktop\WindowMetrics') -ErrorAction SilentlyContinue).AppliedDPI;
    if ($d) { 'dpi: ' + $d }
}
'@ -split "`r?`n" | ForEach-Object { $_.Trim() }) -join ' '

function Test-Pass([int]$Pass) {
    "=== pass $Pass"
    foreach ($m in [WsbDisplay]::Monitors()) { Info "host monitor: $m" }
    $win = @([WsbDisplay]::ClientWindows())
    if ($win.Count -eq 0) { Info 'Windows Sandbox window: none visible' }
    foreach ($w in $win) { Info "Windows Sandbox $w" }

    $r = Run @('exec', '--shell', 'powershell', $GuestDisplay)
    $mode = Field $r 'mode'
    $dpi = @($r.Out | Where-Object { $_ -like 'dpi: *' } | ForEach-Object { $_ -replace '^dpi: ', '' })
    Info ("sandbox display mode {0}, applied DPI {1} (exit={2})" -f $mode, ($dpi -join ', '), $r.Code)

    $r = Run @('desktop', 'info')
    if ($r.Code -ne 0) {
        Check 'desktop info' $false "exit=$($r.Code)"
        Show $r
        $r = Run @('desktop', 'reconnect')
        Info ("desktop reconnect: exit={0} {1}" -f $r.Code, (($r.Out | Select-Object -Last 1) -join ''))
        $r = Run @('desktop', 'info')
    }
    $screen = (Field $r 'screen').Trim()
    $logical = ((Field $r 'logical') -split ' ')[0]
    Check 'desktop info' ($r.Code -eq 0 -and $logical -match '^\d+x\d+$') "screen $screen, logical $logical"
    if ($logical -notmatch '^(\d+)x(\d+)$') { return }
    $lw = [int]$Matches[1]; $lh = [int]$Matches[2]
    if ($mode -match '^\d+x\d+$') {
        Check 'agent screen size equals the sandbox display mode' ($screen -eq $mode) "agent $screen, display mode $mode"
    } else {
        Info 'sandbox display mode not read: screen size not compared'
    }

    $f = Join-Path $work "pass$Pass.png"
    $r = Run @('desktop', 'screenshot', '-o', $f)
    $size = if (Test-Path $f) { PngSize $f } else { '' }
    Check 'screenshot has the logical size' ($r.Code -eq 0 -and $size -eq $logical) "png $size, logical $logical"

    foreach ($pt in @(@([math]::Floor($lw / 2), [math]::Floor($lh / 2)), @(($lw - 1), ($lh - 1)), @(0, 0))) {
        $x = [int]$pt[0]; $y = [int]$pt[1]
        $r = Run @('desktop', 'move', "$x", "$y")
        $cur = (Field (Run @('desktop', 'info')) 'cursor').Trim()
        $ok = $false
        if ($r.Code -eq 0 -and $cur -match '^(-?\d+),(-?\d+)$') {
            # One logical pixel of rounding between the two conversions.
            $ok = [math]::Abs([int]$Matches[1] - $x) -le 1 -and [math]::Abs([int]$Matches[2] - $y) -le 1
        }
        Check "cursor moved to $x,$y" $ok "exit=$($r.Code), cursor $cur"
    }
    $r = Run @('desktop', 'move', "$lw", '0')
    Check "point $lw,0 just outside the screen is refused" ($r.Code -ne 0 -and ($r.Out -join ' ') -match 'outside the screen') "exit=$($r.Code)"
    "LOGICAL $logical"
}

$r = Run @('start', '--desktop')
$root = if ($r.Code -eq 0) { Field $r 'session' } else { '' }
Check 'start --desktop' ($root -ne '') ("exit={0} ({1:N1} s)" -f $r.Code, ($r.Ms / 1000))
if ($root -eq '') { Show $r; exit 1 }
try {
    $r = Run @('desktop', 'show')
    Check 'show the Windows Sandbox window' ($r.Code -eq 0) "exit=$($r.Code)"
    Start-Sleep 2
    $sizes = @()
    for ($p = 1; $p -le $Passes; $p++) {
        if ($p -gt 1) {
            ''
            'Change the host display setup now, then press Enter (q + Enter: stop here):'
            '  - Settings > System > Display > Scale (125 %, 150 %...), or'
            '  - move the Windows Sandbox window to another monitor, or'
            '  - plug or unplug a monitor.'
            $answer = Read-Host 'setup changed'
            if ($answer -eq 'q') { break }
            Info "setup change described by the tester: $answer"
            Start-Sleep 2
        }
        $out = @(Test-Pass $p)
        $out | Where-Object { $_ -notlike 'LOGICAL *' }
        $sizes += @($out | Where-Object { $_ -like 'LOGICAL *' } | ForEach-Object { $_.Substring(8) })
    }
    if ($sizes.Count -gt 1) { Info ("logical screen per pass: {0}" -f ($sizes -join ', ')) }
} catch {
    # An error of the script itself is a failure, not a silent stop.
    Check 'script ran to the end' $false "$_"
} finally {
    $r = Run @('stop')
    Check 'stop' ($r.Code -eq 0) "exit=$($r.Code)"
    Remove-Item -Recurse -Force $work -ErrorAction SilentlyContinue
}
"=== $script:fail failure(s)"
exit $script:fail
