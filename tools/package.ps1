# Release build into dist\Latch: a folder that runs on its own (engine, UIs, hook DLL, FFmpeg DLLs). For this PC only: it
# has the ID of the application at Discord if there is one (tools\env.ps1). For others: tools\installer.ps1.
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root
. "$root\tools\env.ps1"
$ErrorActionPreference = 'Continue'   # cargo writes progress to stderr
cargo build --workspace --release 2>&1 | Select-String '^(error|warning)' -Context 0, 8
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
$ErrorActionPreference = 'Stop'
$dist = New-Item -ItemType Directory -Force "$root\dist\Latch"
Copy-Item "$root\target\release\latch-engine.exe", "$root\target\release\latch.exe", "$root\target\release\latch-ui.exe", "$root\target\release\latch-popup.exe", "$root\target\release\latch-overlay.exe", "$root\third_party\ffmpeg\bin\*.dll" $dist -Force
try { Copy-Item "$root\target\release\latch_hook.dll" $dist -Force }
catch { Write-Warning 'latch_hook.dll is loaded in a running game; close it and package again.' }
Copy-Item "$root\target\release\latch_vk_layer.dll", "$root\crates\latch-vk-layer\latch_vk_layer.json" $dist -Force
Copy-Item "$root\LICENSE" "$dist\LICENSE.txt" -Force
"packaged: $dist"
