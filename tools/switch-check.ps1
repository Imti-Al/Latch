# Source switching: a running game capture changes to the second source (a display or another window) and back
# without ending replay or recording. Isolated: private control pipe (LATCH_PIPE) and settings; arms only the
# repository's test target. The display is really captured, so the files under artifacts\switch-check show
# whatever is on the screen. Leave the mouse and keyboard alone: some checks move the focus between test windows.
param([string]$Bin = 'target\debug')
$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
Assert-NoLatchEngine; Assert-NoFullscreenWindow
$env:LATCH_PIPE = '\\.\pipe\latch-test-switch'
$env:LATCH_TEST_NO_VK_REGISTER = '1'
if ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:LATCH_PIPE) { throw 'a switch-check engine is already running; it has not been touched' }
$engine = "$root\$Bin\latch-engine.exe"
$app = "$root\target\release\dx11_target.exe"
foreach ($needed in $engine, $app) { if (-not (Test-Path $needed)) { throw "missing $needed (build the workspace first)" } }
$work = "$root\artifacts\switch-check"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\out", "$work\apps", "$work\logs" | Out-Null
$env:APPDATA = "$work\appdata"
@{ output_directory = "$work\out"; auto_capture = $false; notifications = $false; overlay_notifications = $false
   overlay_sidebar = $false; vulkan_layer = $false; recording_includes_replay = $false; capture_target = @{ mode = 'any_game' }
   audio = @{ system = $false; microphone = $false }
   hotkeys = @{ save_replay = 'Ctrl+Shift+F13'; toggle_recording = 'Ctrl+Shift+F14'; toggle_replay = 'Ctrl+Shift+F15'; toggle_monitor = 'Ctrl+Shift+F19'; toggle_sidebar = 'Ctrl+Shift+F16' } } |
    ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"
# Separate program names, so that a window source cannot mean the game.
Copy-Item $app "$work\apps\switchgame.exe"; Copy-Item $app "$work\apps\secondwindow.exe"; Copy-Item $app "$work\apps\movingwindow.exe"

