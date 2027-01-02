# End-to-end check of the packaged engine against the D3D11 test app. Uses a private settings
# folder under artifacts\, so the real %APPDATA%\Latch is untouched. Run tools\package.ps1 first.
$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root
. "$root\tools\env.ps1"; Assert-NoLatchEngine
$engine = "$root\dist\Latch\latch-engine.exe"
$target = "$root\target\release\dx11_target.exe"
$work = "$root\artifacts\e2e"
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\out" | Out-Null
$env:APPDATA = "$work\appdata"
$failures = @()
function check($name, $ok) { if ($ok) { "  ok   $name" } else { "  FAIL $name"; $script:failures += $name } }
function send([string[]]$arguments) { & $engine @arguments 2>$null | Out-String | ConvertFrom-Json }
function status { (send @('--status')).status }
function start-engine {
    & $engine --background
    for ($i = 0; $i -lt 40; $i++) { Start-Sleep -Milliseconds 100; if ((send @('--status')).ok) { return } }
}
function write-config($microphone) {
    @{ output_directory = "$work\out"; auto_capture = $false; notifications = $false; recording_includes_replay = $true; hotkeys = @{ save_replay = 'Ctrl+Shift+F13'; toggle_recording = 'Ctrl+Shift+F14'; toggle_replay = 'Ctrl+Shift+F15'; toggle_monitor = 'Ctrl+Shift+F19' }
       audio = @{ system = $true; microphone = $microphone } } | ConvertTo-Json -Depth 4 |
        Set-Content -Encoding ascii "$work\appdata\Latch\config.json"
}
function files { @(Get-ChildItem "$work\out" -Recurse -Filter *.mkv -ErrorAction SilentlyContinue | Sort-Object LastWriteTime) }
function wait-saved { for ($i = 0; $i -lt 100 -and (status).save_in_progress; $i++) { Start-Sleep -Milliseconds 100 } }
if (Get-Process latch-engine -ErrorAction SilentlyContinue) { throw 'stop the running latch-engine first' }

write-config $true
start-engine
'misbehaving and concurrent clients'
foreach ($bad in 'garbage', 'half', 'silent', 'drop') {
    $pipe = New-Object IO.Pipes.NamedPipeClientStream('.', 'latch-control-v1', [IO.Pipes.PipeDirection]::InOut)
    $pipe.Connect(2000)
    $bytes = [Text.Encoding]::ASCII.GetBytes($(if ($bad -eq 'garbage') { "not json`n" } else { '{"version":1,' }))
    if ($bad -in 'garbage', 'half') { $pipe.Write($bytes, 0, $bytes.Length) }
    if ($bad -ne 'drop') { Start-Sleep -Milliseconds 2500 }
    $pipe.Dispose()
    check "engine survives a $bad client" ((send @('--status')).ok)
}
$jobs = 1..6 | ForEach-Object { Start-Process $engine --status -PassThru -WindowStyle Hidden -RedirectStandardOutput "$work\c$_.json" }
$jobs | ForEach-Object { $_.WaitForExit(10000) | Out-Null }
check 'six simultaneous clients all answered' (@(1..6 | Where-Object { (Get-Content "$work\c$_.json" -Raw) -match '"ok": true' }).Count -eq 6)

'hook capture: replay only, recording with pre-roll, toggles, re-arm'
$game = Start-Process $target 120 -PassThru
Start-Sleep 1
check 'arm with hook' ((send @('--arm', "$($game.Id)", 'hook')).status.capture_backend -eq 'd3d11-hook')
Start-Sleep 4
check 'replay runs without recording' ((status).retained_seconds -gt 2 -and -not (status).recording)
send @('--save') | Out-Null; wait-saved
check 'replay saved' ((files).Count -eq 1)
send @('--start') | Out-Null; Start-Sleep 3; send @('--stop') | Out-Null
check 'recording with pre-roll saved' ((files).Count -eq 2)
send @('--save') | Out-Null; wait-saved
$preroll = (files)[1].FullName; $later = (files)[2].FullName
send @('--replay', 'off') | Out-Null; Start-Sleep 1; send @('--replay', 'on') | Out-Null; Start-Sleep 2
check 'replay restarts after off/on' ((status).retained_seconds -gt 0.5)
send @('--disarm') | Out-Null
check 'disarm' (-not (status).capturing)
check 're-arm' ((send @('--arm', "$($game.Id)", 'hook')).status.capture_backend -eq 'd3d11-hook')
Start-Sleep 2
send @('--save') | Out-Null; wait-saved
check 'save after re-arm' ((files).Count -eq 4)

