# Builds release binaries and copies them to dist\SunnyStamp.
# Needs Rust (rustup, x86_64-pc-windows-gnu or -msvc) and a C compiler (gcc or MSVC); nasm enables SIMD.
# Not "Stop": PowerShell 5.1 would treat cargo's progress output on stderr as an error.
$ErrorActionPreference = "Continue"
Set-Location $PSScriptRoot
$env:Path = "$env:USERPROFILE\.cargo\bin;$env:Path"
cargo test --release
if ($LASTEXITCODE -ne 0) { throw "tests failed" }
cargo build --release
if ($LASTEXITCODE -ne 0) { throw "build failed" }
$out = Join-Path $PSScriptRoot "dist\SunnyStamp"
New-Item -ItemType Directory -Force $out | Out-Null
# A running copy locks its exe; Windows still allows renaming it, so move it aside.
Get-ChildItem $out -Filter *.old -ErrorAction SilentlyContinue | Remove-Item -ErrorAction SilentlyContinue
foreach ($n in "sunnystamp.exe", "sunnystamp-gui.exe") {
    $f = Join-Path $out $n
    if (Test-Path $f) {
        try { Remove-Item $f -ErrorAction Stop } catch { Rename-Item $f "$n.$(Get-Date -Format yyyyMMddHHmmss).old" }
    }
}
Copy-Item target\release\sunnystamp.exe, target\release\sunnystamp-gui.exe, README.md $out -Force
Write-Host "Built: $out"
