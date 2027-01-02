# Foreground capture target: which app is chosen when Latch (the popup) or the shell is in front.
# Fully isolated: a private control pipe (LATCH_PIPE) and settings folder, so a user's running
# engine is never reached. Two copies of the test app stand in for "Valheim" and "Notepad".
param([string]$Bin = 'target\debug')
$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
$env:LATCH_PIPE = '\\.\pipe\latch-test-foreground'
if ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:LATCH_PIPE) { throw 'a foreground-check engine is already running' }
$work = "$root\artifacts\foreground"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\out" | Out-Null
$env:APPDATA = "$work\appdata"
@{ output_directory = "$work\out"; auto_capture = $false; notifications = $false; overlay_notifications = $false; capture_target = @{ mode = 'foreground' }
   audio = @{ system = $false; microphone = $false }
   hotkeys = @{ save_replay = 'Ctrl+Shift+F13'; toggle_recording = 'Ctrl+Shift+F14'; toggle_replay = 'Ctrl+Shift+F15'; toggle_monitor = 'Ctrl+Shift+F19' } } |
    ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"
Copy-Item "$root\target\release\dx11_target.exe" "$work\appalpha.exe"; Copy-Item "$root\target\release\dx11_target.exe" "$work\appbeta.exe"
Add-Type -Namespace FC -Name W -MemberDefinition @"
[DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c, string t);
[DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
[DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr h);
[DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
[DllImport("user32.dll")] public static extern uint GetWindowThreadProcessId(IntPtr h, IntPtr pid);
[DllImport("kernel32.dll")] public static extern uint GetCurrentThreadId();
[DllImport("user32.dll")] public static extern bool AttachThreadInput(uint a, uint b, bool attach);
[DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte s, uint f, UIntPtr e);
public static bool Focus(IntPtr h) {
    uint fg = GetWindowThreadProcessId(GetForegroundWindow(), IntPtr.Zero), me = GetCurrentThreadId();
    keybd_event(0x12, 0, 0, UIntPtr.Zero); keybd_event(0x12, 0, 2, UIntPtr.Zero);
    AttachThreadInput(me, fg, true); SetForegroundWindow(h); AttachThreadInput(me, fg, false);
    return GetForegroundWindow() == h;
}
"@
$fail = 0
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
$engine = "$root\$Bin\latch-engine.exe"
function arm { & $engine --arm 2>&1 | Out-String | ConvertFrom-Json }
function disarm { & $engine --disarm | Out-Null; Start-Sleep 1 }
function focus($h) { if (-not [FC.W]::Focus($h)) { "  (could not focus $h)" } }
function to-shell { [void][FC.W]::Focus([FC.W]::FindWindowW('Shell_TrayWnd', [NullString]::Value)); Start-Sleep 0.5 }
function start-engine { Start-Process $engine -ArgumentList '--serve' -PassThru -WindowStyle Hidden -RedirectStandardError "$work\engine-$(Get-Random).log"; Start-Sleep 2 }

# 4. Nothing but the shell has had focus since the engine started: a clear refusal.
to-shell
$eng = start-engine
$r = arm
check 'no previous application -> refusal' (-not $r.ok -and $r.error -match 'no application to capture') $r.error

$alpha = Start-Process "$work\appalpha.exe" -ArgumentList 120 -PassThru
$beta = Start-Process "$work\appbeta.exe" -ArgumentList 120 -PassThru; Start-Sleep 2
$alpha.Refresh(); $beta.Refresh()
# 1/2. The app in front when arming (hotkey path, unchanged): that app.
focus $alpha.MainWindowHandle; Start-Sleep 0.5
$r = arm; check 'app in front is captured' ($r.ok -and $r.status.executable -eq 'appalpha') "$($r.error) $($r.status.executable)"; disarm
# 3. Two apps used in turn, then Latch's popup opened: the most recent app.
focus $alpha.MainWindowHandle; Start-Sleep 0.3; focus $beta.MainWindowHandle; Start-Sleep 0.5
$popup = Start-Process "$root\$Bin\latch-popup.exe" -ArgumentList '--popup', 3000, 2120, 3040, 2160 -PassThru; Start-Sleep 2.5
$popupFront = [FC.W]::GetForegroundWindow() -eq [FC.W]::FindWindowW([NullString]::Value, 'Latch Popup')
$r = arm
check 'popup in front -> most recent app (beta)' ($r.ok -and $r.status.executable -eq 'appbeta') "popup in front=$popupFront $($r.error) $($r.status.executable)"
Stop-Process $popup -ErrorAction SilentlyContinue; disarm
# Shell in front after using alpha (desktop, taskbar, overflow): still alpha.
focus $alpha.MainWindowHandle; Start-Sleep 0.3; to-shell
$r = arm; check 'taskbar in front -> last app (alpha)' ($r.ok -and $r.status.executable -eq 'appalpha') "$($r.error) $($r.status.executable)"; disarm
# 5a. Last app minimised: refusal naming it, nothing armed.
# The shell is in front first: minimising or closing the focused app would make Windows activate
# another app, which then rightly becomes the last app.
focus $beta.MainWindowHandle; Start-Sleep 0.3; to-shell; [void][FC.W]::ShowWindow($beta.MainWindowHandle, 7); Start-Sleep 0.5
$r = arm; check 'last app minimised -> refusal naming it' (-not $r.ok -and $r.error -match 'appbeta is minimised') "$($r.error) $($r.status.executable)"; disarm
# 5b. Last app closed: refusal, never another window that reused the handle.
# 5b. Last app closed. Windows then activates some window: the shell (-> refusal) or another app
# (-> that live app is the target). Either is fine; the closed app must never be armed.
[void][FC.W]::ShowWindow($beta.MainWindowHandle, 9); focus $beta.MainWindowHandle; Start-Sleep 0.3
$popup = Start-Process "$root\$Bin\latch-popup.exe" -ArgumentList '--popup', 3000, 2120, 3040, 2160 -PassThru; Start-Sleep 2.5
Stop-Process $beta; Start-Sleep 1
$r = arm; check 'last app closed -> refusal or another live app, never the closed one' ((-not $r.ok -and $r.error -match 'has closed') -or ($r.ok -and $r.status.executable -ne 'appbeta')) "$($r.error) $($r.status.executable)"; "  (closed case resolved to: $(if ($r.ok) { $r.status.executable } else { $r.error }))"; disarm

Stop-Process $popup -ErrorAction SilentlyContinue; & $engine --shutdown | Out-Null; Stop-Process $alpha -ErrorAction SilentlyContinue
if ($fail) { "FAILED: $fail"; exit 1 } else { 'ALL PASSED' }
