# Visual check of the tray menu and notifications against the test app. Private settings folder.
# Usage: tools\tray-check.ps1 [-Exe target\debug\latch-engine.exe]
param([string]$Exe = 'target\debug\latch-engine.exe')
$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root
$Exe = Join-Path $root $Exe
$work = "$root\artifacts\tray"
Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\out" | Out-Null
$env:APPDATA = "$work\appdata"
. "$root\tools\env.ps1"
Assert-NoLatchEngine
@{ output_directory = "$work\out"; auto_capture = $false; audio = @{ system = $false; microphone = $false }
   hotkeys = @{ save_replay = 'Ctrl+Shift+F13'; toggle_recording = 'Ctrl+Shift+F14'; toggle_replay = 'Ctrl+Shift+F15'; toggle_monitor = 'Ctrl+Shift+F19' } } |
    ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"

Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -Namespace T -Name U -MemberDefinition @'
[DllImport("user32.dll", CharSet = CharSet.Unicode)] public static extern IntPtr FindWindowW(string cls, string title);
[DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
[DllImport("user32.dll")] public static extern bool SetCursorPos(int x, int y);
[DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
[DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
'@
[void][T.U]::SetProcessDPIAware()
function shot($name) {
    $b = [Windows.Forms.Screen]::PrimaryScreen.Bounds
    $bmp = New-Object Drawing.Bitmap $b.Width, $b.Height
    [Drawing.Graphics]::FromImage($bmp).CopyFromScreen($b.Location, [Drawing.Point]::Empty, $b.Size)
    $bmp.Save("$work\$name.png"); $bmp.Dispose(); "screenshot $name.png ($($b.Width)x$($b.Height))"
}
function crop($name, $x, $y, $w, $h) {
    $src = [Drawing.Bitmap]::FromFile("$work\$name.png"); $dst = $src.Clone([Drawing.Rectangle]::new($x, $y, $w, $h), $src.PixelFormat)
    $dst.Save("$work\$name-crop.png"); $dst.Dispose(); $src.Dispose()
}
$engine = Start-Process $Exe -ArgumentList '--serve' -PassThru -WindowStyle Hidden -RedirectStandardError "$work\engine.log"
Start-Sleep 2
$tray = [T.U]::FindWindowW('LatchTray', [NullString]::Value)
"tray window: $tray"
$game = Start-Process "$root\target\release\dx11_target.exe" -ArgumentList 60 -PassThru
Start-Sleep 1
& $Exe --arm $game.Id hook | Out-Null
Start-Sleep 6
$b = [Windows.Forms.Screen]::PrimaryScreen.Bounds
# Open the menu with the cursor mid-screen (WM_APP+1 with WM_RBUTTONUP): TrackPopupMenu is modal on the tray thread.
[void][T.U]::SetCursorPos([int]($b.Width / 2), [int]($b.Height / 2))
[void][T.U]::PostMessageW($tray, 0x8001, [IntPtr]::Zero, [IntPtr]0x205)
Start-Sleep 1
shot 'menu-armed'
crop 'menu-armed' ([int]($b.Width / 2) - 20) ([int]($b.Height / 2) - 330) 460 350
[T.U]::keybd_event(0x1B, 0, 0, [UIntPtr]::Zero); [T.U]::keybd_event(0x1B, 0, 2, [UIntPtr]::Zero)   # Esc closes it
Start-Sleep 1
& $Exe --save | Out-Null
Start-Sleep 1.2
shot 'balloon'
Start-Sleep 4
& $Exe --start | Out-Null; Start-Sleep 2
[void][T.U]::SetCursorPos([int]($b.Width / 2), [int]($b.Height / 2))
[void][T.U]::PostMessageW($tray, 0x8001, [IntPtr]::Zero, [IntPtr]0x205)
Start-Sleep 1
shot 'menu-recording'
crop 'menu-recording' ([int]($b.Width / 2) - 20) ([int]($b.Height / 2) - 330) 460 350
[T.U]::keybd_event(0x1B, 0, 0, [UIntPtr]::Zero); [T.U]::keybd_event(0x1B, 0, 2, [UIntPtr]::Zero)
Start-Sleep 1
& $Exe --stop | Out-Null; & $Exe --disarm | Out-Null; Start-Sleep 1
& $Exe --save 2>&1 | Out-Null    # refused: not armed -> an error balloon
Start-Sleep 1.2
shot 'balloon-error'
& $Exe --shutdown | Out-Null; Stop-Process -Id $game.Id -ErrorAction SilentlyContinue
Start-Sleep 1
"engine exited: $($engine.HasExited)"
"engine log:"; Get-Content "$work\engine.log" | ForEach-Object { "  $_" }
