# Hook injection policy (hook_policy.rs): hook first at any window size, never into excluded apps or
# anti-cheat games. Isolated: private control pipe (LATCH_PIPE) and settings, so a user's running
# engine is never reached; arms by process id, so no user window can be picked. Anti-cheat is faked by an empty
# folder and by a program's name. -PolicyOnly leaves out Direct3D 12 and the changing swapchains.
param([string]$Bin = 'target\debug', [switch]$PolicyOnly)
$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
$env:LATCH_PIPE = '\\.\pipe\latch-test-policy'
if ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:LATCH_PIPE) { throw 'a policy-check engine is already running' }
$env:LATCH_TEST_NO_VK_REGISTER = '1'
$work = "$root\artifacts\policy"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\out", "$work\plain", "$work\protected\EasyAntiCheat", "$work\browser" | Out-Null
$env:APPDATA = "$work\appdata"
@{ output_directory = "$work\out"; auto_capture = $false; notifications = $false; overlay_notifications = $false; audio = @{ system = $false; microphone = $false }
   hotkeys = @{ save_replay = 'Ctrl+Shift+F13'; toggle_recording = 'Ctrl+Shift+F14'; toggle_replay = 'Ctrl+Shift+F15'; toggle_monitor = 'Ctrl+Shift+F19' } } |
    ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"
$app = "$root\target\release\dx11_target.exe"
Copy-Item $app "$work\plain\windowedgame.exe"; Copy-Item $app "$work\protected\acgame.exe"; Copy-Item $app "$work\browser\chrome.exe"
Copy-Item $app "$work\plain\fakegame_be.exe"
$fail = 0
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
$engine = "$root\$Bin\latch-engine.exe"
function arm($id, [string[]]$backend = @()) { & $engine --arm $id @backend 2>&1 | Out-String | ConvertFrom-Json }
function injected($p) { [bool]((Get-Process -Id $p.Id).Modules | Where-Object ModuleName -eq 'latch_hook.dll') }
function disarm { & $engine --disarm | Out-Null; Start-Sleep 1 }
function rpc([object]$command) {
    $pipe = New-Object IO.Pipes.NamedPipeClientStream('.', $env:LATCH_PIPE.Substring(9), [IO.Pipes.PipeDirection]::InOut)
    try {
        $pipe.Connect(10000)
        $writer = New-Object IO.StreamWriter($pipe, (New-Object Text.UTF8Encoding($false))); $writer.AutoFlush = $true; $writer.NewLine = "`n"
        $writer.WriteLine((@{ version = 1; id = 1; command = $command } | ConvertTo-Json -Depth 20 -Compress))
        (New-Object IO.StreamReader($pipe)).ReadLine() | ConvertFrom-Json
    } finally { $pipe.Dispose() }
}
# The two switches for hooking despite anti-cheat, changed in the running engine.
function allow([bool]$global, [string[]]$games) {
    $config = (rpc 'get_config').config
    $config.allow_hook_with_anti_cheat = $global
    $config.game_profiles = @($games | Where-Object { $_ } | ForEach-Object { @{ exe = $_; hook_despite_anti_cheat = $true } })
    $r = rpc @{ set_config = @{ config = $config } }
    if (-not $r.ok) { throw "settings refused: $($r.error)" }
}
function finish {
    & $engine --shutdown | Out-Null
    Stop-Process -InputObject (@($windowed, $protected, $named, $browser, $d3d12, $d3d12mixed, $d3d12hdr) + $changing | Where-Object { $_ }) -ErrorAction SilentlyContinue
    "engine log:"; Get-Content "$work\engine.log" | Select-String 'capture|hook' | ForEach-Object { "  $_" }
    if ($fail) { "FAILED: $fail"; exit 1 } else { 'ALL PASSED'; exit 0 }
}
$eng = Start-Process $engine -ArgumentList '--serve' -PassThru -WindowStyle Hidden -RedirectStandardError "$work\engine.log"; Start-Sleep 2

