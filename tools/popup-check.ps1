# Tray popup check: simulated tray click -> engine spawns the popup -> placement, focus, Esc, focus loss.
param([string]$Bin = 'target\debug')
$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
Assert-NoLatchEngine
$work = "$root\artifacts\popup"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\out" | Out-Null
$env:APPDATA = "$work\appdata"
@{ output_directory = "$work\out"; auto_capture = $false; notifications = $false; audio = @{ system = $false; microphone = $false }
   hotkeys = @{ save_replay = 'Ctrl+Shift+F13'; toggle_recording = 'Ctrl+Shift+F14'; toggle_replay = 'Ctrl+Shift+F15'; toggle_monitor = 'Ctrl+Shift+F19'; open_popup = 'Ctrl+Shift+F18' } } |
    ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"
Add-Type -AssemblyName System.Windows.Forms, System.Drawing, UIAutomationClient, UIAutomationTypes
Add-Type -Namespace Z -Name W -MemberDefinition @"
[DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
[DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c, string t);
[DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
[DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
[DllImport("user32.dll")] public static extern int GetWindowLongW(IntPtr h, int index);
[DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint f);
[DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
[DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
[DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte s, uint f, UIntPtr e);
public struct RECT { public int L,T,R,B; }
[StructLayout(LayoutKind.Sequential)] public struct NII { public uint cbSize; public IntPtr hWnd; public uint uID; public Guid guidItem; }
[DllImport("shell32.dll")] public static extern int Shell_NotifyIconGetRect(ref NII id, out RECT r);
"@
[void][Z.W]::SetProcessDPIAware()
$fail = 0
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
function popup { Get-Process latch-popup -ErrorAction SilentlyContinue }
function click-tray { $t = [Z.W]::FindWindowW('LatchTray', [NullString]::Value); [void][Z.W]::PostMessageW($t, 0x8001, [IntPtr]::Zero, [IntPtr]0x205) }
function shot($name) {
    $h = [Z.W]::FindWindowW([NullString]::Value, 'Latch Popup'); $r = New-Object Z.W+RECT; [void][Z.W]::GetWindowRect($h, [ref]$r)
    $w = $r.R - $r.L; $hh = $r.B - $r.T; if ($w -le 0) { return }
    $bmp = New-Object Drawing.Bitmap $w, $hh; $g = [Drawing.Graphics]::FromImage($bmp); $dc = $g.GetHdc()
    [void][Z.W]::PrintWindow($h, $dc, 2); $g.ReleaseHdc($dc); $bmp.Save("$work\$name.png"); $bmp.Dispose()
}

$engine = "$root\$Bin\latch-engine.exe"
$eng = Start-Process $engine -ArgumentList '--serve' -PassThru -WindowStyle Hidden -RedirectStandardError "$work\engine.log"; Start-Sleep 2
$game = Start-Process "$root\target\release\dx11_target.exe" -ArgumentList 120 -PassThru; Start-Sleep 1
& $engine --arm $game.Id hook | Out-Null; & $engine --start clean | Out-Null

click-tray; Start-Sleep 3
check 'tray click opens the popup' ($null -ne (popup))
$h = [Z.W]::FindWindowW([NullString]::Value, 'Latch Popup')
check 'popup has focus' ([Z.W]::GetForegroundWindow() -eq $h)
# Tool window (0x80) without the app window style (0x40000), which would force a taskbar button.
check 'popup has no taskbar button' (([Z.W]::GetWindowLongW($h, -20) -band 0x40080) -eq 0x80)
$pr = New-Object Z.W+RECT; [void][Z.W]::GetWindowRect($h, [ref]$pr)
$wa = [Windows.Forms.Screen]::FromPoint([Drawing.Point]::new($pr.L + 10, $pr.T + 10)).WorkingArea
check 'popup sits inside the work area, clear of the taskbar' ($pr.L -ge $wa.Left -and $pr.R -le $wa.Right -and $pr.T -ge $wa.Top -and $pr.B -le $wa.Bottom) "popup $($pr.L),$($pr.T)-$($pr.R),$($pr.B) work $($wa.Left),$($wa.Top)-$($wa.Right),$($wa.Bottom)"
shot 'popup-recording'
# The icon's own rectangle (on the taskbar or in the overflow flyout) must stay uncovered.
$nii = New-Object Z.W+NII; $nii.cbSize = [Runtime.InteropServices.Marshal]::SizeOf($nii); $nii.hWnd = [Z.W]::FindWindowW('LatchTray', [NullString]::Value); $nii.uID = 1
$ir = New-Object Z.W+RECT
if ([Z.W]::Shell_NotifyIconGetRect([ref]$nii, [ref]$ir) -eq 0) {
    $overlap = $pr.L -lt $ir.R -and $ir.L -lt $pr.R -and $pr.T -lt $ir.B -and $ir.T -lt $pr.B
    check 'popup does not cover the tray icon' (-not $overlap) "icon $($ir.L),$($ir.T)-$($ir.R),$($ir.B) popup $($pr.L),$($pr.T)-$($pr.R),$($pr.B)"
} else { 'skip  icon rectangle unavailable' }
# Controls are pressed by their accessible names, through UI Automation.
function press([string]$name) {
    $h = [Z.W]::FindWindowW([NullString]::Value, 'Latch Popup')
    $window = [Windows.Automation.AutomationElement]::FromHandle($h)
    $byName = New-Object Windows.Automation.PropertyCondition ([Windows.Automation.AutomationElement]::NameProperty), $name
    $found = $window.FindFirst([Windows.Automation.TreeScope]::Descendants, $byName)
    $pattern = $null
    if ($found -and $found.TryGetCurrentPattern([Windows.Automation.InvokePattern]::Pattern, [ref]$pattern)) { $pattern.Invoke() }
    elseif ($found -and $found.TryGetCurrentPattern([Windows.Automation.TogglePattern]::Pattern, [ref]$pattern)) { $pattern.Toggle() }
    else { $script:fail++; "FAIL  control '$name' is not available" }
    Start-Sleep 1.5
}
function target-mode { (& $engine --status | ConvertFrom-Json).status.capture_target.mode }
press 'Capture target: Window'
check 'Window chip sets a window target' ((target-mode) -eq 'window')
press 'Capture target: Display'
check 'Display chip sets display 0' ((target-mode) -eq 'display')
shot 'popup-display'
press 'Capture target: Fullscreen'
check 'Fullscreen chip restores any_game' ((target-mode) -eq 'any_game')
click-tray; Start-Sleep 1.5
check 'a second click does not stack popups' (@(popup).Count -le 1)
[Z.W]::keybd_event(0x1B, 0, 0, [UIntPtr]::Zero); [Z.W]::keybd_event(0x1B, 0, 2, [UIntPtr]::Zero); Start-Sleep 1.5
check 'Esc closes it' ($null -eq (popup))

Start-Sleep 1
click-tray; Start-Sleep 3
check 'reopens' ($null -ne (popup))
# Focus moves to the taskbar, like a click outside; no window is opened.
[void][Z.W]::SetForegroundWindow([Z.W]::FindWindowW('Shell_TrayWnd', [NullString]::Value)); Start-Sleep 2
check 'losing focus closes it' ($null -eq (popup))
check 'engine untouched by popup open/close' ((& $engine --status | ConvertFrom-Json).status.recording)

# The engine closes it with WM_CLOSE (its shortcut toggles the popup).
click-tray; Start-Sleep 3
[void][Z.W]::PostMessageW([Z.W]::FindWindowW([NullString]::Value, 'Latch Popup'), 0x10, [IntPtr]::Zero, [IntPtr]::Zero); Start-Sleep 1.5
check 'closing its window ends the popup' ($null -eq (popup))

# Its shortcut opens it, and closes the open one.
function press-shortcut {
    foreach ($up in 0, 2) { foreach ($vk in 0x11, 0x10, 0x81) { [Z.W]::keybd_event($vk, 0, $up, [UIntPtr]::Zero) } }
}
press-shortcut; Start-Sleep 3
check 'the shortcut opens the popup with the focus' ($null -ne (popup) -and [Z.W]::GetForegroundWindow() -eq [Z.W]::FindWindowW([NullString]::Value, 'Latch Popup'))
press-shortcut; Start-Sleep 1.5
check 'the shortcut again closes it' ($null -eq (popup))

# After a saved recording the popup offers its folder. The button is not pressed: it would open Explorer.
& $engine --stop | Out-Null; Start-Sleep 3
click-tray; Start-Sleep 3
$h = [Z.W]::FindWindowW([NullString]::Value, 'Latch Popup')
$byName = New-Object Windows.Automation.PropertyCondition ([Windows.Automation.AutomationElement]::NameProperty), 'Show in folder'
$found = if ($h -ne [IntPtr]::Zero) { [Windows.Automation.AutomationElement]::FromHandle($h).FindFirst([Windows.Automation.TreeScope]::Descendants, $byName) }
check 'a saved recording is offered with Show in folder' ($null -ne $found) "last_saved=$((& $engine --status | ConvertFrom-Json).status.last_saved)"
shot 'popup-saved'
[void][Z.W]::PostMessageW($h, 0x10, [IntPtr]::Zero, [IntPtr]::Zero); Start-Sleep 1.5

# Foreground target armed from the popup: the popup is in front then, so the engine must use the
# app that was in front before it (the test app), not refuse or pick a Latch window.
& $engine --stop | Out-Null; & $engine --disarm | Out-Null; & $engine --target foreground | Out-Null
$game.Refresh(); [void][Z.W]::SetForegroundWindow($game.MainWindowHandle); Start-Sleep 1
if ([Z.W]::GetForegroundWindow() -ne $game.MainWindowHandle) { 'skip  could not bring the test app to the front' } else {
    click-tray; Start-Sleep 3
    shot 'popup-before-arm'
    press 'Start capture'
    Start-Sleep 3
    $s = (& $engine --status | ConvertFrom-Json).status
    check 'popup Start capture with Foreground target captures the app in front before the popup' ($s.capturing -and $s.executable -eq 'dx11_target') "capturing=$($s.capturing) exe=$($s.executable) error=$($s.last_error)"
}
& $engine --shutdown | Out-Null; Stop-Process $game -ErrorAction SilentlyContinue; Stop-Process -Name latch-popup -ErrorAction SilentlyContinue
if ($fail) { "FAILED: $fail"; exit 1 } else { 'ALL PASSED' }
