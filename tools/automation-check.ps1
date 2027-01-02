# Isolated check of automatic capture, game profiles, audio tracks, screenshots, push-to-talk and the storage limit. Private pipe,
# settings and output folder; the only windows are this script's own dx11_target test apps. The microphone
# track is recorded with the talk key up, so no sound from the room is ever stored.
param([string]$Bin = 'target\debug')
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
Assert-NoLatchEngine; Assert-NoFullscreenWindow
$names = 'LATCH_PIPE', 'APPDATA', 'LATCH_TEST_NO_VK_REGISTER', 'LATCH_TEST_STORAGE_LIMIT'
$old = @{}; foreach ($name in $names) { $old[$name] = [Environment]::GetEnvironmentVariable($name) }
$env:LATCH_PIPE = '\\.\pipe\latch-test-automation'
$env:LATCH_TEST_NO_VK_REGISTER = '1'
if ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:LATCH_PIPE) { throw 'an automation-check engine is already running' }
$work = "$root\artifacts\automation"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
$out = "$work\out"
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$out\old" | Out-Null
$env:APPDATA = "$work\appdata"
function write-config($auto, $target, $limit, $ignore, $profiles = @(), $system = $false, $tracks = 'separate') {
    @{ output_directory = $out; notifications = $false; overlay_notifications = $false
       auto_capture = $auto; auto_capture_ignore = @($ignore); capture_target = $target; storage_limit_gb = $limit
       game_profiles = @($profiles)
       audio = @{ system = $system; microphone = $true; microphone_mode = 'push_to_talk'; tracks = $tracks }
       hotkeys = @{ save_replay = 'Ctrl+Alt+Shift+F13'; toggle_recording = 'Ctrl+Alt+Shift+F14'; toggle_replay = 'Ctrl+Alt+Shift+F15'; toggle_monitor = 'Ctrl+Alt+Shift+F19'
                    toggle_sidebar = 'Ctrl+Alt+Shift+F16'; screenshot = 'Ctrl+Alt+Shift+F17'; push_to_talk = 'F24' } } |
        ConvertTo-Json -Depth 5 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"
}
Add-Type -AssemblyName System.Drawing
Add-Type -Namespace AU -Name W -MemberDefinition @"
[DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
[DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
[DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c, string t);
[DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, IntPtr pid);
[DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
[DllImport("user32.dll")] public static extern bool AttachThreadInput(uint a, uint b, bool attach);
[DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte s, uint f, UIntPtr e);
[DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
public static uint FrontProcess() { uint pid; GetWindowThreadProcessId(GetForegroundWindow(), out pid); return pid; }
// An unassigned key: Alt would open the system menu of an app already in front, and the app stops presenting.
public static bool Focus(IntPtr h) {
    uint fg = GetWindowThreadProcessId(GetForegroundWindow(), IntPtr.Zero), me = GetCurrentThreadId();
    keybd_event(0xE8, 0, 0, UIntPtr.Zero); keybd_event(0xE8, 0, 2, UIntPtr.Zero);
    AttachThreadInput(me, fg, true); SetForegroundWindow(h); AttachThreadInput(me, fg, false);
    return GetForegroundWindow() == h;
}
"@
$engine = "$root\$Bin\latch-engine.exe"; $target = "$root\target\release\dx11_target.exe"
$script:fail = 0; $script:eng = $null; $script:apps = @()
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
# 'Stop' would turn the client's stderr into an exception while the engine is still starting.
function send([string[]]$arguments) { $ErrorActionPreference = 'Continue'; & $engine @arguments 2>$null | Out-String | ConvertFrom-Json }
function capturing { (send '--status').status.capturing }
function wait-for([scriptblock]$condition, [int]$seconds = 10) {
    for ($i = 0; $i -lt $seconds * 5; $i++) { if (& $condition) { return $true }; Start-Sleep -Milliseconds 200 }
    return [bool](& $condition)
}
function start-engine { $script:eng = Start-Process $engine -ArgumentList '--serve' -PassThru -WindowStyle Hidden -RedirectStandardError "$work\engine-$(Get-Random).log"; [void](wait-for { (send '--status').ok }) }
function stop-engine { if ($script:eng -and -not $script:eng.HasExited) { [void](send '--shutdown'); if (-not $script:eng.WaitForExit(10000)) { Stop-Process -Id $script:eng.Id -Force } } }
# The test app is a console program. With a console of its own, Windows Terminal opens a window for it that comes to
# the front shortly after the app's window; so it shares the console of this script.
function start-app([string]$exe, [string[]]$arguments = @('120')) {
    $app = Start-Process $exe -ArgumentList $arguments -PassThru -NoNewWindow; $script:apps += $app
    [void](wait-for { $app.Refresh(); $app.MainWindowHandle -ne [IntPtr]::Zero }); $app
}
function to-front { [void][AU.W]::Focus($app.MainWindowHandle) }
# 'Not captured' proves something only while the test app really is the window in front.
function front-name { (Get-Process -Id ([AU.W]::FrontProcess()) -ErrorAction SilentlyContinue).ProcessName }
function in-front { [AU.W]::GetForegroundWindow() -eq $app.MainWindowHandle }
function check-left-alone($name) { $front = in-front; $on = capturing; check $name ($front -and -not $on) "in front: $(front-name), capturing=$on" }
function check-armed($name) { $on = wait-for { capturing } 12; check $name $on "in front: $(front-name)" }
function to-shell { [void][AU.W]::Focus([AU.W]::FindWindowW('Shell_TrayWnd', [NullString]::Value)); Start-Sleep -Milliseconds 500 }
function pictures { @(Get-ChildItem $out -Recurse -Filter *.png -ErrorAction SilentlyContinue) }

try {
    'automatic capture'
    write-config $false @{ mode = 'window'; exe = 'dx11_target' } 0 @()
    to-shell; start-engine
    $app = start-app $target; to-front
    Start-Sleep 4
    check-left-alone 'off by default: nothing is armed'
    to-shell; stop-engine
    write-config $true @{ mode = 'window'; exe = 'dx11_target' } 0 @(); start-engine
    Start-Sleep 2
    check 'a program in the background is not armed' (-not (capturing))
    to-front
    check-armed 'the chosen program is armed when it comes to the front'
    $picture = (send '--screenshot').ok
    check 'a screenshot of the capture is saved' ($picture -and (wait-for { @(pictures).Count -eq 1 }))
    if (@(pictures).Count) {
        Start-Sleep -Milliseconds 500
        $image = [Drawing.Image]::FromFile((pictures)[0].FullName); $pixel = $image.GetPixel([int]($image.Width / 2), [int]($image.Height / 2)); $size = "$($image.Width)x$($image.Height)"; $image.Dispose()
        # The test app clears to (varying, 0.15, 0.35).
        check 'the picture has the right colours' ([math]::Abs($pixel.G - 38) -le 3 -and [math]::Abs($pixel.B - 89) -le 3) "$pixel $size"
    }
    [void](send '--disarm')
    to-shell; to-front; Start-Sleep 4
    check-left-alone 'a capture the user stopped stays off'
    Stop-Process $app; Start-Sleep 1
    $app = start-app $target; to-front
    check-armed 'a new start of the program is armed again'
    Stop-Process $app
    check 'capture ends with the program' (wait-for { -not (capturing) })

    to-shell; stop-engine
    write-config $true @{ mode = 'any_game' } 0 @(); start-engine
    $app = start-app $target; to-front; Start-Sleep 4
    check-left-alone 'a small window is not a fullscreen game'
    Stop-Process $app; Start-Sleep 1
    $app = start-app $target @('60', '--borderless'); to-front
    check-armed 'a fullscreen game is armed'
    Stop-Process $app; to-shell; stop-engine
    write-config $true @{ mode = 'any_game' } 0 @('dx11_target.exe'); start-engine
    $app = start-app $target @('60', '--borderless'); to-front; Start-Sleep 4
    check-left-alone 'an ignored program is left alone'
    Stop-Process $app; to-shell; stop-engine

    'game profiles'
    function last-capture { Get-ChildItem "$work\engine-*.log" | Sort-Object LastWriteTime | Select-Object -Last 1 | Get-Content | Where-Object { $_ -like 'capture: dx11_target at *' } | Select-Object -Last 1 }
    write-config $false @{ mode = 'any_game' } 0 @() @(@{ exe = 'DX11_target.exe'; auto_capture = $true; capture = 'wgc'; bitrate_mbps = 33; replay_seconds = 3; microphone = $false }); start-engine
    $app = start-app $target; to-front
    check-armed 'a program with its own rule is armed at any size, with automatic capture off'
    $s = (send '--status').status
    check 'its capture method is used' ($s.capture_backend -eq 'wgc') $s.capture_backend
    check 'its bitrate is used' ((last-capture) -like '* 33 Mbps') (last-capture)
    check 'its microphone choice is used' (@($s.audio | Where-Object source -eq 'microphone').Count -eq 0)
    Start-Sleep 9
    $s = (send '--status').status
    check 'its replay length is used' ($s.retained_seconds -gt 1 -and $s.retained_seconds -lt 7) $s.retained_seconds
    [void](send '--disarm')
    $r = send @('--arm', "$($app.Id)", 'hook')
    check 'an explicit backend beats the profile' ($r.status.capture_backend -eq 'd3d11-hook') "$($r.error) $($r.status.capture_backend)"
    Stop-Process $app; to-shell; stop-engine
    write-config $true @{ mode = 'any_game' } 0 @() @(@{ exe = 'dx11_target'; auto_capture = $false }); start-engine
    $app = start-app $target @('60', '--borderless'); to-front; Start-Sleep 4
    check-left-alone 'a program switched off in its profile is left alone'
    Stop-Process $app; to-shell; stop-engine
    # The display shows the desktop: the capture stays in memory and nothing is saved.
    write-config $false @{ mode = 'any_game' } 0 @() @(@{ exe = 'dx11_target'; capture = 'display' }); start-engine
    $app = start-app $target; $r = send @('--arm', "$($app.Id)")
    $display = (send '--sources').monitors | Where-Object { (last-capture) -like "* at $($_.width)x$($_.height),*" }
    check 'a whole display is captured under the name of the game' ($r.ok -and $r.status.executable -eq 'dx11_target' -and $display) "$($r.error) $(last-capture)"
    Stop-Process $app
    check 'the display capture ends with the game' (wait-for { -not (capturing) })
    to-shell; stop-engine

    'audio tracks'
    $app = start-app $target
    # Records with the test app's profile and returns the checked file with its audio streams.
    function record-tracks($general, $profile) {
        $profiles = @(); if ($profile) { $profiles = @(@{ exe = 'dx11_target'; audio_tracks = $profile }) }
        write-config $false @{ mode = 'any_game' } 0 @() $profiles $true $general; start-engine
        $r = send @('--arm', "$($app.Id)"); if (-not $r.ok) { throw "arm failed: $($r.error)" }
        [void](send @('--start', 'clean')); Start-Sleep 5; [void](send '--stop')
        $levels = @((send '--status').status.audio).Count
        stop-engine
        $file = @(Get-ChildItem "$out\dx11_target" -Filter *.mkv | Sort-Object LastWriteTime)[-1].FullName
        $report = python -I "$root\tools\verify-mkv.py" $file | ConvertFrom-Json
        $audio = @($report.PSObject.Properties | Where-Object { $_.Name -like '*:audio' } | ForEach-Object { $_.Value })
        [pscustomobject]@{ ok = $report.ok; audio = $audio; video = $report.'0:video'.span_s; sources = $levels; text = ($report | ConvertTo-Json -Compress) }
    }
    $r = record-tracks 'separate' $null
    check 'separate: one track per source' ($r.ok -and $r.audio.Count -eq 2) $r.text
    $r = record-tracks 'mixed' $null
    check 'mixed: both sources in one track' ($r.ok -and $r.audio.Count -eq 1 -and $r.sources -eq 2) $r.text
    check 'the mixed track has no gaps and is as long as the video' ($r.audio[0].gaps -eq 0 -and [math]::Abs($r.audio[0].span_s - $r.video) -lt 0.3) $r.text
    $r = record-tracks 'separate' 'mixed'
    check 'a game profile chooses mixed' ($r.ok -and $r.audio.Count -eq 1) $r.text
    $r = record-tracks 'mixed' 'separate'
    check 'a game profile chooses separate' ($r.ok -and $r.audio.Count -eq 2) $r.text
    Stop-Process $app

    'screenshot without a capture'
    write-config $false @{ mode = 'any_game' } 0 @(); start-engine
    $app = start-app $target; to-front; Start-Sleep -Milliseconds 500
    $before = @(pictures).Count
    check 'the window in front is saved' ((send '--screenshot').ok -and (wait-for { @(pictures).Count -eq $before + 1 }))
    check 'no capture was started for it' (-not (capturing))
    stop-engine

    'storage limit and push-to-talk'
    $bytes = New-Object byte[] 1000000
    $oldest = "$out\old\old_2026-01-01_00-00-00.mkv"; $newer = "$out\old\old_2026-01-02_00-00-00_Replay.mkv"; $renamed = "$out\old\best moment.mkv"
    foreach ($file in $oldest, $newer, $renamed) { [IO.File]::WriteAllBytes($file, $bytes) }
    $env:LATCH_TEST_STORAGE_LIMIT = '1500000'
    write-config $false @{ mode = 'any_game' } 5 @(); start-engine
    Start-Sleep 1
    check 'starting with a limit deletes nothing' ((Test-Path $oldest) -and (Test-Path $newer))
    $armed = send @('--arm', "$($app.Id)")
    check 'test app is captured' $armed.ok $armed.error
    [void](send @('--start', 'clean')); Start-Sleep 3; [void](send '--stop')
    check 'after a save the oldest recording is deleted' (wait-for { -not (Test-Path $oldest) })
    Start-Sleep 1
    check 'newer and renamed recordings stay' ((Test-Path $newer) -and (Test-Path $renamed))
    $video = @(Get-ChildItem "$out\dx11_target" -Filter *.mkv | Sort-Object LastWriteTime)[-1].FullName
    # Windows PowerShell 5.1 turns ffmpeg's stderr into errors.
    $ErrorActionPreference = 'Continue'
    $volume = & ffmpeg -hide_banner -i $video -map 0:a:0 -af volumedetect -f null - 2>&1 | Out-String
    $ErrorActionPreference = 'Stop'
    check 'the microphone track exists and is silent while the key is up' ($volume -match 'max_volume: -(9[01])\.\d dB') ([regex]::Match($volume, 'max_volume.*').Value)
} finally {
    stop-engine
    foreach ($app in $script:apps) { if (-not $app.HasExited) { Stop-Process -Id $app.Id -Force -ErrorAction SilentlyContinue } }
    foreach ($name in $names) { [Environment]::SetEnvironmentVariable($name, $old[$name]) }
}
if ($fail) { "FAILED: $fail"; exit 1 } else { 'ALL PASSED' }