$windowed = Start-Process "$work\plain\windowedgame.exe" -ArgumentList 90 -PassThru
$protected = Start-Process "$work\protected\acgame.exe" -ArgumentList 90 -PassThru
$named = Start-Process "$work\plain\fakegame_be.exe" -ArgumentList 90 -PassThru
$browser = Start-Process "$work\browser\chrome.exe" -ArgumentList 90 -PassThru; Start-Sleep 2

$started = Get-Date; $r = arm $windowed.Id; $took = ((Get-Date) - $started).TotalSeconds
check 'small windowed D3D11 app: hook first' ($r.ok -and $r.status.capture_backend -eq 'd3d11-hook') "$($r.error) $($r.status.capture_backend)"
& $engine --disarm | Out-Null; Start-Sleep 1

$started = Get-Date; $r = arm $protected.Id; $took = ((Get-Date) - $started).TotalSeconds
check 'anti-cheat folder beside the game: WGC, armed at once' ($r.ok -and $r.status.capture_backend -eq 'wgc' -and $took -lt 3) "$($r.error) $($r.status.capture_backend) ${took}s"
check 'anti-cheat game was not injected' (-not (injected $protected))
& $engine --disarm | Out-Null; Start-Sleep 1
$r = arm $protected.Id 'hook'
check 'explicit hook request on an anti-cheat game is refused' (-not $r.ok -and $r.error -match 'anti-cheat') $r.error
check 'still not injected after the refused request' (-not (injected $protected))

$r = arm $browser.Id
check 'excluded application (chrome): WGC' ($r.ok -and $r.status.capture_backend -eq 'wgc') "$($r.error) $($r.status.capture_backend)"
check 'excluded application was not injected' (-not (injected $browser))
disarm

foreach ($case in @(@('global switch alone', $true, ''), @("the game's switch alone", $false, 'acgame.exe'), @("another game's switch", $true, 'othergame'))) {
    allow $case[1] $case[2]
    $r = arm $protected.Id
    check "anti-cheat, $($case[0]): WGC" ($r.ok -and $r.status.capture_backend -eq 'wgc') "$($r.error) $($r.status.capture_backend)"
    disarm
    $r = arm $protected.Id 'hook'
    check "anti-cheat, $($case[0]): explicit hook refused, not injected" (-not $r.ok -and $r.error -match 'anti-cheat' -and -not (injected $protected)) $r.error
}
$seen = @((& $engine --status | ConvertFrom-Json).status.protected_programs)
check 'the program and its evidence are in the status, without folders' ($seen.Count -eq 1 -and $seen[0].exe -eq 'acgame' -and $seen[0].evidence -eq 'file EasyAntiCheat') ($seen | ConvertTo-Json -Compress)

allow $true 'acgame.exe', 'fakegame_be', 'chrome'
$r = arm $protected.Id
check 'anti-cheat folder, both switches: hook' ($r.ok -and $r.status.capture_backend -eq 'd3d11-hook' -and (injected $protected)) "$($r.error) $($r.status.capture_backend)"
check 'the status says so' ($r.status.last_error -match 'although it has anti-cheat \(file EasyAntiCheat\)') $r.status.last_error
disarm
$r = arm $named.Id 'hook'
check 'known name, both switches: explicit hook' ($r.ok -and $r.status.capture_backend -eq 'd3d11-hook' -and $r.status.last_error -match 'known game') "$($r.error) $($r.status.capture_backend) $($r.status.last_error)"
check 'newest program first' ((@($r.status.protected_programs).exe -join ',') -eq 'fakegame_be,acgame') (@($r.status.protected_programs).exe -join ',')
disarm
$r = arm $browser.Id 'hook'
check 'excluded application, both switches: still refused' (-not $r.ok -and $r.error -match 'not a game' -and -not (injected $browser)) $r.error
$r = arm $protected.Id
& $engine --start clean | Out-Null; Start-Sleep 2
$before = (& $engine --status | ConvertFrom-Json).status
allow $false 'acgame.exe'; Start-Sleep 2
$after = (& $engine --status | ConvertFrom-Json).status
check 'global switch off during a recording: goes on at once with WGC' ($before.capture_backend -eq 'd3d11-hook' -and $before.recording -and $after.capture_backend -eq 'wgc' -and $after.recording) "$($before.capture_backend) -> $($after.capture_backend), recording $($after.recording)"
& $engine --stop | Out-Null
check 'both parts of the recording are there' (@(Get-ChildItem "$work\out" -Recurse -File).Count -ge 2) (@(Get-ChildItem "$work\out" -Recurse -File).Name -join ', ')
disarm
$r = arm $protected.Id
check 'global switch off again: WGC at the next arming' ($r.ok -and $r.status.capture_backend -eq 'wgc') "$($r.error) $($r.status.capture_backend)"
disarm
New-Item -ItemType Directory "$work\plain\EasyAntiCheat" | Out-Null
$r = arm $windowed.Id
check 'anti-cheat that appears after a hooked capture: WGC at the next arming' ($r.ok -and $r.status.capture_backend -eq 'wgc') "$($r.error) $($r.status.capture_backend)"
disarm
if ($PolicyOnly) { finish }

