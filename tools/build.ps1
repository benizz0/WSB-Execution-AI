# Builds the workspace in release mode (static CRT, see .cargo\config.toml)
# and copies wsb-toolkit.exe and wsb-agent.exe to tools\bin. The two files
# must stay together: the host copies the agent from its own directory and
# refuses an agent from another build.
param(
    [switch]$SkipChecks
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$bin = Join-Path $PSScriptRoot 'bin'

Push-Location $root
try {
    if (-not $SkipChecks) {
        cargo fmt --all --check
        if ($LASTEXITCODE -ne 0) { throw 'cargo fmt --check failed' }
        cargo clippy --workspace --all-targets -- -D warnings
        if ($LASTEXITCODE -ne 0) { throw 'cargo clippy failed' }
    }
    cargo build --workspace --release
    if ($LASTEXITCODE -ne 0) { throw 'cargo build failed' }
    & (Join-Path $PSScriptRoot 'check-imports.ps1') `
        target\release\wsb-toolkit.exe target\release\wsb-agent.exe
    if ($LASTEXITCODE -ne 0) { throw 'C runtime DLL import found' }
} finally {
    Pop-Location
}

New-Item -ItemType Directory -Force $bin | Out-Null
foreach ($exe in 'wsb-toolkit.exe', 'wsb-agent.exe') {
    Copy-Item (Join-Path $root "target\release\$exe") $bin -Force
}
Get-ChildItem $bin -Filter 'wsb-*.exe' | Select-Object Name, Length, LastWriteTime
& (Join-Path $bin 'wsb-toolkit.exe') --version
& (Join-Path $bin 'wsb-agent.exe') --version
