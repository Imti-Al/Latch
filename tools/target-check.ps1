# Capture-target check: each mode against dx11_target (a windowed, non-fullscreen app). Private settings.
param([string]$Exe = 'target\debug\latch-engine.exe')
$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
Assert-NoLatchEngine; Assert-NoFullscreenWindow
$Exe = Join-Path $root $Exe
$work = "$root\artifacts\target"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\out" | Out-Null
$env:APPDATA = "$work\appdata"
@{ output_directory = "$work\out"; auto_capture = $false; notifications = $false; audio = @{ system = $false; microphone = $false }
   hotkeys = @{ save_replay = 'Ctrl+Shift+F13'; toggle_recording = 'Ctrl+Shift+F14'; toggle_replay = 'Ctrl+Shift+F15'; toggle_monitor = 'Ctrl+Shift+F19' } } |
    ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"
$fail = 0
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
function status { (& $Exe --status | ConvertFrom-Json).status }
function engine { Start-Process $Exe -ArgumentList '--serve' -PassThru -WindowStyle Hidden; Start-Sleep 2 }

$eng = engine
$game = Start-Process "$root\target\release\dx11_target.exe" -ArgumentList 120 -PassThru; Start-Sleep 2
check 'default target is any fullscreen game' ((status).capture_target.mode -eq 'any_game')
$out = & $Exe --arm 2>&1 | Out-String
check 'any_game refuses a windowed app' ($out -match 'no fullscreen or borderless window found') $out
check 'refusal leaves nothing armed' (-not (status).capturing)

$full = Start-Process "$root\target\release\dx11_target.exe" -ArgumentList '60', '--borderless' -PassThru; Start-Sleep 3
$armed = (& $Exe --arm 2>&1 | Out-String); Start-Sleep 3
$s = status
check 'any_game arms a borderless-fullscreen app' ($s.capturing -and $s.executable -eq 'dx11_target') $armed
& $Exe --disarm | Out-Null; Stop-Process -Id $full.Id -ErrorAction SilentlyContinue; Start-Sleep 1

$sources = & $Exe --sources | ConvertFrom-Json
check 'sources lists monitors' ($sources.monitors.Count -ge 1)
check 'sources lists the test app' (@($sources.windows | ? exe -eq 'dx11_target').Count -eq 1)

& $Exe --target window dx11_target.exe | Out-Null
check 'window target set' ((status).capture_target.exe -eq 'dx11_target.exe')
& $Exe --arm | Out-Null; Start-Sleep 3
check 'window target arms that app although it has no focus' ((status).executable -eq 'dx11_target')
& $Exe --disarm | Out-Null

& $Exe --target display 0 | Out-Null
& $Exe --arm | Out-Null; Start-Sleep 3
$s = status
check 'display target arms a monitor via WGC' ($s.capturing -and $s.executable -eq 'Desktop' -and $s.capture_backend -eq 'wgc') ($s | ConvertTo-Json -Compress)
& $Exe --start clean | Out-Null; Start-Sleep 4; & $Exe --stop | Out-Null; & $Exe --save | Out-Null; Start-Sleep 3
$files = @(Get-ChildItem "$work\out\Desktop\*.mkv" -ErrorAction SilentlyContinue)
check 'display capture wrote files under Desktop' ($files.Count -ge 1 -and ($files | ? Length -gt 100KB).Count -ge 1) ($files | % Name | Out-String)
& $Exe --disarm | Out-Null
$out = & $Exe --target display 9 2>&1 | Out-String; & $Exe --arm 2>&1 | Out-Null
check 'missing display is refused' (-not (status).capturing)

& $Exe --target foreground | Out-Null
& $Exe --shutdown | Out-Null; Start-Sleep 1
$eng = engine
check 'target survives an engine restart' ((status).capture_target.mode -eq 'foreground')
& $Exe --shutdown | Out-Null; Stop-Process -Id $game.Id -ErrorAction SilentlyContinue
if ($fail) { "FAILED: $fail" ; exit 1 } else { 'ALL PASSED' }