# Direct3D 12: native hook frames through the unchanged D3D11-compatible slot consumer. Resize
# happens at 3 s, during the first capture. An FP16 swapchain is captured by the hook too (colours: hdr-check.ps1).
$d3d12 = Start-Process "$root\target\release\dx12_target.exe" -ArgumentList 90, '--resize' -PassThru
$d3d12mixed = Start-Process "$root\target\release\dx12_target.exe" -ArgumentList 90, '--load-d3d11' -PassThru
$d3d12hdr = Start-Process "$root\target\release\dx12_target.exe" -ArgumentList 90, '--hdr' -PassThru
Start-Sleep 1
function frames-and-replay($label) {
    Start-Sleep 3
    $s = (& $engine --status | ConvertFrom-Json).status
    & $engine --save | Out-Null
    for ($i = 0; $i -lt 50 -and (& $engine --status | ConvertFrom-Json).status.save_in_progress; $i++) { Start-Sleep -Milliseconds 200 }
    $file = Get-ChildItem "$work\out" -Recurse -Filter *.mkv | Sort-Object LastWriteTime | Select-Object -Last 1
    $ok = $file -and (python -I "$root\tools\verify-mkv.py" $file.FullName | Out-String) -match '"ok": true'
    check "${label}: frames delivered and the replay verifies" ($s.encoded_frames -gt 60 -and $ok) "frames=$($s.encoded_frames) file=$($file.Name)"
    & $engine --disarm | Out-Null; Start-Sleep 1
}
$started = Get-Date; $r = arm $d3d12.Id; $took = ((Get-Date) - $started).TotalSeconds
check 'D3D12-only app: native hook, including a swapchain resize' ($r.ok -and $r.status.capture_backend -eq 'd3d12-hook' -and $took -lt 4) "$($r.error) $($r.status.capture_backend) ${took}s"
check 'D3D12-only app was injected' (injected $d3d12)
frames-and-replay 'D3D12-only app through the hook'
# A game that is still loading: the hook is in it, but nothing is presented within the 5 s it gets at first.
$loading = Start-Process "$root\target\release\dx12_target.exe" -ArgumentList 60, '--loading', 15 -PassThru; Start-Sleep 1
$r = arm $loading.Id
check 'game still loading: WGC meanwhile, without a warning' ($r.ok -and $r.status.capture_backend -eq 'wgc' -and -not $r.status.switching_source -and -not $r.status.last_error) "$($r.error) $($r.status.capture_backend) $($r.status.last_error)"
for ($i = 0; $i -lt 40 -and (& $engine --status | ConvertFrom-Json).status.capture_backend -ne 'd3d12-hook'; $i++) { Start-Sleep -Milliseconds 500 }
$s = (& $engine --status | ConvertFrom-Json).status
check 'game has loaded: the hook takes over by itself' ($s.capture_backend -eq 'd3d12-hook') $s.capture_backend
frames-and-replay 'game that loaded slowly'
Stop-Process -Id $loading.Id -Force -ErrorAction SilentlyContinue
$started = Get-Date; $r = arm $d3d12mixed.Id; $took = ((Get-Date) - $started).TotalSeconds
check 'D3D12 app with d3d11.dll loaded: native hook' ($r.ok -and $r.status.capture_backend -eq 'd3d12-hook' -and $took -lt 4) "$($r.error) $($r.status.capture_backend) ${took}s"
"  (D3D12 + d3d11.dll arm took $([math]::Round($took, 2)) s)"
frames-and-replay 'D3D12 app with d3d11.dll through the hook'
$r = arm $d3d12mixed.Id
check 're-arming the same D3D12 process works' ($r.ok -and $r.status.capture_backend -eq 'd3d12-hook') "$($r.error) $($r.status.capture_backend)"
& $engine --disarm | Out-Null
$started = Get-Date; $r = arm $d3d12hdr.Id; $took = ((Get-Date) - $started).TotalSeconds
check 'D3D12 FP16 app: native hook' ($r.ok -and $r.status.capture_backend -eq 'd3d12-hook' -and $took -lt 4) "$($r.error) $($r.status.capture_backend) ${took}s"
check 'D3D12 FP16 app was injected' (injected $d3d12hdr)
frames-and-replay 'D3D12 FP16 app through the hook'

