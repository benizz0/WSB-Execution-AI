# Checks that the given executables do not import a C runtime DLL
# (VCRUNTIME*, MSVCP*, ucrtbase, api-ms-win-crt-*). The workspace links the
# CRT statically (.cargo\config.toml) so the agent runs in a fresh Windows
# Sandbox without the Visual C++ redistributable.
#
# Uses dumpbin.exe from the newest Visual Studio / Build Tools install,
# found with vswhere.exe.
param(
    [Parameter(Mandatory = $true, ValueFromRemainingArguments = $true)]
    [string[]]$Path
)
$ErrorActionPreference = 'Stop'

$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
if (-not (Test-Path $vswhere)) { throw "vswhere.exe not found: $vswhere" }
$dumpbin = & $vswhere -latest -products * -find 'VC\Tools\MSVC\*\bin\Hostx64\x64\dumpbin.exe' |
    Select-Object -First 1
if (-not $dumpbin) { throw 'dumpbin.exe not found (install the MSVC build tools)' }

$crt = '^(vcruntime\d+(_\d+)?|msvcp\d+(_\w+)?|ucrtbased?|api-ms-win-crt-[\w-]+)\.dll$'
$failed = $false
foreach ($exe in $Path) {
    if (-not (Test-Path $exe -PathType Leaf)) { throw "not a file: $exe" }
    $out = & $dumpbin /nologo /dependents $exe
    if ($LASTEXITCODE -ne 0) { throw "dumpbin failed on $exe" }
    $dlls = $out | ForEach-Object { $_.Trim() } | Where-Object { $_ -match '\.dll$' }
    $bad = @($dlls | Where-Object { $_ -match $crt })
    if ($bad.Count -gt 0) {
        Write-Host "FAIL $exe imports a C runtime DLL: $($bad -join ', ')"
        $failed = $true
    } else {
        Write-Host "ok   $exe ($(@($dlls).Count) DLLs: $($dlls -join ', '))"
    }
}
if ($failed) { exit 1 }
