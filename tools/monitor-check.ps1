# Performance monitor check with the test games: the window for games without the hook (values, click-through, focus,
# hidden from other captures), drawing in the game, status indicators, the shortcut's command. Private settings and
# pipe. FPS without the hook needs the user in "Performance Log Users"; without that its part is skipped.
param([string]$Bin = 'target\debug', [string]$Target = 'target\release\dx11_target.exe',
    [string]$Target12 = 'target\release\dx12_target.exe')
$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
Assert-NoLatchEngine
Assert-NoFullscreenWindow
$work = "$root\artifacts\monitor"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\out" | Out-Null
$oldAppData = $env:APPDATA; $env:APPDATA = "$work\appdata"
$oldPipe = $env:LATCH_PIPE; $env:LATCH_PIPE = '\\.\pipe\latch-test-monitor'
@{ output_directory = "$work\out"; auto_capture = $false; notifications = $false; audio = @{ system = $false; microphone = $false }
   monitor = @{ view = 'panel'; detail = 'full'; background = 100; visible_to_capture = $true; fps_without_hook = $true }
   hotkeys = @{ save_replay = 'Ctrl+Shift+F13'; toggle_recording = 'Ctrl+Shift+F14'; toggle_replay = 'Ctrl+Shift+F15'
                screenshot = 'Ctrl+Shift+F16'; toggle_monitor = 'Ctrl+Shift+F17' } } |
    ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -Namespace M -Name W -MemberDefinition @"
[DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
[DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c, string t);
[DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
[DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
[DllImport("user32.dll")] public static extern int GetWindowLongW(IntPtr h, int i);
[DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
[DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
[DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte s, uint f, UIntPtr e);
[DllImport("user32.dll")] public static extern bool GetWindowDisplayAffinity(IntPtr h, out int a);
public struct RECT { public int L,T,R,B; }
"@
[void][M.W]::SetProcessDPIAware()
$fail = 0
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
function rpc([object]$command) {
    $pipe = New-Object IO.Pipes.NamedPipeClientStream('.', $env:LATCH_PIPE.Substring(9), [IO.Pipes.PipeDirection]::InOut)
    try {
        $pipe.Connect(10000)
        $writer = New-Object IO.StreamWriter($pipe, (New-Object Text.UTF8Encoding($false)))
        $writer.AutoFlush = $true; $writer.NewLine = "`n"
        $writer.WriteLine((@{ version = 1; id = 1; command = $command } | ConvertTo-Json -Depth 20 -Compress))
        return ((New-Object IO.StreamReader($pipe)).ReadLine() | ConvertFrom-Json)
    } finally { $pipe.Dispose() }
}
function configure([scriptblock]$edit) {
    $config = (rpc 'get_config').config
    & $edit $config
    $answer = rpc @{ set_config = @{ config = $config } }
    if (-not $answer.ok) { "FAIL  settings: $($answer.error)"; $script:fail++ }
}
function monitor-window { [M.W]::FindWindowW('LatchMonitor', [NullString]::Value) }
function shown { $window = monitor-window; $window -ne [IntPtr]::Zero -and [M.W]::IsWindowVisible($window) }
function picture($name, [Drawing.Rectangle]$area) {
    $bitmap = New-Object Drawing.Bitmap $area.Width, $area.Height
    [Drawing.Graphics]::FromImage($bitmap).CopyFromScreen($area.Location, [Drawing.Point]::Empty, $area.Size)
    $bitmap.Save("$work\$name.png"); $bitmap.Dispose()
}
# Counts pixels of the card, whose colour the test game never shows.
function card-pixels($name) {
    $bitmap = [Drawing.Bitmap]::FromFile("$work\$name.png"); $count = 0
    for ($y = 0; $y -lt $bitmap.Height; $y += 4) { for ($x = 0; $x -lt $bitmap.Width; $x += 4) {
        $c = $bitmap.GetPixel($x, $y); if ([Math]::Abs($c.R - 0x0e) -le 3 -and [Math]::Abs($c.G - 0x12) -le 3 -and [Math]::Abs($c.B - 0x17) -le 3) { $count++ } } }
    $bitmap.Dispose(); $count
}
# Present times the hook has counted.
function counted($id) {
    $map = [IO.MemoryMappedFiles.MemoryMappedFile]::OpenExisting("Local\LatchFrames-$id"); $view = $map.CreateViewAccessor()
    $view.ReadInt64(24); $view.Dispose(); $map.Dispose()
}
# Longest time between two counted presents in ms, and the width of the picture.
function longest-gap($id) {
    $map = [IO.MemoryMappedFiles.MemoryMappedFile]::OpenExisting("Local\LatchFrames-$id"); $view = $map.CreateViewAccessor()
    $head = $view.ReadInt64(24); $longest = 0; $last = 0
    for ($n = [Math]::Max(0, $head - 4096); $n -lt $head; $n++) {
        $time = $view.ReadInt64(32 + 8 * ($n % 4096)); if ($last) { $longest = [Math]::Max($longest, $time - $last) }; $last = $time }
    @{ ms = $longest / 10000; width = $view.ReadInt32(16) }; $view.Dispose(); $map.Dispose()
}
# The card's colour at 50 % over a game of one colour, if there is enough of it.
function card-over($name, [int[]]$game) {
    $bitmap = [Drawing.Bitmap]::FromFile("$work\$name.png"); $counts = @{}
    for ($y = 0; $y -lt $bitmap.Height; $y += 4) { for ($x = 0; $x -lt $bitmap.Width; $x += 4) {
        $c = $bitmap.GetPixel($x, $y); $off = 0
        foreach ($pair in @($c.R, $game[0], 0x0e), @($c.G, $game[1], 0x12), @($c.B, $game[2], 0x17)) {
            $off = [Math]::Max($off, [Math]::Abs($pair[0] - ($pair[1] + $pair[2]) / 2)) }
        if ($off -le 2) { $counts[$c.Name]++ } } }
    $bitmap.Dispose()
    $most = $counts.GetEnumerator() | Sort-Object Value -Descending | Select-Object -First 1
    if ($most.Value -gt 500) { $most.Key }
}
$corner = New-Object Drawing.Rectangle ([Windows.Forms.Screen]::PrimaryScreen.Bounds.Location), (New-Object Drawing.Size 900, 1300)
$engine = "$root\$Bin\latch-engine.exe"
$eng = $null; $game = $null
try {
    $eng = Start-Process $engine -ArgumentList '--serve' -PassThru -WindowStyle Hidden -RedirectStandardError "$work\engine.log"; Start-Sleep 2
    check 'nothing is shown without a game' (-not (shown))
    $game = Start-Process $Target -ArgumentList '120', '--borderless' -PassThru; Start-Sleep 2
    # Windows keeps a new program in the background while another one is being used; a key, here one without a meaning, allows the change.
    $game.Refresh(); [M.W]::keybd_event(0xE8, 0, 0, [UIntPtr]::Zero); [M.W]::keybd_event(0xE8, 0, 2, [UIntPtr]::Zero)
    [void][M.W]::SetForegroundWindow($game.MainWindowHandle); Start-Sleep 7
    $front = [M.W]::GetForegroundWindow(); $game.Refresh()
    check 'the test game is in front (nothing else may take the screen)' ($front -eq $game.MainWindowHandle)
    check 'the window shows over a game without the hook' (shown)
    $window = monitor-window
    $style = [M.W]::GetWindowLongW($window, -20)
    check 'it is click-through, topmost and never active' (($style -band 0x080800A8) -eq 0x080800A8) ('{0:X}' -f $style)
    picture 'window' $corner
    check 'the card is on screen' ((card-pixels 'window') -gt 500) (card-pixels 'window')
    configure { param($c) $c.monitor.visible_to_capture = $false }; Start-Sleep 1.5
    $affinity = 0; [void][M.W]::GetWindowDisplayAffinity((monitor-window), [ref]$affinity)
    check 'hidden from other captures' ($affinity -eq 0x11) $affinity
    check 'it did not take focus' ([M.W]::GetForegroundWindow() -eq $front)
    foreach ($view in 'off', 'bar', 'panel') {
        [void](rpc 'next_monitor_view')
        $now = (rpc 'get_config').config.monitor.view
        check "the shortcut's command goes on to $view" ($now -eq $view) $now
        Start-Sleep 1.2
        check "the window follows ($view)" ((shown) -eq ($view -ne 'off'))
    }
    & $engine --arm $game.Id hook | Out-Null; Start-Sleep 5
    check 'with the hook the window goes' (-not (shown))
    picture 'in-game' $corner
    check 'and the game shows the panel' ((card-pixels 'in-game') -gt 500) (card-pixels 'in-game')
    configure { param($c) $c.status_indicators.recording = $true; $c.status_indicators.replay = $true; $c.monitor.view = 'bar' }
    & $engine --start clean | Out-Null; Start-Sleep 4
    picture 'recording' $corner
    check 'the bar and the indicators are shown while recording' ((card-pixels 'recording') -gt 100) (card-pixels 'recording')
    & $engine --stop | Out-Null
    & $engine --disarm | Out-Null; & $engine --arm $game.Id wgc | Out-Null; Start-Sleep 4
    check "with Windows' capture the window is used, though the hook is in the game" (((& $engine --status | ConvertFrom-Json).status.capture_backend -eq 'wgc') -and (shown))
    & $engine --save | Out-Null; Start-Sleep 1
    $video = Get-ChildItem "$work\out" -Recurse -File -Filter *.mkv | Sort-Object LastWriteTime | Select-Object -Last 1
    & "$root\third_party\ffmpeg\bin\ffmpeg.exe" -v error -y -i $video.FullName -frames:v 1 "$work\recorded.png"
    check 'and the replay does not contain it, not even at its start' ((card-pixels 'recorded') -eq 0) (card-pixels 'recorded')
    & $engine --disarm | Out-Null; & $engine --arm $game.Id hook | Out-Null; Start-Sleep 5
    check 'with the hook it is in the game again' (-not (shown))
    configure { param($c) $c.monitor.draw_in_game = $false }; Start-Sleep 2
    check 'the window comes back when drawing in the game is off' (shown)
    configure { param($c) $c.monitor.view = 'off'; $c.status_indicators.recording = $false; $c.status_indicators.replay = $false }; Start-Sleep 1.5
    check 'everything off shows nothing' (-not (shown))
    configure { param($c) $c.monitor.view = 'bar' }; Start-Sleep 1.5
    Stop-Process -Id $game.Id -Force; Start-Sleep 3
    check 'it goes with the game' (-not (shown))
    configure { param($c) $c.monitor.draw_in_game = $true; $c.monitor.view = 'panel'; $c.monitor.background = 50 }
    foreach ($case in @(@('D3D11', $Target, '--flip', @(127, 38, 89)), @('D3D12', $Target12, '', @(89, 127, 38)))) {
        $api, $program, $model, $own = $case; $seen = @{}
        foreach ($way in 'once', 'again') {
            $arguments = "12 --borderless --still $model $(if ($way -eq 'again') { '--retry' })"
            $game = Start-Process $program -ArgumentList $arguments -PassThru -NoNewWindow -RedirectStandardError "$work\$api-$way.log"
            $null = $game.Handle; Start-Sleep 2
            & $engine --arm $game.Id hook | Out-Null; Start-Sleep 4
            $watch = [Diagnostics.Stopwatch]::StartNew(); $first = counted $game.Id; Start-Sleep 2
            $rate = ((counted $game.Id) - $first) / $watch.Elapsed.TotalSeconds
            picture "$api-$way" $corner
            $seen[$way] = @{ colour = card-over "$api-$way" $own; rate = $rate; window = shown }
            [void]$game.WaitForExit(15000); $code = $game.ExitCode
            check "${api}: the game ends well ($way)" ($code -eq 0) "$code $(Get-Content "$work\$api-$way.log")"
        }
        $once, $again = $seen.once, $seen.again
        check "${api}: the panel is drawn in the game" ($once.colour -and -not $once.window) "$($once.colour) window=$($once.window)"
        $refused = [int]((Get-Content "$work\$api-again.log" -Raw) -replace '(?s).*refused=(\d+).*', '$1')
        check "${api}: a frame that is presented again has the panel once" ($refused -gt 0 -and $again.colour -and $again.colour -eq $once.colour) "$($again.colour) instead of $($once.colour), refused=$refused"
        check "${api}: and is counted once" ($once.rate -gt 20 -and [Math]::Abs($again.rate - $once.rate) -lt $once.rate / 10) "$($again.rate) instead of $($once.rate)"
        "      $api card $($once.colour) / $($again.colour), frames per second $([int]$once.rate) / $([int]$again.rate), refused $refused"
    }
    $game = Start-Process $Target -ArgumentList '12 --borderless --still --flip --recreate --smaller' -PassThru -NoNewWindow -RedirectStandardError "$work\smaller.log"
    Start-Sleep 2; & $engine --arm $game.Id hook | Out-Null; Start-Sleep 7
    $gap = longest-gap $game.Id; [void]$game.WaitForExit(15000)
    $own = [int]((Get-Content "$work\smaller.log" -Raw) -replace '(?s).*replaced in (\d+) ms.*', '$1')
    check 'a smaller swapchain in the same window counts at once' ($gap.width -eq 320 -and $gap.ms -lt $own + 200) "width $($gap.width), $([int]$gap.ms) ms without a frame, $own ms of them the game's"
    $game = Start-Process $Target12 -ArgumentList '12 --borderless --still --remove-quietly' -PassThru -NoNewWindow -RedirectStandardError "$work\removed.log"
    $null = $game.Handle; Start-Sleep 2; & $engine --arm $game.Id hook | Out-Null; Start-Sleep 7
    picture 'removed' $corner; $colour = card-over 'removed' @(89, 127, 38); $there = shown; [void]$game.WaitForExit(15000)
    check 'D3D12: after a lost device the game gets a new one, with the panel' ($game.ExitCode -eq 0 -and $colour -and -not $there) "$($game.ExitCode) $colour window=$there $(Get-Content "$work\removed.log")"
    check 'the engine is still running' (-not $eng.HasExited)
} finally {
    if ($game -and -not $game.HasExited) { Stop-Process -Id $game.Id -Force -ErrorAction SilentlyContinue }
    if ($eng -and -not $eng.HasExited) { & $engine --shutdown | Out-Null; if (-not $eng.WaitForExit(8000)) { Stop-Process -Id $eng.Id -Force } }
    check 'no event trace session is left' (-not (logman query -ets | Select-String 'latch-test-monitor'))
    $env:LATCH_PIPE = $oldPipe; $env:APPDATA = $oldAppData
}
if ($fail) { "$fail FAILED"; exit 1 } else { 'ALL PASSED' }
