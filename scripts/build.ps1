# Builds the program and puts it in dist\MouseBridge.exe.
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot -Parent)
cargo build --release  # needs the Windows SDK for the version resource
if ($LASTEXITCODE -ne 0) { throw 'The build failed.' }
New-Item -ItemType Directory -Force dist | Out-Null
$exe = 'dist\MouseBridge.exe'
if (Test-Path $exe) {
    # A running program can be renamed but not overwritten.
    Remove-Item 'dist\MouseBridge.old*.exe' -ErrorAction SilentlyContinue
    Move-Item $exe "dist\MouseBridge.old-$(Get-Date -Format yyyyMMdd-HHmmss).exe"
}
Copy-Item 'target\release\mouse_bridge.exe' $exe
Write-Host "Done: $exe"
