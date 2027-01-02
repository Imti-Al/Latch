# Isolated in-game sidebar check: engine hotkey -> dock/focus/content/navigation/Esc/second-hotkey/
# focus-loss close, both sides of the screen, then proves overlay_sidebar=false does not register the hotkey. The only target
# is this script's hidden/off-screen dx11_target; no user engine, pipe, config or application is used.
param([string]$Bin = 'target\debug')
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
Assert-NoLatchEngine
$oldPipe = $env:LATCH_PIPE; $oldAppdata = $env:APPDATA; $oldNoVkRegister = $env:LATCH_TEST_NO_VK_REGISTER
$env:LATCH_PIPE = '\\.\pipe\latch-test-sidebar'
$env:LATCH_TEST_NO_VK_REGISTER = '1'
$pipes = [IO.Directory]::GetFiles('\\.\pipe\')
if ($pipes -contains $env:LATCH_PIPE -or $pipes -contains "$($env:LATCH_PIPE)-events") {
    throw 'a sidebar-check engine is already running; it has not been touched'
}
$work = "$root\artifacts\sidebar"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\out" | Out-Null
$env:APPDATA = "$work\appdata"
@{ output_directory = "$work\out"; auto_capture = $false; notifications = $false; overlay_notifications = $false; overlay_sidebar = $true; sidebar_monitor = @{ mode = 'focused' }
   audio = @{ system = $false; microphone = $false }
   hotkeys = @{ save_replay = 'Ctrl+Alt+Shift+F13'; toggle_recording = 'Ctrl+Alt+Shift+F14'
                toggle_replay = 'Ctrl+Alt+Shift+F15'; toggle_monitor = 'Ctrl+Alt+Shift+F19'; toggle_sidebar = 'Ctrl+Alt+Shift+F16' } } |
    ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"

Add-Type -Namespace SB -Name W -MemberDefinition @"
[DllImport("user32.dll")] public static extern bool SetProcessDpiAwarenessContext(IntPtr value);
[DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr value);
[DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c, string t);
[DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, out uint pid);
[DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
[DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
[DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
[DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
[DllImport("user32.dll")] public static extern int GetWindowLongW(IntPtr h, int index);
[DllImport("user32.dll")] public static extern IntPtr MonitorFromWindow(IntPtr h, uint flags);
[DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern bool GetMonitorInfoW(IntPtr h, ref MI info);
[DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
[DllImport("user32.dll")] public static extern void mouse_event(uint f, uint dx, uint dy, uint d, UIntPtr e);
[DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte s, uint f, UIntPtr e);
public struct RECT { public int L,T,R,B; }
[StructLayout(LayoutKind.Sequential)] public struct MI { public uint cbSize; public RECT monitor, work; public uint flags; }
"@
[void][SB.W]::SetProcessDpiAwarenessContext([IntPtr](-4))
$oldThreadDpi = [SB.W]::SetThreadDpiAwarenessContext([IntPtr](-4))
Add-Type -AssemblyName System.Drawing, System.Windows.Forms, UIAutomationClient, UIAutomationTypes

$engine = "$root\$Bin\latch-engine.exe"
$target = "$root\target\release\dx11_target.exe"
$script:fail = 0; $script:eng = $null; $game = $null; $script:seenOverlayIds = @{}
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
function send([string[]]$arguments) { & $engine @arguments 2>$null | Out-String | ConvertFrom-Json }
function get-config {
    $pipe = New-Object IO.Pipes.NamedPipeClientStream('.', $env:LATCH_PIPE.Substring(9), [IO.Pipes.PipeDirection]::InOut)
    try {
        $pipe.Connect(5000)
        $writer = New-Object IO.StreamWriter($pipe)
        $writer.AutoFlush = $true; $writer.NewLine = "`n"
        $writer.WriteLine('{"version":1,"id":901,"command":"get_config"}')
        $reader = New-Object IO.StreamReader($pipe)
        return ($reader.ReadLine() | ConvertFrom-Json).config
    } finally {
        $pipe.Dispose()
    }
}
function wait-for([scriptblock]$condition, [int]$seconds = 15) {
    for ($i = 0; $i -lt $seconds * 10; $i++) {
        if (& $condition) { return $true }
        Start-Sleep -Milliseconds 100
    }
    return [bool](& $condition)
}
function sidebar-ids {
    if (-not $script:eng -or $script:eng.HasExited) { return @() }
    $ids = @(Get-CimInstance Win32_Process -Filter "Name='latch-overlay.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.ParentProcessId -eq $script:eng.Id } | ForEach-Object { [int]$_.ProcessId })
    foreach ($id in $ids) { $script:seenOverlayIds[$id] = $true }
    return $ids
}
function sidebar-window {
    $ids = @(sidebar-ids)
    if (-not $ids.Count) { return [IntPtr]::Zero }
    $native = [SB.W]::FindWindowW([NullString]::Value, 'Latch Sidebar')
    $windowPid = 0
    if ($native -ne [IntPtr]::Zero) { [void][SB.W]::GetWindowThreadProcessId($native, [ref]$windowPid) }
    if ($ids -contains $windowPid) { return $native }
    foreach ($id in $ids) {
        $condition = New-Object Windows.Automation.PropertyCondition([Windows.Automation.AutomationElement]::ProcessIdProperty, $id)
        $element = [Windows.Automation.AutomationElement]::RootElement.FindFirst([Windows.Automation.TreeScope]::Children, $condition)
        if ($element -and $element.Current.Name -eq 'Latch Sidebar') {
            return [IntPtr]$element.Current.NativeWindowHandle
        }
    }
    return [IntPtr]::Zero
}
function wait-sidebar([bool]$open, [int]$seconds = 15) {
    wait-for { if ($open) { @(sidebar-ids).Count -gt 0 -and (sidebar-window) -ne [IntPtr]::Zero } else { @(sidebar-ids).Count -eq 0 } } $seconds
}
function use-physical-dpi { [void][SB.W]::SetThreadDpiAwarenessContext([IntPtr](-4)) }
function read-sidebar-actual {
    if (-not $script:engineLog -or -not (Test-Path $script:engineLog)) { return $false }
    $lines = @(Get-Content $script:engineLog -ErrorAction SilentlyContinue |
        Where-Object { $_ -like 'sidebar:*actual*' })
    $script:sidebarDocks = $lines.Count
    $line = $lines | Select-Object -Last 1
    if ($line -match 'dpi (\d+); actual (-?\d+),(-?\d+)-\((-?\d+),(-?\d+)\)') {
        $script:sidebarDpi = [int]$Matches[1]
        $r = New-Object SB.W+RECT
        $r.L = [int]$Matches[2]; $r.T = [int]$Matches[3]; $r.R = [int]$Matches[4]; $r.B = [int]$Matches[5]
        $script:sidebarActual = $r
        return $true
    }
    return $false
}
# The place the sidebar reported last, once it reported more than $after times.
function docked-at([string]$side, [int]$after = 0) {
    if (-not (read-sidebar-actual) -or $script:sidebarDocks -le $after) { return $false }
    $r = $script:sidebarActual; $width = [int][Math]::Floor((380 * $script:sidebarDpi + 48) / 96)
    $width = [Math]::Min($width, $mi.monitor.R - $mi.monitor.L)
    $left = if ($side -eq 'left') { $mi.monitor.L } else { $mi.monitor.R - $width }
    return $monitorOk -and $r.L -eq $left -and $r.R -eq ($left + $width) -and $r.T -eq $mi.monitor.T -and $r.B -eq $mi.monitor.B
}
# How often a sidebar of this engine reported that it gave the foreground back.
function focus-returns { @(Get-Content $script:engineLog -ErrorAction SilentlyContinue | Where-Object { $_ -eq 'sidebar: focus given back' }).Count }
function physical-rect($h) {
    if ($script:sidebarActual) { return $script:sidebarActual }
    return New-Object SB.W+RECT
}
function ui-elements($h) {
    if ($h -eq [IntPtr]::Zero) { return @() }
    try { $window = [Windows.Automation.AutomationElement]::FromHandle($h) } catch { return @() }
    if (-not $window) { return @() }
    @($window.FindAll([Windows.Automation.TreeScope]::Descendants, [Windows.Automation.Condition]::TrueCondition) |
        ForEach-Object { $_ })
}
function ui-has($h, [string]$text) {
    foreach ($element in @(ui-elements $h)) {
        if ($element.Current.Name -like "*$text*") { return $true }
    }
    return $false
}
function dump-ui($h, $name) {
    @(ui-elements $h | ForEach-Object { "$($_.Current.ControlType.ProgrammaticName): $($_.Current.Name)" }) |
        Set-Content -Encoding utf8 "$work\$name-uia.txt"
}
function ui-button-ready($h, [string]$name, $type = [Windows.Automation.ControlType]::Button) {
    foreach ($element in @(ui-elements $h)) {
        if ($element.Current.ControlType -eq $type -and
            $element.Current.Name -eq $name -and $element.Current.IsEnabled) { return $true }
    }
    return $false
}
function click-ui($h, [string]$name) {
    use-physical-dpi
    if ($h -eq [IntPtr]::Zero) { return $false }
    try { $window = [Windows.Automation.AutomationElement]::FromHandle($h) } catch { return $false }
    $nameCondition = New-Object Windows.Automation.PropertyCondition([Windows.Automation.AutomationElement]::NameProperty, $name)
    $buttonCondition = New-Object Windows.Automation.PropertyCondition([Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::Button)
    $checkCondition = New-Object Windows.Automation.PropertyCondition([Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::CheckBox)
    $condition = [Windows.Automation.AndCondition]::new($nameCondition, [Windows.Automation.OrCondition]::new($buttonCondition, $checkCondition))
    $element = $window.FindFirst([Windows.Automation.TreeScope]::Descendants, $condition)
    if (-not $element) { return $false }
    try {
        $element.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
        Start-Sleep -Milliseconds 300
        return $true
    } catch {}
    $r = $element.Current.BoundingRectangle
    if ($r.Width -le 0 -or $r.Height -le 0) { return $false }
    [void][SB.W]::SetCursorPos([int]($r.X + $r.Width / 2), [int]($r.Y + $r.Height / 2))
    Start-Sleep -Milliseconds 200
    [SB.W]::mouse_event(2, 0, 0, 0, [UIntPtr]::Zero); Start-Sleep -Milliseconds 50
    [SB.W]::mouse_event(4, 0, 0, 0, [UIntPtr]::Zero)
    Start-Sleep -Milliseconds 300
    return $true
}
# Opens a dropdown, then moves to the choice with these keys and takes it.
function choose-ui($h, [string]$name, [byte[]]$keys) {
    if (-not (wait-for { $h = sidebar-window; ui-button-ready $h $name ([Windows.Automation.ControlType]::ComboBox) } 5)) { return $false }
    $box = @(ui-elements $h) | Where-Object { $_.Current.Name -eq $name -and $_.Current.ControlType -eq [Windows.Automation.ControlType]::ComboBox } | Select-Object -First 1
    try { $box.GetCurrentPattern([Windows.Automation.ExpandCollapsePattern]::Pattern).Expand() } catch { return $false }
    Start-Sleep -Milliseconds 300
    foreach ($vk in $keys + [byte]0x0D) {
        $extended = [int]($vk -ne 0x0D) # the arrows and End, not the number pad's
        [SB.W]::keybd_event($vk, 0, $extended, [UIntPtr]::Zero); [SB.W]::keybd_event($vk, 0, (2 -bor $extended), [UIntPtr]::Zero)
        Start-Sleep -Milliseconds 100
    }
    return $true
}
function set-ui-value($h, [string]$name, [string]$value) {
    if ($h -eq [IntPtr]::Zero) { return $false }
    try { $window = [Windows.Automation.AutomationElement]::FromHandle($h) } catch { return $false }
    $nameCondition = New-Object Windows.Automation.PropertyCondition([Windows.Automation.AutomationElement]::NameProperty, $name)
    $editCondition = New-Object Windows.Automation.PropertyCondition([Windows.Automation.AutomationElement]::ControlTypeProperty, [Windows.Automation.ControlType]::Edit)
    $condition = [Windows.Automation.AndCondition]::new($nameCondition, $editCondition)
    $element = $window.FindFirst([Windows.Automation.TreeScope]::Descendants, $condition)
    if (-not $element) { return $false }
    try {
        $element.GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern).SetValue($value)
        Start-Sleep -Milliseconds 200
        return $true
    } catch {
        return $false
    }
}
function press-hotkey-vk([byte]$vk) {
    foreach ($key in 0x11, 0x12, 0x10, $vk) { [SB.W]::keybd_event($key, 0, 0, [UIntPtr]::Zero) }
    foreach ($key in $vk, 0x10, 0x12, 0x11) { [SB.W]::keybd_event($key, 0, 2, [UIntPtr]::Zero) }
}
function press-sidebar-hotkey { press-hotkey-vk 0x7F }
function press-esc {
    [SB.W]::keybd_event(0x1B, 0, 0, [UIntPtr]::Zero); [SB.W]::keybd_event(0x1B, 0, 2, [UIntPtr]::Zero)
}
# Stores where the sidebar opens, opens and closes it, and names the display it was on.
function opens-on($monitor) {
    $config = get-config; $config.sidebar_monitor = $monitor
    $pipe = New-Object IO.Pipes.NamedPipeClientStream('.', $env:LATCH_PIPE.Substring(9), [IO.Pipes.PipeDirection]::InOut)
    try {
        $pipe.Connect(10000)
        $writer = New-Object IO.StreamWriter($pipe, (New-Object Text.UTF8Encoding($false)))
        $writer.AutoFlush = $true; $writer.NewLine = "`n"
        $writer.WriteLine((@{ version = 1; id = 1; command = @{ set_config = @{ config = $config } } } | ConvertTo-Json -Depth 20 -Compress))
        if (-not ((New-Object IO.StreamReader($pipe)).ReadLine() | ConvertFrom-Json).ok) { return $null }
    } finally { $pipe.Dispose() }
    Start-Sleep -Milliseconds 300
    press-sidebar-hotkey
    if (-not (wait-sidebar $true)) { return $null }
    $name = [Windows.Forms.Screen]::FromHandle((sidebar-window)).DeviceName
    press-sidebar-hotkey
    if (wait-sidebar $false) { $name }
}
function shot($h, $name) {
    use-physical-dpi
    $r = physical-rect $h
    $w = $r.R - $r.L; $height = $r.B - $r.T; if ($w -le 0 -or $height -le 0) { return $false }
    $bmp = New-Object Drawing.Bitmap $w, $height; $g = [Drawing.Graphics]::FromImage($bmp)
    # Copy the visible pixels: PrintWindow can ask Slint to repaint using its initial small size.
    $g.CopyFromScreen($r.L, $r.T, 0, 0, $bmp.Size); $g.Dispose()
    $bmp.Save("$work\$name.png"); $bmp.Dispose()
    return Test-Path "$work\$name.png"
}
function start-engine {
    $script:engineLog = "$work\engine-$(Get-Random).log"
    $script:eng = Start-Process $engine -ArgumentList '--serve' -PassThru -WindowStyle Hidden -RedirectStandardError $script:engineLog
    $script:ready = $false
    $script:ready = wait-for { try { $script:reply = send @('--status'); $script:reply.ok } catch { $false } } 10
    return $script:ready
}
function stop-own-engine {
    if ($script:eng -and -not $script:eng.HasExited) {
        & $engine --shutdown 2>$null | Out-Null
        if (-not $script:eng.WaitForExit(5000)) { Stop-Process -Id $script:eng.Id -Force -ErrorAction SilentlyContinue }
    }
}

try {
    check 'isolated engine starts' (start-engine)
    # Hidden start, then visible only far off-screen: PID arming works without presenting a test app.
    $game = Start-Process $target -ArgumentList 180 -WindowStyle Hidden -PassThru
    $targetWindow = [IntPtr]::Zero
    for ($i = 0; $i -lt 50; $i++) {
        $candidate = [SB.W]::FindWindowW('LatchDx11Target', 'Latch D3D11 target')
        $windowPid = 0; if ($candidate -ne [IntPtr]::Zero) { [void][SB.W]::GetWindowThreadProcessId($candidate, [ref]$windowPid) }
        if ($windowPid -eq $game.Id) { $targetWindow = $candidate; break }
        Start-Sleep -Milliseconds 100
    }
    [void][SB.W]::SetWindowPos($targetWindow, [IntPtr]::Zero, -20000, -20000, 640, 360, 0x50)
    Start-Sleep -Milliseconds 500
    $armed = send @('--arm', "$($game.Id)", 'hook')
    check 'off-screen test app is armed' ($armed.ok -and $armed.status.capturing -and $armed.status.executable -eq 'dx11_target') $armed.error
    [void][SB.W]::SetForegroundWindow($targetWindow)
    Start-Sleep -Milliseconds 300
    $foreground = [SB.W]::GetForegroundWindow()
    $mi = New-Object SB.W+MI; $mi.cbSize = [Runtime.InteropServices.Marshal]::SizeOf($mi)
    $monitor = [SB.W]::MonitorFromWindow($foreground, 2)
    $monitorOk = [SB.W]::GetMonitorInfoW($monitor, [ref]$mi)

    press-sidebar-hotkey
    $opened = wait-sidebar $true
    check 'simulated hotkey opens exactly one sidebar' ($opened -and @(sidebar-ids).Count -eq 1) "opened=$opened ids=$(@(sidebar-ids) -join ',') window=$(sidebar-window) seen=$($script:seenOverlayIds.Keys -join ',')"
    $h = sidebar-window
    $focused = wait-for { $h = sidebar-window; $h -ne [IntPtr]::Zero -and [SB.W]::GetForegroundWindow() -eq $h } 5
    check 'sidebar has keyboard focus' $focused
    # Tool window (0x80) without the app window style (0x40000), which would force a taskbar button.
    check 'sidebar has no taskbar button' (([SB.W]::GetWindowLongW((sidebar-window), -20) -band 0x40080) -eq 0x80)
    $dock = wait-for { docked-at 'left' } 5
    $r = physical-rect $h
    check 'sidebar is 380 logical px wide, docked left by default and monitor-height' $dock "window $($r.L),$($r.T)-$($r.R),$($r.B) monitor $($mi.monitor.L),$($mi.monitor.T)-$($mi.monitor.R),$($mi.monitor.B) dpi=$($script:sidebarDpi)"
    $mainContent = wait-for { $h = sidebar-window; ui-has $h 'dx11_target' } 10
    check 'main view shows the armed test app through pushed status' $mainContent
    dump-ui $h 'main'
    check 'main screenshot saved' (shot $h 'main')
    check 'push-to-talk can be chosen on the main page' ((wait-for { $h = sidebar-window; ui-button-ready $h 'Microphone: Push to talk' } 5) -and (click-ui $h 'Microphone: Push to talk'))
    check 'the microphone mode reaches the engine' (wait-for { try { $c = get-config; $c.audio.microphone -and $c.audio.microphone_mode -eq 'push_to_talk' } catch { $false } } 5)
    check 'the microphone can be switched off' ((wait-for { $h = sidebar-window; ui-button-ready $h 'Microphone: Off' } 5) -and (click-ui $h 'Microphone: Off') -and (wait-for { try { -not (get-config).audio.microphone } catch { $false } } 5))
    check 'a screenshot is saved from the sidebar' ((click-ui $h 'Take screenshot') -and (wait-for { @(Get-ChildItem "$work\out" -Recurse -Filter *.png).Count -eq 1 } 5))

    check 'Settings entry can be activated' (click-ui $h 'Settings')
    $settings = wait-for { $h = sidebar-window; (ui-has $h 'Shortcuts') -and (ui-has $h 'Quality and replay') } 5
    check 'Settings view replaces main content' $settings
    dump-ui $h 'settings'
    check 'settings screenshot saved' (shot $h 'settings')
    check 'Capture entry can be activated' (click-ui $h 'Capture')
    $captureTargetOpen = wait-for { $h = sidebar-window; ui-has $h 'App in front' } 5
    if (-not $captureTargetOpen) { dump-ui $h 'capture-target-failed'; [void](shot $h 'capture-target-failed') }
    check 'Capture view opens' $captureTargetOpen
    check 'Foreground mode can be activated' (click-ui $h 'Capture: App in front')
    $foregroundTarget = wait-for { try { (send @('--status')).status.capture_target.mode -eq 'foreground' } catch { $false } } 5
    check 'Foreground selector updates the engine target' $foregroundTarget
    check 'Fullscreen mode can be activated' ((wait-for { $h = sidebar-window; ui-button-ready $h 'Capture: Fullscreen game' } 5) -and (click-ui $h 'Capture: Fullscreen game'))
    $fullscreenTarget = wait-for { try { (send @('--status')).status.capture_target.mode -eq 'any_game' } catch { $false } } 5
    check 'Fullscreen selector restores the engine target' $fullscreenTarget
    check 'Capture back arrow can be activated' (click-ui $h 'Back')
    check 'back returns from Capture to Settings' (wait-for { $h = sidebar-window; (ui-has $h 'Shortcuts') -and (ui-has $h 'Quality and replay') } 5)

    check 'Quality and replay entry can be activated' (click-ui $h 'Quality and replay')
    $videoReady = wait-for { $h = sidebar-window; ui-button-ready $h 'Apply quality and replay' } 5
    check 'Quality and replay loads a fresh editable config' $videoReady
    check 'a quality preset is stored at once' ((click-ui $h 'Quality preset: High') -and (wait-for { try { (get-config).bitrate_mbps -eq 50 } catch { $false } } 5))
    check 'the format is stored at once' ((wait-for { $h = sidebar-window; ui-button-ready $h 'Format: HEVC' } 5) -and (click-ui $h 'Format: HEVC') -and (wait-for { try { (get-config).video_codec -eq 'hevc' } catch { $false } } 5))
    check 'the fields are editable again' (wait-for { $h = sidebar-window; ui-button-ready $h 'Apply quality and replay' } 5)
    check 'bitrate field accepts an edit' (set-ui-value $h 'Bitrate in Mbps' '37')
    check 'Apply can be activated' (click-ui $h 'Apply quality and replay')
    $videoSaved = wait-for { try { (get-config).bitrate_mbps -eq 37 } catch { $false } } 5
    check 'edited bitrate reaches the engine through the UI' $videoSaved
    dump-ui $h 'video'
    check 'video settings screenshot saved' (shot $h 'video')
    check 'Quality and replay back arrow can be activated' (click-ui $h 'Back')
    check 'back returns from Quality and replay to Settings' (wait-for { $h = sidebar-window; ui-has $h 'General' } 5)

    check 'General entry can be activated' (click-ui $h 'General')
    $generalReady = wait-for { $h = sidebar-window; ui-button-ready $h 'Side: Right' } 5
    check 'General view opens with editable settings, without the notification ones' ($generalReady -and -not (ui-has $h 'Show notifications'))
    dump-ui $h 'general'
    check 'general settings screenshot saved' (shot $h 'general')
    $docks = $script:sidebarDocks
    check 'the right side can be chosen' (click-ui $h 'Side: Right')
    check 'the side reaches the engine' (wait-for { try { (get-config).sidebar_side -eq 'right' } catch { $false } } 5)
    check 'the open sidebar moves to the right edge' (wait-for { docked-at 'right' $docks } 5)
    # Past the 750 ms in which it would take the focus back instead of closing.
    Start-Sleep -Milliseconds 1000
    $h = sidebar-window
    check 'moving neither closes it nor takes its focus' ($h -ne [IntPtr]::Zero -and [SB.W]::GetForegroundWindow() -eq $h)
    check 'right side screenshot saved' (shot $h 'right')
    # Home is the focused window; the main display is two below it.
    check 'the main display can be chosen' (choose-ui $h 'Monitor' ([byte[]](0x24, 0x28, 0x28)))
    check 'the monitor is saved by the engine' (wait-for { try { (get-config).sidebar_monitor.mode -eq 'primary' } catch { $false } } 5)
    check 'the focused window can be chosen again' ((choose-ui $h 'Monitor' ([byte[]](0x24))) -and (wait-for { try { (get-config).sidebar_monitor.mode -eq 'focused' } catch { $false } } 5))
    check 'General back arrow can be activated' (click-ui $h 'Back')
    check 'back returns from General to Settings' (wait-for { $h = sidebar-window; (ui-has $h 'Shortcuts') -and (ui-has $h 'Quality and replay') } 5)

    check 'Notifications entry can be activated' (click-ui $h 'Notifications')
    $checkBox = [Windows.Automation.ControlType]::CheckBox
    check 'Notifications view opens with editable settings' (wait-for { $h = sidebar-window; ui-button-ready $h 'Show notifications' $checkBox } 5)
    check 'notifications can be switched on' (click-ui $h 'Show notifications')
    check 'a type can be switched off' ((wait-for { $h = sidebar-window; ui-button-ready $h 'Replay saved' $checkBox } 5) -and (click-ui $h 'Replay saved'))
    check 'the type switch is saved by the engine, the others stay' (wait-for { try { $t = (get-config).notification_types; -not $t.replay_saved -and $t.replay -and $t.problems } catch { $false } } 5)
    check 'the overlay can be switched on' ((wait-for { $h = sidebar-window; ui-button-ready $h 'Show them over the game' $checkBox } 5) -and (click-ui $h 'Show them over the game'))
    # End, then Up: the one before the last.
    check 'a position can be chosen' (choose-ui $h 'Position' ([byte[]](0x23, 0x26)))
    check 'the position is saved by the engine' (wait-for { try { (get-config).notification_position -eq 'bottom_left' } catch { $false } } 5)
    # Down twice from 3 seconds.
    check 'a time can be chosen' (choose-ui $h 'Shown for' ([byte[]](0x28, 0x28)))
    check 'the time is saved by the engine' (wait-for { try { (get-config).notification_seconds -eq 5 } catch { $false } } 5)
    dump-ui $h 'notifications'
    check 'notification settings screenshot saved' (shot $h 'notifications')
    # The rest of the checks show nothing on the screen.
    check 'notifications can be switched off again' ((wait-for { $h = sidebar-window; ui-button-ready $h 'Show notifications' $checkBox } 5) -and (click-ui $h 'Show notifications') -and (wait-for { try { -not (get-config).notifications } catch { $false } } 5))
    check 'Notifications back arrow can be activated' (click-ui $h 'Back')
    check 'back returns from Notifications to Settings' (wait-for { $h = sidebar-window; (ui-has $h 'Shortcuts') -and (ui-has $h 'Quality and replay') } 5)

    check 'Audio entry can be activated' (click-ui $h 'Audio')
    check 'Audio lists the devices' (wait-for { $h = sidebar-window; ui-has $h 'Microphone device' } 5)
    check 'System sound can be switched on' (click-ui $h 'Record system sound')
    check 'the switched source reaches the engine and leaves other settings alone' (wait-for { try { $c = get-config; $c.audio.system -and -not $c.audio.microphone -and $c.bitrate_mbps -eq 37 } catch { $false } } 5)
    check 'a live level appears for the enabled source' (wait-for { $h = sidebar-window; (ui-has $h ' dB') -or (ui-has $h 'silent') } 5)
    check 'One mixed track can be chosen' (click-ui $h 'Audio tracks: One mixed track')
    check 'the track layout reaches the engine' (wait-for { try { (get-config).audio.tracks -eq 'mixed' } catch { $false } } 5)
    dump-ui $h 'audio'
    check 'audio settings screenshot saved' (shot $h 'audio')
    check 'Audio back arrow can be activated' (click-ui $h 'Back')
    check 'back returns from Audio to Settings' (wait-for { $h = sidebar-window; (ui-has $h 'Shortcuts') -and (ui-has $h 'Quality and replay') } 5)

    check 'Shortcuts entry can be activated' (click-ui $h 'Shortcuts')
    check 'shortcut capture field is ready' (wait-for { $h = sidebar-window; ui-button-ready $h 'Save replay: Ctrl+Alt+Shift+F13' } 5)
    check 'shortcut capture field can be activated' (click-ui $h 'Save replay: Ctrl+Alt+Shift+F13')
    press-hotkey-vk 0x80 # F17: Slint key event -> shared parse_hotkey -> fresh SetConfig.
    $shortcutSaved = wait-for { try { (get-config).hotkeys.save_replay -eq 'Ctrl+Alt+Shift+F17' } catch { $false } } 5
    check 'captured shortcut reaches the engine through the UI' $shortcutSaved
    check 'second shortcut capture field is ready' (wait-for { $h = sidebar-window; ui-button-ready $h 'Start or stop recording: Ctrl+Alt+Shift+F14' } 5)
    check 'second shortcut capture field can be activated' (click-ui $h 'Start or stop recording: Ctrl+Alt+Shift+F14')
    press-esc
    Start-Sleep -Milliseconds 400
    check 'Esc cancels capture without closing or changing the shortcut' ((ui-has $h 'Click a shortcut') -and (get-config).hotkeys.toggle_recording -eq 'Ctrl+Alt+Shift+F14')
    check 'Shortcuts back arrow can be activated' (click-ui $h 'Back')
    check 'back returns from Shortcuts to Settings' (wait-for { $h = sidebar-window; (ui-has $h 'Quality and replay') -and (ui-has $h 'Storage') } 5)

    check 'Storage entry can be activated' (click-ui $h 'Storage')
    check 'Storage view opens with an editable limit' (wait-for { $h = sidebar-window; ui-button-ready $h 'Apply storage limit' } 5)
    check 'storage limit field accepts an edit' (set-ui-value $h 'Storage limit in GB' '500')
    Start-Sleep -Milliseconds 700
    check 'a typed limit is not stored before Apply' ((get-config).storage_limit_gb -eq 0)
    check 'the limit can be applied' (click-ui $h 'Apply storage limit')
    check 'the applied limit reaches the engine' (wait-for { try { (get-config).storage_limit_gb -eq 500 } catch { $false } } 5)
    dump-ui $h 'storage'
    check 'storage settings screenshot saved' (shot $h 'storage')
    check 'Storage back arrow can be activated' (click-ui $h 'Back')
    check 'back returns from Storage to Settings' (wait-for { $h = sidebar-window; (ui-has $h 'Quality and replay') -and (ui-has $h 'General') } 5)

    check 'back arrow can be activated' (click-ui $h 'Back')
    $backToMain = wait-for { $h = sidebar-window; ui-has $h 'dx11_target' } 5
    if (-not $backToMain) { dump-ui $h 'after-back'; [void](shot $h 'after-back') }
    check 'back returns from Settings to main view' $backToMain "children=$(@(sidebar-ids).Count) hwnd=$h"

    press-esc
    check 'Esc closes the sidebar process' (wait-sidebar $false)
    check 'Esc gives the focus back to the window that had it' ((wait-for { [SB.W]::GetForegroundWindow() -eq $foreground } 5) -and (focus-returns) -eq 1) "foreground=$([SB.W]::GetForegroundWindow()) expected=$foreground logged=$(focus-returns)"
    $afterEsc = send @('--status')
    check 'engine is still capturing after Esc' ($afterEsc.ok -and $afterEsc.status.capturing -and $afterEsc.status.executable -eq 'dx11_target')

    $docks = $script:sidebarDocks
    press-sidebar-hotkey
    check 'sidebar reopens' (wait-sidebar $true)
    check 'it opens at the stored right side' (wait-for { docked-at 'right' $docks } 5)
    press-sidebar-hotkey
    check 'second hotkey while open closes the child' (wait-sidebar $false)

    $screens = [Windows.Forms.Screen]::AllScreens
    $main = ($screens | Where-Object Primary).DeviceName
    if ($screens.Count -eq 1) { 'note  one display only: the next checks do not prove that the monitor setting is obeyed' }
    foreach ($screen in $screens) {
        check "it opens on the chosen display $($screen.DeviceName)" ((opens-on @{ mode = 'display'; name = $screen.DeviceName }) -eq $screen.DeviceName)
    }
    check 'it opens on the main display' ((opens-on @{ mode = 'primary' }) -eq $main)
    $pointer = [Windows.Forms.Cursor]::Position
    foreach ($screen in $screens) {
        [Windows.Forms.Cursor]::Position = [Drawing.Point]::new($screen.Bounds.X + $screen.Bounds.Width / 2, $screen.Bounds.Y + $screen.Bounds.Height / 2)
        $under = [Windows.Forms.Screen]::FromPoint([Windows.Forms.Cursor]::Position).DeviceName
        check "it opens under the mouse on $under" ((opens-on @{ mode = 'mouse' }) -eq $under)
    }
    [Windows.Forms.Cursor]::Position = $pointer
    check 'it still opens when the chosen display is gone' ($null -ne (opens-on @{ mode = 'display'; name = 'gone' }))
    [void](opens-on @{ mode = 'focused' })

    Start-Sleep -Milliseconds 300  # let the engine's child-wait thread clear the tracked PID
    press-sidebar-hotkey
    check 'sidebar reopens for focus-loss check' (wait-sidebar $true)
    $h = sidebar-window
    $refocused = wait-for { [SB.W]::GetForegroundWindow() -eq $h } 5
    check 'focus-loss sidebar initially has focus' $refocused
    # Past the sidebar's 750 ms reclaim window (it takes focus back once from a late activation).
    Start-Sleep -Milliseconds 1000
    $shell = [SB.W]::FindWindowW('Shell_TrayWnd', [NullString]::Value)
    $returns = focus-returns
    $focusAccepted = [SB.W]::SetForegroundWindow($shell)
    $closedOnFocusLoss = wait-sidebar $false
    check 'foreground loss closes the sidebar' ($focusAccepted -and $closedOnFocusLoss) "accepted=$focusAccepted children=$(@(sidebar-ids).Count) foreground=$([SB.W]::GetForegroundWindow()) shell=$shell"
    check 'a window chosen by the user keeps the focus' ((focus-returns) -eq $returns)
    # A moving mouse ends the engine's permission to put the sidebar in front. Focus that comes and goes
    # leaves a game with the pointer, or without it afterwards (Valheim).
    $behind = 0; $lost = 0
    foreach ($i in 1..5) {
        Start-Sleep -Milliseconds 300
        press-sidebar-hotkey
        $had = $false; $left = $false; $clock = [Diagnostics.Stopwatch]::StartNew(); $step = 0
        while ($clock.ElapsedMilliseconds -lt 900) {
            if (++$step % 8 -eq 0) { [SB.W]::mouse_event(1, $(if ($step % 16) { 3 } else { [uint32]::MaxValue - 2 }), 0, 0, [UIntPtr]::Zero) }
            $native = [SB.W]::FindWindowW([NullString]::Value, 'Latch Sidebar')
            $front = $native -ne [IntPtr]::Zero -and [SB.W]::GetForegroundWindow() -eq $native
            if ($had -and -not $front) { $left = $true }
            $had = $had -or $front
            [Threading.Thread]::Sleep(1)
        }
        if ($left) { $lost++ }
        if (-not $front) { $behind++ }
        press-sidebar-hotkey
        [void](wait-sidebar $false)
    }
    check 'it opens with focus while the mouse moves' ($behind -eq 0) "without focus: $behind of 5"
    check 'it takes the focus once and keeps it' ($lost -eq 0) "lost it while opening: $lost of 5"
    $afterClose = send @('--status')
    check 'engine capture survives every sidebar close path' ($afterClose.ok -and $afterClose.status.capturing)

    stop-own-engine; $script:eng = $null
    $config = Get-Content "$work\appdata\Latch\config.json" | ConvertFrom-Json
    $config.overlay_sidebar = $false
    $config | ConvertTo-Json -Depth 6 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"
    check 'engine restarts with overlay_sidebar=false' (start-engine)
    press-sidebar-hotkey
    Start-Sleep -Milliseconds 1500
    check 'disabled sidebar hotkey spawns nothing' (@(sidebar-ids).Count -eq 0)
    check 'review screenshots exist' ((Test-Path "$work\main.png") -and (Test-Path "$work\video.png") -and (Test-Path "$work\general.png") -and (Test-Path "$work\notifications.png") -and (Test-Path "$work\audio.png"))
} finally {
    # Only children of this script's private engine and only its own target/engine are cleaned up.
    [void](sidebar-ids)
    $owned = @($script:seenOverlayIds.Keys)
    if ($owned.Count) { Stop-Process -Id $owned -Force -ErrorAction SilentlyContinue }
    stop-own-engine
    if ($game -and -not $game.HasExited) { Stop-Process -Id $game.Id -Force -ErrorAction SilentlyContinue }
    if ($null -eq $oldPipe) { Remove-Item Env:LATCH_PIPE -ErrorAction SilentlyContinue } else { $env:LATCH_PIPE = $oldPipe }
    if ($null -eq $oldAppdata) { Remove-Item Env:APPDATA -ErrorAction SilentlyContinue } else { $env:APPDATA = $oldAppdata }
    if ($null -eq $oldNoVkRegister) { Remove-Item Env:LATCH_TEST_NO_VK_REGISTER -ErrorAction SilentlyContinue } else { $env:LATCH_TEST_NO_VK_REGISTER = $oldNoVkRegister }
    if ($oldThreadDpi -ne [IntPtr]::Zero) { [void][SB.W]::SetThreadDpiAwarenessContext($oldThreadDpi) }
}
if ($fail) { "FAILED: $fail"; exit 1 } else { 'ALL PASSED' }