'engine restarted from another folder, same running game'
send @('--shutdown') | Out-Null; Start-Sleep 1
Copy-Item "$root\dist\Latch" "$work\moved" -Recurse
$installed = $engine; $engine = "$work\moved\latch-engine.exe"
start-engine
check 'arm reuses the loaded hook' ((send @('--arm', "$($game.Id)", 'hook')).status.capture_backend -eq 'd3d11-hook')
$hooks = @((Get-Process -Id $game.Id).Modules | Where-Object ModuleName -eq 'latch_hook.dll').Count
check 'only one hook DLL in the game' ($hooks -eq 1)
Start-Sleep 2
check 'frames arrive after engine restart' ((status).encoded_frames -gt 60)
send @('--shutdown') | Out-Null; Start-Sleep 1
$engine = $installed
start-engine
send @('--arm', "$($game.Id)", 'hook') | Out-Null

'game exits while recording'
send @('--start') | Out-Null; Start-Sleep 3
Stop-Process -Id $game.Id -Force; Start-Sleep 2
check 'session ends itself' (-not (status).capturing)
check 'engine still running' ((send @('--status')).ok)
check 'interrupted recording was written' ((files).Count -eq 5)

'WGC capture, window closes'
$game = Start-Process $target 120 -PassThru
Start-Sleep 1
check 'arm with WGC' ((send @('--arm', "$($game.Id)", 'wgc')).status.capture_backend -eq 'wgc')
Start-Sleep 2
Stop-Process -Id $game.Id -Force; Start-Sleep 2
check 'WGC session ends when the window closes' (-not (status).capturing)

'shutdown while recording; microphone disabled in settings'
send @('--shutdown') | Out-Null; Start-Sleep 1
write-config $false
start-engine
$game = Start-Process $target 120 -PassThru
Start-Sleep 1
send @('--arm', "$($game.Id)", 'hook') | Out-Null
send @('--start') | Out-Null; Start-Sleep 3
send @('--shutdown') | Out-Null; Start-Sleep 2
check 'engine exited' (-not (Get-Process latch-engine -ErrorAction SilentlyContinue))
check 'recording finalized on shutdown' ((files).Count -eq 6)
Stop-Process -Id $game.Id -Force -ErrorAction SilentlyContinue

'file verification'
$env:PATH = "$root\third_party\ffmpeg\bin;$env:PATH"
foreach ($file in files) {
    $report = python -I "$root\tools\verify-mkv.py" $file.FullName | ConvertFrom-Json
    $tracks = @($report.PSObject.Properties.Name | Where-Object { $_ -like '*:audio' }).Count
    check "$($file.Name) decodes, $($report.'0:video'.packets) frames, $tracks audio" $report.ok
}
$last = (files)[-1]
check 'disabled microphone leaves one audio track' (((python -I "$root\tools\verify-mkv.py" $last.FullName | ConvertFrom-Json).PSObject.Properties.Name -like '*:audio').Count -eq 1)
python -I "$root\tools\compare-join.py" $preroll $later | ForEach-Object { "  $_" }
check 'pre-roll join is exact' ($LASTEXITCODE -eq 0)
"engine log:"; Get-Content "$work\appdata\Latch\engine.log" | ForEach-Object { "  $_" }
if ($failures) { "FAILED: $($failures -join '; ')"; exit 1 } else { 'ALL PASSED' }