Add-Type -Namespace SwitchCheck -Name Native -MemberDefinition @'
[StructLayout(LayoutKind.Sequential)] public struct RECT { public int L, T, R, B; }
[DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
[DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr h, uint message, IntPtr w, IntPtr l);
[DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
[DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int how);
[DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
[DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, IntPtr pid);
[DllImport("user32.dll")] public static extern bool AttachThreadInput(uint a, uint b, bool attach);
[DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
[DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
[DllImport("dwmapi.dll")] public static extern int DwmGetWindowAttribute(IntPtr h, int name, out RECT rect, int size);
[DllImport("ntdll.dll")] public static extern int NtSuspendProcess(IntPtr process);
[DllImport("ntdll.dll")] public static extern int NtResumeProcess(IntPtr process);
// Key 0xE8 is unassigned: it allows the focus change without opening a menu in the target.
public static void Focus(IntPtr h) {
    uint me = GetCurrentThreadId(), front = GetWindowThreadProcessId(GetForegroundWindow(), IntPtr.Zero);
    keybd_event(0xE8, 0, 0, UIntPtr.Zero); keybd_event(0xE8, 0, 2, UIntPtr.Zero);
    AttachThreadInput(me, front, true); SetForegroundWindow(h); AttachThreadInput(me, front, false);
}
'@

$fail = 0; $eng = $null; $script:nextId = 1; $script:targets = @(); $script:launches = 0
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
function wait-for([scriptblock]$condition, [int]$seconds = 10) {
    for ($i = 0; $i -lt $seconds * 10; $i++) {
        if (& $condition) { return $true }
        Start-Sleep -Milliseconds 100
    }
    return [bool](& $condition)
}
function rpc([object]$command) {
    $pipe = New-Object IO.Pipes.NamedPipeClientStream('.', $env:LATCH_PIPE.Substring(9), [IO.Pipes.PipeDirection]::InOut)
    try {
        $pipe.Connect(10000)
        $json = @{ version = 1; id = $script:nextId; command = $command } | ConvertTo-Json -Depth 20 -Compress
        $script:nextId++
        $writer = New-Object IO.StreamWriter($pipe, (New-Object Text.UTF8Encoding($false)))
        $writer.AutoFlush = $true; $writer.NewLine = "`n"; $writer.WriteLine($json)
        $reader = New-Object IO.StreamReader($pipe)
        return ($reader.ReadLine() | ConvertFrom-Json)
    } finally {
        $pipe.Dispose()
    }
}
function status { (rpc 'query_status').status }
function json($value) { $value | ConvertTo-Json -Depth 20 -Compress }
function switch-to([bool]$second) { rpc @{ switch_source = @{ second = $second } } }

# A new output folder per scenario, so that its files cannot be confused with another's.
function configure($scenario, $second = @{ mode = 'game_display' }, [bool]$return = $false, [bool]$keep = $false) {
    $config = (rpc 'get_config').config
    $script:out = "$work\out\$scenario"
    $config.output_directory = $script:out
    $config | Add-Member -Force source_switch @{ second = $second; return_with_game = $return; keep_after_game = $keep }
    $reply = rpc @{ set_config = @{ config = $config } }
    check "${scenario}: settings accepted" $reply.ok $reply.error
}

# Test targets share the console: a console of their own would come to the front over them.
function start-target($name, [int]$x, [int]$y, [int]$width = 0, [int]$height = 0) {
    $script:launches++
    $p = Start-Process "$work\apps\$name.exe" -ArgumentList 600 -NoNewWindow -PassThru -RedirectStandardError "$work\logs\${name}_$($script:launches).log"
    $script:targets += $p
    if (-not (wait-for { $p.Refresh(); $p.MainWindowHandle -ne [IntPtr]::Zero } 10)) { throw "$name opened no window" }
    # Topmost on the primary display, so the display picture keeps changing. 0x50: show without activating.
    $flags = 0x50; if (-not $width) { $flags = 0x51 }
    [void][SwitchCheck.Native]::SetWindowPos($p.MainWindowHandle, [IntPtr](-1), $x, $y, $width, $height, $flags)
    Start-Sleep -Seconds 1
    $p
}
function stop-target($p) { if ($p -and -not $p.HasExited) { Stop-Process -InputObject $p -Force -ErrorAction SilentlyContinue; [void]$p.WaitForExit(5000) } }
function focus($p) {
    for ($i = 0; $i -lt 3; $i++) {
        [SwitchCheck.Native]::Focus($p.MainWindowHandle); Start-Sleep -Milliseconds 300
        if ([SwitchCheck.Native]::GetForegroundWindow() -eq $p.MainWindowHandle) { return $true }
    }
    $false
}

function arm($game, $backend = $null) {
    $reply = rpc @{ start_capture = @{ pid = $game.Id; backend = $backend } }
    Start-Sleep 2
    $reply
}
function disarm { [void](rpc 'stop_capture'); Start-Sleep 1 }
function growing { $first = (status).encoded_frames; Start-Sleep 2; $second = (status).encoded_frames; ($second - $first) -gt 30 }
function wait-second { wait-for { $s = status; $s.second_source -and -not $s.switching_source } 8 }
function wait-game { wait-for { $s = status; -not $s.second_source -and -not $s.switching_source } 8 }

function recordings { @(Get-ChildItem $script:out -Recurse -Filter *.mkv -ErrorAction SilentlyContinue | Where-Object Name -notmatch '_Replay') }
function replays { @(Get-ChildItem $script:out -Recurse -Filter *.mkv -ErrorAction SilentlyContinue | Where-Object Name -match '_Replay') }
function verify-file($label, $file, [double]$atLeast, [double]$gapLimit = 1) {
    if (-not $file) { check "${label}: file exists" $false; return }
    $report = python -I "$root\tools\verify-mkv.py" $file.FullName | Out-String
    check "${label}: decodes without errors" ($report -match '"ok": true') $report
    $times = @(ffprobe -v error -select_streams v:0 -show_entries packet=pts_time -of csv=p=0 $file.FullName |
        Where-Object { $_ -match '\d' } | ForEach-Object { [double]($_ -replace ',') })
    $gap = 0.0; $back = 0
    for ($i = 1; $i -lt $times.Count; $i++) {
        $step = $times[$i] - $times[$i - 1]
        if ($step -le 0) { $back++ }
        if ($step -gt $gap) { $gap = $step }
    }
    $span = 0.0; if ($times.Count) { $span = $times[-1] - $times[0] }
    check "${label}: video timestamps strictly increase" ($times.Count -gt 1 -and $back -eq 0) "backward=$back packets=$($times.Count)"
    check "${label}: no video gap over $gapLimit s, at least $atLeast s long" ($gap -le $gapLimit -and $span -ge $atLeast) "gap=$gap span=$span"
    $sizes = @(ffprobe -v error -select_streams v:0 -show_entries frame=width,height -of csv=p=0 $file.FullName |
        Where-Object { $_ -match '\d' } | ForEach-Object { $_.TrimEnd(',') } | Sort-Object -Unique)
    check "${label}: one video size" ($sizes.Count -eq 1) ($sizes -join ' ')
}
# Width and height of the video, and the first and last column of one row that is not black.
function picture-bounds($file, [double]$seconds, [double]$row = 0.6) {
    $size = @((ffprobe -v error -select_streams v:0 -show_entries stream=width,height -of csv=p=0 $file | Select-Object -First 1) -split ',')
    $width = [int]$size[0]; $height = [int]$size[1]
    $raw = "$work\frame.rgb"; Remove-Item $raw -ErrorAction SilentlyContinue
    $at = $seconds.ToString([Globalization.CultureInfo]::InvariantCulture)
    ffmpeg -v error -y -ss $at -i $file -frames:v 1 -f rawvideo -pix_fmt rgb24 $raw
    if (-not (Test-Path $raw)) { return $null }
    $bytes = [IO.File]::ReadAllBytes($raw)
    $start = [int][math]::Floor($height * $row) * $width * 3
    $left = -1; $right = -1
    for ($x = 0; $x -lt $width; $x++) {
        $o = $start + $x * 3
        if ([math]::Max($bytes[$o], [math]::Max($bytes[$o + 1], $bytes[$o + 2])) -gt 24) {
            if ($left -lt 0) { $left = $x }
            $right = $x
        }
    }
    $middle = $start + [int]($width / 2) * 3
    [pscustomobject]@{ Width = $width; Height = $height; Left = $left; Right = $right; Green = $bytes[$middle + 1]; Blue = $bytes[$middle + 2] }
}
function stop-and-save {
    $stopped = rpc 'stop_recording'
    $saved = rpc 'save_replay'
    Start-Sleep -Milliseconds 300
    $done = wait-for { -not (status).save_in_progress -and (replays).Count -ge 1 } 30
    check 'recording stops and the replay is saved' ($stopped.ok -and $saved.ok -and $done) "$($stopped.error) $($saved.error)"
}

try {
    $eng = Start-Process $engine -ArgumentList '--serve' -PassThru -WindowStyle Hidden -RedirectStandardError "$work\engine.log"
    if (-not (wait-for { try { (rpc 'query_status').ok } catch { $false } } 15)) { throw 'the engine does not answer' }

    # Windows sends no pictures of a still display; this window keeps it moving.
    $moving = start-target 'movingwindow' 850 500
    # No capture, and a display capture.
    $r = switch-to $true
    check 'no capture: switching is refused with an error' (-not $r.ok -and $r.error) (json $r)
    check 'no capture: nothing to switch' (-not (status).can_switch_source)
    [void](rpc @{ set_capture_target = @{ target = @{ mode = 'display'; index = 0 } } })
    $r = rpc @{ start_capture = @{ pid = $null; backend = $null } }; Start-Sleep 2
    $s = status
    check 'display capture: armed, cannot switch' ($r.ok -and $s.capturing -and -not $s.can_switch_source -and -not $s.second_source) "$($r.error) $(json $s)"
    $r = switch-to $true
    check 'display capture: switching is refused with a clear error' (-not $r.ok -and $r.error -match 'display|game|switch') "$($r.error)"
    check 'display capture: goes on after the refusal' ((status).capturing -and (growing))
    disarm
    [void](rpc @{ set_capture_target = @{ target = @{ mode = 'any_game' } } })

    # The game to its display and back, three times, then cancelling a change.
    configure 'display'
    $game = start-target 'switchgame' 100 100
    $r = arm $game
    $s = status
    check 'game capture: hook, can switch, no second source' ($r.ok -and $s.capture_backend -eq 'd3d11-hook' -and $s.can_switch_source -and -not $s.second_source -and -not $s.switching_source) "$($r.error) $(json $s)"
    $r = rpc @{ start_recording = @{ include_replay = $false } }
    check 'recording starts' $r.ok $r.error
    Start-Sleep 3
    foreach ($round in 1..3) {
        $r = switch-to $true
        $arrived = wait-second; $s = status
        check "round ${round}: display shown through WGC while recording" ($r.ok -and $arrived -and $s.second_source -match '^Display \d+$' -and $s.capture_backend -eq 'wgc' -and $s.recording -and $s.can_switch_source) "$($r.error) $(json $s)"
        check "round ${round}: frames grow on the display" (growing)
        $r = switch-to $false
        $arrived = wait-game; $s = status
        check "round ${round}: back to the game through the hook" ($r.ok -and $arrived -and $s.capture_backend -eq 'd3d11-hook' -and $s.recording) "$($r.error) $(json $s)"
        check "round ${round}: frames grow on the game" (growing)
    }
    # A suspended game delivers no picture, so the change back stays pending long enough to cancel it.
    [void](switch-to $true); [void](wait-second)
    [void][SwitchCheck.Native]::NtSuspendProcess($game.Handle)
    try {
        $r = switch-to $false; Start-Sleep 1; $s = status
        check 'a change back to a game without pictures stays pending' ($r.ok -and $s.switching_source -and $s.second_source) "$($r.error) $(json $s)"
        $r = switch-to $true; Start-Sleep 1; $s = status
        check 'naming the shown source cancels the pending change' ($r.ok -and -not $s.switching_source -and $s.second_source -and $s.recording) "$($r.error) $(json $s)"
    } finally {
        [void][SwitchCheck.Native]::NtResumeProcess($game.Handle)
    }
    Start-Sleep 2
    check 'the cancelled change does not happen when the game presents again' ([bool](status).second_source)
    [void](switch-to $false); [void](wait-game); Start-Sleep 2
    stop-and-save
    check 'one recording and one replay across all changes' ((recordings).Count -eq 1 -and (replays).Count -eq 1) "recordings=$((recordings).Count) replays=$((replays).Count)"
    verify-file 'display, recording' (recordings | Select-Object -First 1) 20
    verify-file 'display, replay' (replays | Select-Object -First 1) 20
    disarm

    # A display that does not exist.
    configure 'missing' @{ mode = 'display'; name = '\\.\DISPLAY99' }
    [void](arm $game)
    $r = switch-to $true; Start-Sleep 1; $s = status
    check 'missing display: error' (-not $r.ok -and $r.error) (json $r)
    check 'missing display: the game capture goes on' ($s.capturing -and -not $s.second_source -and -not $s.switching_source -and $s.capture_backend -eq 'd3d11-hook' -and (growing)) (json $s)
    disarm

    stop-target $moving

    # Another program's window, of another shape. Its end is a surprise: attaching to the game again takes about 1 s.
    configure 'window' @{ mode = 'window'; exe = 'secondwindow.exe' }
    $second = start-target 'secondwindow' 850 40 360 700
    [void](arm $game)
    [void](rpc @{ start_recording = @{ include_replay = $false } }); Start-Sleep 2
    $r = switch-to $true
    $arrived = wait-second; $s = status
    check 'window source: shown through WGC' ($r.ok -and $arrived -and $s.capture_backend -eq 'wgc' -and $s.recording) "$($r.error) $(json $s)"
    $from = (status).recording_seconds; Start-Sleep 4; $middle = ($from + (status).recording_seconds) / 2
    $frame = New-Object SwitchCheck.Native+RECT
    [void][SwitchCheck.Native]::DwmGetWindowAttribute($second.MainWindowHandle, 9, [ref]$frame, 16)
    [void][SwitchCheck.Native]::PostMessageW($second.MainWindowHandle, 0x10, [IntPtr]::Zero, [IntPtr]::Zero)
    $returned = wait-game; Start-Sleep 2; $s = status
    check 'window source closed: back to the game by itself' ($returned -and $s.capturing -and $s.recording -and $s.capture_backend -eq 'd3d11-hook') (json $s)
    stop-and-save
    $file = recordings | Select-Object -First 1
    verify-file 'window, recording' $file 6 2
    verify-file 'window, replay' (replays | Select-Object -First 1) 6 2
    if ($file -and $frame.B -gt $frame.T) {
        $picture = picture-bounds $file.FullName $middle
        if ($picture) {
            $expected = $picture.Height * ($frame.R - $frame.L) / ($frame.B - $frame.T)
            $shown = $picture.Right - $picture.Left + 1
            check 'window source: black bars left and right' ($picture.Left -gt 8 -and $picture.Right -lt $picture.Width - 9 -and [math]::Abs($picture.Left - ($picture.Width - 1 - $picture.Right)) -le 8) (json $picture)
            check 'window source: not stretched' ([math]::Abs($shown - $expected) -le 24) "width=$shown expected=$expected $(json $picture)"
            check "window source: the window's colour is in the middle" ([math]::Abs($picture.Green - 38) -lt 15 -and [math]::Abs($picture.Blue - 89) -lt 15) (json $picture)
        } else { check 'window source: a frame could be extracted' $false "at $middle s" }
    }
    stop-target $second
    disarm

    # A second source that stands still (its program is suspended) and is minimised.
    configure 'still' @{ mode = 'window'; exe = 'secondwindow.exe' }
    $second = start-target 'secondwindow' 850 40 360 700
    [void](arm $game)
    [void](switch-to $true)
    check 'still: window shown' (wait-second)
    [void][SwitchCheck.Native]::NtSuspendProcess($second.Handle)
    try {
        Start-Sleep 2
        [void](rpc @{ start_recording = @{ include_replay = $false } })
        check 'still: the recording starts without a new picture' (wait-for { (recordings).Count -eq 1 } 3)
        Start-Sleep 5
    } finally {
        [void][SwitchCheck.Native]::NtResumeProcess($second.Handle)
    }
    stop-and-save
    verify-file 'still, recording' (recordings | Select-Object -First 1) 4 1.2
    verify-file 'still, replay' (replays | Select-Object -First 1) 8 1.2
    [void][SwitchCheck.Native]::NtSuspendProcess($game.Handle)
    try {
        [void](switch-to $false); Start-Sleep 1
        [void][SwitchCheck.Native]::ShowWindow($second.MainWindowHandle, 7); Start-Sleep 1
        $r = switch-to $true; Start-Sleep 1; $s = status
        check 'still: a return is cancelled also when the window was minimised' ($r.ok -and $s.second_source -and -not $s.switching_source) "$($r.error) $(json $s)"
    } finally {
        [void][SwitchCheck.Native]::NtResumeProcess($game.Handle)
    }
    stop-target $second
    disarm

    # The game closes while the display is shown.
    $moving = start-target 'movingwindow' 850 500
    foreach ($keep in $false, $true) {
        $label = 'game-closes'; if ($keep) { $label = 'game-closes-keep' }
        configure $label -keep $keep
        stop-target $game; $game = start-target 'switchgame' 100 100
        [void](arm $game)
        [void](rpc @{ start_recording = @{ include_replay = $false } }); Start-Sleep 2
        [void](switch-to $true)
        check "${label}: display shown" (wait-second)
        Start-Sleep 2
        stop-target $game
        if ($keep) {
            Start-Sleep 6; $s = status
            check "${label}: capture and recording go on" ($s.capturing -and $s.recording -and $s.second_source) (json $s)
            check "${label}: nothing to switch back to" (-not $s.can_switch_source) (json $s)
            $r = switch-to $false
            check "${label}: switching back is refused" (-not $r.ok -and $r.error) (json $r)
            [void](rpc 'stop_recording'); disarm
        } else {
            $ended = wait-for { $s = status; -not $s.capturing -and -not $s.recording } 15
            check "${label}: the capture ends" $ended (json (status))
            if (-not $ended) { [void](rpc 'stop_recording'); disarm }
        }
        Start-Sleep 2
        check "${label}: the recording is saved" ((recordings).Count -eq 1) "files=$((recordings).Count)"
        $atLeast = 3; if ($keep) { $atLeast = 8 }
        verify-file "$label, recording" (recordings | Select-Object -First 1) $atLeast
    }

    stop-target $moving

    # Back by itself when the game comes to the front again.
    configure 'return' -return $true
    $game = start-target 'switchgame' 100 100
    $second = start-target 'secondwindow' 850 100
    [void](arm $game)
    check 'return: the game window is in front' (focus $game)
    [void](switch-to $true)
    check 'return: display shown' (wait-second)
    Start-Sleep 3
    check 'return: stays on the display while the game is still in front' ([bool](status).second_source -and [SwitchCheck.Native]::GetForegroundWindow() -eq $game.MainWindowHandle) (json (status))
    check 'return: another window comes to the front' (focus $second)
    Start-Sleep 2
    check 'return: stays on the display meanwhile' ([bool](status).second_source)
    check 'return: the game window comes to the front' (focus $game)
    $returned = wait-game; $s = status
    check 'return: back to the game by itself' ($returned -and $s.capture_backend -eq 'd3d11-hook') (json $s)
    stop-target $second
    disarm

    # A game captured through WGC.
    configure 'wgc'
    stop-target $game; $game = start-target 'switchgame' 100 100
    $r = arm $game 'wgc'
    $s = status
    check 'WGC game: armed, can switch' ($r.ok -and $s.capture_backend -eq 'wgc' -and $s.can_switch_source) "$($r.error) $(json $s)"
    [void](rpc @{ start_recording = @{ include_replay = $false } }); Start-Sleep 3
    $r = switch-to $true
    $arrived = wait-second; $s = status
    check 'WGC game: display shown' ($r.ok -and $arrived -and $s.second_source -match '^Display \d+$' -and $s.recording) "$($r.error) $(json $s)"
    check 'WGC game: frames grow on the display' (growing)
    $r = switch-to $false
    $arrived = wait-game; $s = status
    check 'WGC game: back to the game' ($r.ok -and $arrived -and $s.capture_backend -eq 'wgc' -and $s.recording) "$($r.error) $(json $s)"
    check 'WGC game: frames grow on the game' (growing)
    stop-and-save
    verify-file 'WGC game, recording' (recordings | Select-Object -First 1) 6
    verify-file 'WGC game, replay' (replays | Select-Object -First 1) 6
    disarm
} catch {
    check 'the script ran to the end' $false "$_ (line $($_.InvocationInfo.ScriptLineNumber))"
} finally {
    if ($eng -and -not $eng.HasExited) {
        try { [void](rpc 'shutdown') } catch {}
        if (-not $eng.WaitForExit(5000)) { Stop-Process -InputObject $eng -Force -ErrorAction SilentlyContinue }
    }
    foreach ($p in $script:targets) { stop-target $p }
}
"engine log:"; Get-Content "$work\engine.log" -ErrorAction SilentlyContinue | Select-String 'capture|hook|switch|source' | ForEach-Object { "  $_" }
if ($fail) { "FAILED: $fail"; exit 1 } else { 'ALL PASSED' }
