# Overlay notification check: shows, stays click-through / unfocused, hides itself, and follows the
# position and time settings. Private settings and pipe.
param([string]$Bin = 'target\debug')
$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
Assert-NoLatchEngine
$work = "$root\artifacts\overlay"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\out" | Out-Null
$env:APPDATA = "$work\appdata"
$oldPipe = $env:LATCH_PIPE; $env:LATCH_PIPE = '\\.\pipe\latch-test-overlay'
@{ output_directory = "$work\out"; auto_capture = $false; notifications = $true; overlay_notifications = $true; audio = @{ system = $false; microphone = $false }
   hotkeys = @{ save_replay = 'Ctrl+Shift+F13'; toggle_recording = 'Ctrl+Shift+F14'; toggle_replay = 'Ctrl+Shift+F15'; toggle_monitor = 'Ctrl+Shift+F19' } } |
    ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"
Add-Type -AssemblyName System.Windows.Forms, System.Drawing
Add-Type -Namespace O -Name W -MemberDefinition @"
[DllImport("user32.dll")] public static extern bool SetProcessDPIAware();
[DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c, string t);
[DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
[DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
[DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
public struct RECT { public int L,T,R,B; }
"@
[void][O.W]::SetProcessDPIAware()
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
function set-notification($position, $seconds) {
    $config = (rpc 'get_config').config
    $config.notification_position = $position; $config.notification_seconds = $seconds
    (rpc @{ set_config = @{ config = $config } }).ok
}
$engine = "$root\$Bin\latch-engine.exe"
$eng = Start-Process $engine -ArgumentList '--serve' -PassThru -WindowStyle Hidden; Start-Sleep 2
$game = Start-Process "$root\target\release\dx11_target.exe" -ArgumentList '90', '--borderless' -PassThru; Start-Sleep 3
& $engine --arm $game.Id hook | Out-Null; Start-Sleep 4.5   # the arm notification shows first
$overlay = [O.W]::FindWindowW('LatchOverlay', [NullString]::Value)
check 'overlay window exists, hidden at rest' ($overlay -ne [IntPtr]::Zero -and -not [O.W]::IsWindowVisible($overlay))
$before = [O.W]::GetForegroundWindow()
& $engine --replay off | Out-Null; Start-Sleep 1
check 'a notification shows the overlay' ([O.W]::IsWindowVisible($overlay))
check 'it did not take focus' ([O.W]::GetForegroundWindow() -eq $before)
$r = New-Object O.W+RECT; [void][O.W]::GetWindowRect($overlay, [ref]$r)
$w = $r.R - $r.L; $h = $r.B - $r.T
if ($w -gt 0) { $bmp = New-Object Drawing.Bitmap $w, $h; [Drawing.Graphics]::FromImage($bmp).CopyFromScreen($r.L, $r.T, 0, 0, (New-Object Drawing.Size $w, $h)); $bmp.Save("$work\overlay.png"); $bmp.Dispose() }
$b = [Windows.Forms.Screen]::FromPoint([Drawing.Point]::new($r.L + 5, $r.T + 5)).Bounds
check 'it sits in the top-right of its monitor' ($r.R -le $b.Right -and $r.T -ge $b.Top -and ($b.Right - $r.R) -lt 120 -and ($r.T - $b.Top) -lt 120) "rect $($r.L),$($r.T)-$($r.R),$($r.B) monitor $($b.Left),$($b.Top)-$($b.Right),$($b.Bottom)"
Start-Sleep 3.5
check 'it hides itself' (-not [O.W]::IsWindowVisible($overlay))
& $engine --replay on | Out-Null; Start-Sleep 0.5
& $engine --replay off | Out-Null; Start-Sleep 0.3
& $engine --replay on | Out-Null; Start-Sleep 1
check 'rapid notifications replace each other' ([O.W]::IsWindowVisible($overlay))
Start-Sleep 4
# Stands in for the in-game sidebar, which is found by its title.
$side = New-Object Windows.Forms.Form -Property @{ Text = 'Latch Sidebar'; FormBorderStyle = 'None'; StartPosition = 'Manual'; ShowInTaskbar = $false }
$side.Bounds = [Drawing.Rectangle]::new($b.Right - 500, $b.Top, 500, $b.Height); $side.Show()
& $engine --replay off | Out-Null; Start-Sleep 1
[void][O.W]::GetWindowRect($overlay, [ref]$r)
check 'it stays beside a sidebar at the right edge' ([O.W]::IsWindowVisible($overlay) -and $r.R -le $side.Left -and ($side.Left - $r.R) -lt 120) "rect $($r.L)-$($r.R), sidebar from $($side.Left)"
$side.Close()
# Replay is off here; each switch raises one notification.
$replayOn = $false
function send-notification { $script:replayOn = -not $script:replayOn; & $engine --replay $(if ($script:replayOn) { 'on' } else { 'off' }) | Out-Null }
foreach ($position in 'top_left', 'top_center', 'top_right', 'bottom_left', 'bottom_right') {
    $set = set-notification $position 3
    send-notification; Start-Sleep 1
    [void][O.W]::GetWindowRect($overlay, [ref]$r)
    $a = [Windows.Forms.Screen]::FromPoint([Drawing.Point]::new(($r.L + $r.R) / 2, ($r.T + $r.B) / 2)).WorkingArea
    $inside = $r.L -ge $a.Left -and $r.R -le $a.Right -and $r.T -ge $a.Top -and $r.B -le $a.Bottom
    $x = if ($position -like '*_left') { ($r.L - $a.Left) -lt 120 } elseif ($position -like '*_right') { ($a.Right - $r.R) -lt 120 } else { [Math]::Abs(($r.L - $a.Left) - ($a.Right - $r.R)) -le 2 }
    $y = if ($position -like 'top_*') { ($r.T - $a.Top) -lt 120 } else { ($a.Bottom - $r.B) -lt 120 }
    check "position $position" ($set -and [O.W]::IsWindowVisible($overlay) -and $inside -and $x -and $y) "rect $($r.L),$($r.T)-$($r.R),$($r.B) work area $($a.Left),$($a.Top)-$($a.Right),$($a.Bottom)"
}
$set = set-notification 'top_right' 5
send-notification; Start-Sleep 3.8
check 'a 5 s time keeps it visible past 3 s' ($set -and [O.W]::IsWindowVisible($overlay))
Start-Sleep 2.2
check 'and then hides it' (-not [O.W]::IsWindowVisible($overlay))
& $engine --shutdown | Out-Null; Stop-Process $game -ErrorAction SilentlyContinue
$env:LATCH_PIPE = $oldPipe
if ($fail) { "FAILED: $fail"; exit 1 } else { 'ALL PASSED' }