# A game that changes during a recording to a swapchain the engine cannot use, in the same and in a new
# window: Windows' capture takes over and the recording goes on in the same file.
$changing = @()
foreach ($case in @(@('same window'), @('new window', '--new-window'))) {
    $p = Start-Process $app -ArgumentList (@(40, '--software', 6) + @($case | Select-Object -Skip 1)) -PassThru; $changing += $p
    Start-Sleep 1
    $r = arm $p.Id; $before = $r.status.capture_backend
    & $engine --start | Out-Null
    for ($i = 0; $i -lt 60 -and (& $engine --status | ConvertFrom-Json).status.capture_backend -ne 'wgc'; $i++) { Start-Sleep -Milliseconds 200 }
    $s = (& $engine --status | ConvertFrom-Json).status; $frames = $s.encoded_frames; Start-Sleep 4
    $after = (& $engine --status | ConvertFrom-Json).status
    check "swapchain on another adapter, $($case[0]): from the hook to WGC" ($r.ok -and $before -eq 'd3d11-hook' -and $after.capture_backend -eq 'wgc' -and $after.recording -and $after.encoded_frames - $frames -gt 100) "$($r.error) $before -> $($after.capture_backend) frames=$frames..$($after.encoded_frames) $($after.last_error)"
    & $engine --stop | Out-Null; & $engine --disarm | Out-Null; Start-Sleep 1
    $file = Get-ChildItem "$work\out" -Recurse -Filter *.mkv | Sort-Object LastWriteTime | Select-Object -Last 1
    $times = @(ffprobe -v error -select_streams v -show_entries packet=pts_time -of csv=p=0 $file.FullName | ForEach-Object { [double]($_ -replace ',') })
    $gap = 0; for ($i = 1; $i -lt $times.Count; $i++) { $gap = [math]::Max($gap, $times[$i] - $times[$i - 1]) }
    $valid = (python -I "$root\tools\verify-mkv.py" $file.FullName | Out-String) -match '"ok": true'
    # The app clears to green 0.15 and blue 0.35 (38 and 89) and changing red.
    Remove-Item "$work\pixel.rgb" -ErrorAction SilentlyContinue
    & ffmpeg -v error -y -sseof -1 -i $file.FullName -frames:v 1 -vf 'crop=iw/2:ih/2,scale=1:1' -f rawvideo -pix_fmt rgb24 "$work\pixel.rgb"
    $pixel = if (Test-Path "$work\pixel.rgb") { [IO.File]::ReadAllBytes("$work\pixel.rgb") } else { 0, 0, 0 }
    check "swapchain on another adapter, $($case[0]): one valid recording with the picture to its end" ($valid -and $times[-1] - $times[0] -gt 7 -and $gap -lt 4 -and [math]::Abs($pixel[1] - 38) -lt 15 -and [math]::Abs($pixel[2] - 89) -lt 15) "valid=$valid span=$($times[-1] - $times[0]) gap=$gap rgb=$($pixel -join ',')"
    "      no pictures for $([math]::Round($gap, 2)) s"
}

finish
