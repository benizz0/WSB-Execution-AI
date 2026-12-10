# Spike: can a process inside Windows Sandbox see and drive the desktop?
# Runs inside the sandbox. Writes <OutDir>\<Tag>.log and <Tag>-<name>.png.
#
# Actions (separated by ';'):
#   info            session, user, integrity, input desktop, screen, foreground window
#   shot:NAME       screenshot of the virtual screen (+ share of non-black pixels)
#   click:X,Y       move the cursor and left-click (physical pixels)
#   type:TEXT       type Unicode text with SendInput
#   key:VK          press and release a virtual key (decimal), e.g. 13 = Enter
#   run:PROGRAM     start a program (no wait)
#   runas:PROGRAM   start a program elevated (Start-Process -Verb RunAs)
#   sleep:MS        wait
param(
    [Parameter(Mandatory = $true)][string]$OutDir,
    [string]$Tag = 'run',
    [string]$Actions = 'info;shot:a'
)
$ErrorActionPreference = 'Stop'
$log = Join-Path $OutDir "$Tag.log"
function Log([string]$m) {
    Add-Content -Path $log -Value ('{0:HH:mm:ss.fff} {1}' -f (Get-Date), $m) -Encoding UTF8
}

try {
    Add-Type -AssemblyName System.Drawing
    Add-Type @'
using System;
using System.Runtime.InteropServices;
using System.Text;
public static class Native {
    [DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    [DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern int GetWindowText(IntPtr h, StringBuilder s, int n);
    [DllImport("user32.dll", SetLastError = true)] public static extern IntPtr OpenInputDesktop(uint flags, bool inherit, uint access);
    [DllImport("user32.dll", SetLastError = true)] public static extern IntPtr GetThreadDesktop(uint tid);
    [DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
    [DllImport("user32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    public static extern bool GetUserObjectInformation(IntPtr h, int index, StringBuilder s, int n, out int needed);
    [DllImport("user32.dll")] public static extern int GetSystemMetrics(int i);
    [DllImport("user32.dll", SetLastError = true)] public static extern bool SetCursorPos(int x, int y);
    [DllImport("user32.dll", SetLastError = true)] public static extern uint SendInput(uint n, INPUT[] i, int size);

    [StructLayout(LayoutKind.Sequential)] public struct INPUT { public uint type; public U u; }
    [StructLayout(LayoutKind.Explicit)] public struct U {
        [FieldOffset(0)] public MOUSEINPUT mi;
        [FieldOffset(0)] public KEYBDINPUT ki;
    }
    [StructLayout(LayoutKind.Sequential)] public struct MOUSEINPUT {
        public int dx, dy; public uint mouseData, dwFlags, time; public IntPtr extra;
    }
    [StructLayout(LayoutKind.Sequential)] public struct KEYBDINPUT {
        public ushort wVk, wScan; public uint dwFlags, time; public IntPtr extra;
    }

    static int Size() { return Marshal.SizeOf(typeof(INPUT)); }

    public static string DesktopName(IntPtr h) {
        if (h == IntPtr.Zero) return "<none: error " + Marshal.GetLastWin32Error() + ">";
        var sb = new StringBuilder(256); int needed;
        return GetUserObjectInformation(h, 2, sb, 256, out needed) ? sb.ToString() : "<error " + Marshal.GetLastWin32Error() + ">";
    }
    public static string ForegroundTitle() {
        var sb = new StringBuilder(512);
        GetWindowText(GetForegroundWindow(), sb, 512);
        return sb.ToString();
    }
    public static string Click(int x, int y) {
        bool moved = SetCursorPos(x, y);
        int moveErr = Marshal.GetLastWin32Error();
        var a = new INPUT[2];
        a[0].type = 0; a[0].u.mi.dwFlags = 0x0002; // MOUSEEVENTF_LEFTDOWN
        a[1].type = 0; a[1].u.mi.dwFlags = 0x0004; // MOUSEEVENTF_LEFTUP
        uint n = SendInput(2, a, Size());
        return "SetCursorPos=" + moved + "(err " + moveErr + ") SendInput=" + n + "/2 (err " + Marshal.GetLastWin32Error() + ")";
    }
    public static string Type(string s) {
        var a = new INPUT[s.Length * 2];
        for (int i = 0; i < s.Length; i++) {
            a[2 * i].type = 1; a[2 * i].u.ki.wScan = s[i]; a[2 * i].u.ki.dwFlags = 0x0004;            // KEYEVENTF_UNICODE
            a[2 * i + 1].type = 1; a[2 * i + 1].u.ki.wScan = s[i]; a[2 * i + 1].u.ki.dwFlags = 0x0006; // + KEYUP
        }
        uint n = SendInput((uint)a.Length, a, Size());
        return "SendInput=" + n + "/" + a.Length + " (err " + Marshal.GetLastWin32Error() + ")";
    }
    public static string Key(ushort vk) {
        var a = new INPUT[2];
        a[0].type = 1; a[0].u.ki.wVk = vk;
        a[1].type = 1; a[1].u.ki.wVk = vk; a[1].u.ki.dwFlags = 0x0002;
        uint n = SendInput(2, a, Size());
        return "SendInput=" + n + "/2 (err " + Marshal.GetLastWin32Error() + ")";
    }
}
'@
    [void][Native]::SetProcessDPIAware()
    Log "start tag=$Tag actions=$Actions"

    foreach ($action in $Actions.Split(';')) {
        $name, $arg = $action.Split(':', 2)
        try {
            switch ($name) {
                'info' {
                    $p = Get-Process -Id $PID
                    $il = (whoami /groups | Select-String 'Mandatory Label|Etiquette obligatoire|Niveau obligatoire' | Select-Object -First 1)
                    Log ("user={0}\{1} session={2} integrity={3}" -f $env:USERDOMAIN, $env:USERNAME, $p.SessionId, ($il -replace '\s+', ' '))
                    Log ("thread desktop={0} input desktop={1}" -f [Native]::DesktopName([Native]::GetThreadDesktop([Native]::GetCurrentThreadId())), [Native]::DesktopName([Native]::OpenInputDesktop(0, $false, 0x0100)))
                    Log ("screen={0}x{1} virtual={2}x{3} foreground='{4}'" -f [Native]::GetSystemMetrics(0), [Native]::GetSystemMetrics(1), [Native]::GetSystemMetrics(78), [Native]::GetSystemMetrics(79), [Native]::ForegroundTitle())
                    $uac = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System' -ErrorAction SilentlyContinue
                    Log ("uac EnableLUA={0} ConsentPromptBehaviorAdmin={1} PromptOnSecureDesktop={2}" -f $uac.EnableLUA, $uac.ConsentPromptBehaviorAdmin, $uac.PromptOnSecureDesktop)
                    $s = (query session 2>&1 | Out-String) -replace '\r?\n', ' | '
                    Log "query session: $s"
                }
                'shot' {
                    $w = [Native]::GetSystemMetrics(78); $h = [Native]::GetSystemMetrics(79)
                    $x = [Native]::GetSystemMetrics(76); $y = [Native]::GetSystemMetrics(77)
                    if ($w -le 0 -or $h -le 0) { throw "no screen (virtual size ${w}x${h})" }
                    $bmp = New-Object System.Drawing.Bitmap $w, $h
                    $g = [System.Drawing.Graphics]::FromImage($bmp)
                    $t = [Diagnostics.Stopwatch]::StartNew()
                    $g.CopyFromScreen($x, $y, 0, 0, $bmp.Size)
                    $ms = $t.Elapsed.TotalMilliseconds
                    $total = 0; $lit = 0
                    for ($i = 0; $i -lt $w; $i += 16) { for ($j = 0; $j -lt $h; $j += 16) {
                        $total++; $c = $bmp.GetPixel($i, $j); if ($c.R + $c.G + $c.B -gt 30) { $lit++ } } }
                    $file = Join-Path $OutDir "$Tag-$arg.png"
                    $bmp.Save($file, [System.Drawing.Imaging.ImageFormat]::Png)
                    $g.Dispose(); $bmp.Dispose()
                    Log ("shot {0}: {1}x{2} capture {3:N1} ms, non-black {4:P0}, png {5} bytes" -f $arg, $w, $h, $ms, ($lit / [math]::Max($total, 1)), (Get-Item $file).Length)
                }
                'click' { $xy = $arg.Split(','); Log ("click {0}: {1}" -f $arg, [Native]::Click([int]$xy[0], [int]$xy[1])) }
                'type' { Log ("type '{0}': {1}" -f $arg, [Native]::Type($arg)) }
                'key' { Log ("key {0}: {1}" -f $arg, [Native]::Key([uint16]$arg)) }
                'run' { $pr = Start-Process -FilePath $arg -PassThru; Log "run $arg pid=$($pr.Id)" }
                'runas' { $pr = Start-Process -FilePath $arg -Verb RunAs -PassThru; Log "runas $arg pid=$($pr.Id)" }
                'sleep' { Start-Sleep -Milliseconds ([int]$arg) }
                'fg' { Log ("foreground='{0}'" -f [Native]::ForegroundTitle()) }
                default { Log "unknown action $action" }
            }
        } catch {
            Log "ERROR in ${action}: $($_.Exception.Message)"
        }
    }
    Log 'done'
} catch {
    Log "FATAL: $($_.Exception.Message)"
    exit 1
}
