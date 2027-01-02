# Vulkan implicit-layer policy and end-to-end capture. Uses a private pipe/APPDATA and loader env
# paths on the test app; LATCH_TEST_NO_VK_REGISTER ensures this never writes HKCU.
# The last part checks the performance monitor drawn in the game; -DrawingOnly runs nothing else.
param([string]$Bin = 'target\release', [switch]$DrawingOnly)
$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"; Assert-NoLatchEngine
$env:LATCH_PIPE = '\\.\pipe\latch-test-vulkan'
if ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:LATCH_PIPE) { throw 'a vulkan-check engine is already running' }
$env:LATCH_TEST_NO_VK_REGISTER = '1'
$work = "$root\artifacts\vulkan"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\out", "$work\layer", "$work\protected\EasyAntiCheat" | Out-Null
$env:APPDATA = "$work\appdata"
Copy-Item "$root\$Bin\latch_vk_layer.dll", "$root\crates\latch-vk-layer\latch_vk_layer.json" "$work\layer" -Force
$env:VK_ADD_IMPLICIT_LAYER_PATH = "$work\layer"
# Keep NVIDIA's layers, but do not let third-party overlays load D3D and change the API-policy test.
$env:VK_LOADER_LAYERS_DISABLE = 'VK_LAYER_RTSS,VK_LAYER_OBS_HOOK,VK_LAYER_EOS_Overlay,VK_LAYER_SUNSHINE_virtual_hdr,GalaxyOverlayVkLayer*,VK_LAYER_VALVE_steam_overlay,VK_LAYER_VALVE_steam_fossilize'
Remove-Item Env:DISABLE_LATCH_VULKAN_LAYER -ErrorAction SilentlyContinue
$engine = "$root\$Bin\latch-engine.exe"
$app = "$root\$Bin\vk_target.exe"; if (-not (Test-Path $app)) { $app = "$root\target\release\vk_target.exe" }
Copy-Item $app "$work\protected\acgame.exe" -Force
$fail = 0; $eng = $null; $apps = @(); $request = [IntPtr]::Zero
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
function write-config($enabled, $monitor = 'off') {
    @{ output_directory = "$work\out"; auto_capture = $false; notifications = $false; overlay_notifications = $false; vulkan_layer = $enabled
       audio = @{ system = $false; microphone = $false }
       monitor = @{ view = $monitor; background = 100 }; status_indicators = @{ recording = $monitor -ne 'off'; replay = $monitor -ne 'off'; position = 'bottom_right' }
       hotkeys = @{ save_replay = 'Ctrl+Shift+F13'; toggle_recording = 'Ctrl+Shift+F14'; toggle_replay = 'Ctrl+Shift+F15'; toggle_monitor = 'Ctrl+Shift+F19' } } |
        ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"
}
function start-engine($tag) {
    $script:eng = Start-Process $engine -ArgumentList '--serve' -PassThru -WindowStyle Hidden -RedirectStandardError "$work\engine-$tag.err" -RedirectStandardOutput "$work\engine-$tag.out"
    Start-Sleep 1
}
function stop-engine { if ($script:eng -and -not $script:eng.HasExited) { & $engine --shutdown | Out-Null; $script:eng.WaitForExit(10000) | Out-Null }; $script:eng = $null }
function arm($id, [string[]]$backend = @()) { & $engine --arm $id @backend 2>&1 | Out-String | ConvertFrom-Json }
function status { (& $engine --status | Out-String | ConvertFrom-Json).status }
function disarm { & $engine --disarm | Out-Null; Start-Sleep -Milliseconds 500 }
function start-app($name, $seconds, $delay = 0, $path = $app, $presentDelay = 0) {
    $p = Start-Process $path -ArgumentList $seconds, '--delay', $delay, '--present-delay', $presentDelay -PassThru -RedirectStandardError "$work\$name.err" -RedirectStandardOutput "$work\$name.out"
    $p.Handle | Out-Null  # Keep a handle so GetExitCodeProcess remains valid after the app exits.
    $script:apps += $p
    for ($i = 0; $i -lt 50 -and -not $p.HasExited; $i++) {
        if ((Get-Process -Id $p.Id).Modules | Where-Object ModuleName -eq 'latch_vk_layer.dll') { return $p }
        Start-Sleep -Milliseconds 100
    }
    return $p
}
function injected($p) { -not $p.HasExited -and [bool]((Get-Process -Id $p.Id).Modules | Where-Object ModuleName -eq 'latch_hook.dll') }
Add-Type @'
using System;
using System.Diagnostics;
using System.Runtime.InteropServices;
public static class LatchVkTest {
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr OpenFileMappingW(uint access, bool inherit, string name);
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr CreateEventW(IntPtr attributes, bool manual, bool initial, string name);
    [DllImport("kernel32.dll")] public static extern bool CloseHandle(IntPtr handle);
    [DllImport("kernel32.dll")] public static extern bool GetExitCodeProcess(IntPtr handle, out uint code);
    public static int ExitCode(Process p) { uint code; if (!GetExitCodeProcess(p.Handle, out code)) return -1; return (int)code; }
    public static bool Control(int pid) {
        IntPtr h = OpenFileMappingW(0xF001F, false, "Local\\LatchCapture-" + pid);
        if (h == IntPtr.Zero) return false;
        CloseHandle(h); return true;
    }
    [DllImport("kernel32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr OpenEventW(uint access, bool inherit, string name);
    public static bool Offscreen(int pid) {
        IntPtr h = OpenEventW(0x100000, false, "Local\\LatchVulkanOffscreen-" + pid);
        if (h == IntPtr.Zero) return false;
        CloseHandle(h); return true;
    }
    [DllImport("kernel32.dll")] static extern IntPtr MapViewOfFile(IntPtr mapping, uint access, uint high, uint low, UIntPtr bytes);
    [DllImport("kernel32.dll")] static extern bool UnmapViewOfFile(IntPtr view);
    static byte[] Block(string name, int bytes) {
        byte[] block = new byte[bytes];
        IntPtr h = OpenFileMappingW(4, false, name);
        if (h == IntPtr.Zero) return block;
        IntPtr view = MapViewOfFile(h, 4, 0, 0, (UIntPtr)(uint)bytes);
        if (view != IntPtr.Zero) { Marshal.Copy(view, block, 0, bytes); UnmapViewOfFile(view); }
        CloseHandle(h); return block;
    }
    // Of `MonitorHeader`: pictures shown, drawn frames, error, time on the presenting thread in 100 ns, sum and longest.
    public static long[] Drawn(int pid) {
        byte[] b = Block("Local\\LatchMonitor-" + pid, 112);
        return new long[] { BitConverter.ToInt32(b, 12) + BitConverter.ToInt32(b, 36), BitConverter.ToInt64(b, 64), BitConverter.ToUInt32(b, 76), BitConverter.ToInt64(b, 80), BitConverter.ToInt64(b, 88) };
    }
    // Of `FrameRing`: API and presents.
    public static long[] Frames(int pid) {
        byte[] b = Block("Local\\LatchFrames-" + pid, 32);
        return new long[] { BitConverter.ToInt32(b, 12), BitConverter.ToInt64(b, 24) };
    }
    [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern IntPtr FindWindowW(string name, string title);
    [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);
    public static bool MonitorWindow() { IntPtr w = FindWindowW("LatchMonitor", null); return w != IntPtr.Zero && IsWindowVisible(w); }
    struct Point { public int X, Y; }
    [DllImport("user32.dll")] static extern bool SetProcessDPIAware();
    [DllImport("user32.dll")] static extern bool ClientToScreen(IntPtr window, ref Point point);
    public static int[] Place(IntPtr window) {
        SetProcessDPIAware(); Point p = new Point(); ClientToScreen(window, ref p); return new int[] { p.X, p.Y };
    }
    [DllImport("user32.dll")] static extern void keybd_event(byte key, byte scan, uint flags, UIntPtr extra);
    [DllImport("user32.dll")] static extern bool SetForegroundWindow(IntPtr window);
    [DllImport("user32.dll")] public static extern IntPtr GetForegroundWindow();
    // An unassigned key gives the right to choose the window in front.
    public static void Front(IntPtr window) {
        keybd_event(0xE8, 0, 0, UIntPtr.Zero); keybd_event(0xE8, 0, 2, UIntPtr.Zero); SetForegroundWindow(window);
    }
    public static IntPtr Request(int pid) { return CreateEventW(IntPtr.Zero, true, false, "Local\\LatchVulkanRequest-" + pid); }
}
'@

# The performance monitor and the indicators, drawn in the game by the layer alone.
function start-drawn($name, $seconds, [string[]]$options = @()) {
    $p = Start-Process $app -ArgumentList (@($seconds) + $options) -PassThru -RedirectStandardError "$work\$name.err" -RedirectStandardOutput "$work\$name.out"
    $p.Handle | Out-Null; $script:apps += $p; $script:drawn = $p
    for ($i = 0; $i -lt 50 -and -not ((Get-Content "$work\$name.err" -Raw -ErrorAction SilentlyContinue) -match 'swapchain-ready'); $i++) { Start-Sleep -Milliseconds 100 }
    # The monitor is not for games behind another window.
    $p.Refresh(); [LatchVkTest]::Front($p.MainWindowHandle); Start-Sleep -Milliseconds 200
    if ([LatchVkTest]::GetForegroundWindow() -ne $p.MainWindowHandle) { "      $name is not in front: its checks will fail" }
}
function check-drawing {
    $began = Get-Date; write-config $true 'panel'; start-engine 'drawing'
    start-drawn 'drawn' 14
    $r = arm $drawn.Id; & $engine --start clean | Out-Null; Start-Sleep 4
    $a = [LatchVkTest]::Drawn($drawn.Id); $frames = [LatchVkTest]::Frames($drawn.Id); Start-Sleep 2
    $b = [LatchVkTest]::Drawn($drawn.Id); $later = [LatchVkTest]::Frames($drawn.Id)
    check 'the layer alone draws the monitor and the indicators in the game' ($r.status.capture_backend -eq 'vulkan-layer' -and $b[0] -eq 2 -and $b[1] - $a[1] -gt 100 -and $b[2] -eq 0 -and -not (injected $drawn)) "$($r.error) pictures=$($b[0]) draws=$($b[1] - $a[1]) error=$('{0:X}' -f $b[2])"
    check 'there is no window beside it' (-not [LatchVkTest]::MonitorWindow())
    check 'the frame times of the game arrive' ($later[0] -eq 4 -and $later[1] - $frames[1] -gt 100) "api=$($later[0]) frames=$($later[1] - $frames[1])"
    $mean = ($b[3] - $a[3]) / [Math]::Max(1, $b[1] - $a[1]) / 10
    check 'drawing takes the presenting thread little time' ($mean -lt 200) "mean $mean us"
    "      time per frame: mean $([Math]::Round($mean, 1)) us, longest $($b[4] / 10) us"
    # Counts pixels of the card, whose colour the game never shows.
    Add-Type -AssemblyName System.Drawing
    $place = [LatchVkTest]::Place($drawn.MainWindowHandle)
    $bitmap = New-Object Drawing.Bitmap 600, 300; [Drawing.Graphics]::FromImage($bitmap).CopyFromScreen($place[0], $place[1], 0, 0, $bitmap.Size); $bitmap.Save("$work\drawn.png"); $card = 0
    for ($y = 0; $y -lt 300; $y += 4) { for ($x = 0; $x -lt 600; $x += 4) { $c = $bitmap.GetPixel($x, $y); if ($c.R -lt 30 -and $c.G -lt 35 -and $c.B -lt 40) { $card++ } } }
    $bitmap.Dispose(); check 'the panel is on the screen' ($card -gt 500) $card
    & $engine --stop | Out-Null; & $engine --save | Out-Null; Start-Sleep 2
    $files = @(Get-ChildItem "$work\out" -Recurse -Filter *.mkv | Where-Object CreationTime -gt $began); $spread = 0; $count = 0
    foreach ($file in $files) {
        # The game clears to one colour, so a panel would show as a spread inside a frame.
        $stats = & ffmpeg -v error -i $file.FullName -vf 'crop=iw-16:ih-16,signalstats,metadata=print:file=-' -f null - | Select-String 'Y(MIN|MAX)=(\d+)' | ForEach-Object { [int]$_.Matches[0].Groups[2].Value }
        for ($i = 0; $i + 1 -lt $stats.Count; $i += 2) { $spread = [Math]::Max($spread, [Math]::Abs($stats[$i + 1] - $stats[$i])); $count++ }
    }
    check 'recording and replay have no trace of it' ($files.Count -eq 2 -and $count -gt 200 -and $spread -lt 16) "files=$($files.Count) frames=$count spread=$spread"
    $drawn.WaitForExit(20000) | Out-Null
    $text = Get-Content "$work\drawn.err" -Raw; $longest = if ($text -match 'longest_frame_ms=(\d+)') { [int]$Matches[1] } else { -1 }
    check 'the game never stalled and exits cleanly' ($drawn.HasExited -and [LatchVkTest]::ExitCode($drawn) -eq 0 -and $longest -ge 0 -and $longest -lt 60) "exit=$([LatchVkTest]::ExitCode($drawn)) longest=$longest ms"
    disarm
    foreach ($options in '--unorm', '--scrgb', '--pq', '--no-attachment', '--recreate 1 --resize') {
        start-drawn 'drawn-other' 7 ($options -split ' '); $r = arm $drawn.Id; Start-Sleep 3
        $a = [LatchVkTest]::Drawn($drawn.Id); Start-Sleep 2; $b = [LatchVkTest]::Drawn($drawn.Id)
        $drawn.WaitForExit(20000) | Out-Null; disarm
        check "drawn with $options, and a clean exit" ($b[1] - $a[1] -gt 90 -and $b[2] -eq 0 -and $drawn.HasExited -and [LatchVkTest]::ExitCode($drawn) -eq 0) "$($r.error) draws=$($b[1] - $a[1]) error=$('{0:X}' -f $b[2])"
    }
    start-drawn 'compute' 8 '--compute'; $r = arm $drawn.Id; Start-Sleep 4
    $a = [LatchVkTest]::Drawn($drawn.Id)
    check 'a game that presents without a graphics queue gets the window' ($r.ok -and $a[1] -eq 0 -and [LatchVkTest]::MonitorWindow()) "$($r.error) draws=$($a[1]) error=$('{0:X}' -f $a[2])"
    $drawn.WaitForExit(20000) | Out-Null; disarm
    check 'and exits cleanly' ($drawn.HasExited -and [LatchVkTest]::ExitCode($drawn) -eq 0)
    stop-engine
}

try {
    if ($DrawingOnly) { check-drawing; return }
    write-config $true
    start-engine 'main'

    $inert = start-app 'inert' 3
    $exited = $inert.WaitForExit(15000); $exitCode = [LatchVkTest]::ExitCode($inert)
    check 'unrequested app runs with the layer as pass-through' ($exited -and $exitCode -eq 0) "exited=$exited exit=$exitCode"
    check 'unrequested app is prepared for capture but has no control block' (-not [LatchVkTest]::Control($inert.Id) -and (Get-Content "$work\inert.err" -Raw) -match 'external_memory_fn=1')

    $game = start-app 'requested' 18 4
    $started = Get-Date; $r = arm $game.Id; $took = ((Get-Date) - $started).TotalSeconds
    check 'requested Vulkan app uses the layer, not injection' ($r.ok -and $r.status.capture_backend -eq 'vulkan-layer' -and -not (injected $game)) "$($r.error) $($r.status.capture_backend)"
    Start-Sleep 4
    $s = status
    check 'Vulkan layer delivers frames' ($s.encoded_frames -gt 60) "frames=$($s.encoded_frames) error=$($s.last_error)"
    & $engine --save | Out-Null
    for ($i = 0; $i -lt 50 -and (status).save_in_progress; $i++) { Start-Sleep -Milliseconds 200 }
    $file = Get-ChildItem "$work\out" -Recurse -Filter *.mkv | Sort-Object LastWriteTime | Select-Object -Last 1
    $verified = $file -and (python -I "$root\tools\verify-mkv.py" $file.FullName | Out-String) -match '"ok": true'
    check 'Vulkan replay passes verify-mkv' $verified "file=$($file.Name)"
    disarm

    # Physical devices from vkEnumeratePhysicalDeviceGroups were never seen by the layer's enumerate hook.
    $groups = Start-Process $app -ArgumentList 12, '--delay', 3, '--groups' -PassThru -RedirectStandardError "$work\groups.err" -RedirectStandardOutput "$work\groups.out"
    $groups.Handle | Out-Null; $apps += $groups
    for ($i = 0; $i -lt 50 -and -not ((Get-Content "$work\groups.out" -Raw -ErrorAction SilentlyContinue) -match 'instance-ready'); $i++) { Start-Sleep -Milliseconds 100 }
    $r = arm $groups.Id
    Start-Sleep 3
    $s = status
    check 'device from vkEnumeratePhysicalDeviceGroups still captures through the layer' ($r.ok -and $r.status.capture_backend -eq 'vulkan-layer' -and $s.encoded_frames -gt 30) "$($r.error) $($r.status.capture_backend) frames=$($s.encoded_frames)"
    disarm
    $groups.WaitForExit(20000) | Out-Null
    check 'groups app exits cleanly' ($groups.HasExited -and [LatchVkTest]::ExitCode($groups) -eq 0)

    # Capture of a game that was started before anything asked for it.
    function wait-swapchain($name) {
        for ($i = 0; $i -lt 50 -and -not ((Get-Content "$work\$name.err" -Raw -ErrorAction SilentlyContinue) -match 'swapchain-ready'); $i++) { Start-Sleep -Milliseconds 100 }
    }
    function vram($p) { [math]::Round(((Get-Counter "\GPU Process Memory(pid_$($p.Id)_*)\Dedicated Usage" -ErrorAction SilentlyContinue).CounterSamples | Measure-Object CookedValue -Sum).Sum / 1MB, 1) }
    $late = start-app 'late' 32
    wait-swapchain 'late'; Start-Sleep 2
    check 'running game has no control block before a request' (-not [LatchVkTest]::Control($late.Id))
    $before = vram $late
    $started = Get-Date; $r = arm $late.Id; $took = ((Get-Date) - $started).TotalSeconds
    check 'arming a running game uses the layer, not injection' ($r.ok -and $r.status.capture_backend -eq 'vulkan-layer' -and $took -lt 4 -and -not (injected $late)) "$($r.error) $($r.status.capture_backend) ${took}s"
    Start-Sleep 4; $s = status; $saved = Get-Date
    check 'running game delivers frames' ($s.encoded_frames -gt 150) "frames=$($s.encoded_frames) error=$($s.last_error)"
    & $engine --save | Out-Null
    for ($i = 0; $i -lt 50 -and (status).save_in_progress; $i++) { Start-Sleep -Milliseconds 200 }
    $file = Get-ChildItem "$work\out" -Recurse -Filter *.mkv | Where-Object LastWriteTime -gt $saved | Sort-Object LastWriteTime | Select-Object -Last 1
    $verified = $file -and (python -I "$root\tools\verify-mkv.py" $file.FullName | Out-String) -match '"ok": true'
    # The app clears to red 0.35, blue 0.15 (linear) and changing green: about 160 and 108 in the file.
    & ffmpeg -v error -y -ss 1 -i $file.FullName -frames:v 1 -vf 'crop=iw/2:ih/2,scale=1:1' -f rawvideo -pix_fmt rgb24 "$work\pixel.rgb"
    $pixel = if (Test-Path "$work\pixel.rgb") { [IO.File]::ReadAllBytes("$work\pixel.rgb") } else { 0, 0, 0 }
    check 'its replay is valid and shows the picture' ($verified -and [math]::Abs($pixel[0] - 160) -lt 15 -and [math]::Abs($pixel[2] - 108) -lt 15) "file=$($file.Name) rgb=$($pixel -join ',')"
    $ok = $true; $detail = ''
    foreach ($round in 1..3) {
        if ($round -eq 2) { disarm } else { & $engine --disarm | Out-Null }  # With and without time for the layer to notice.
        $r = arm $late.Id; Start-Sleep 2; $s = status
        $detail += " $($r.status.capture_backend)/$($s.encoded_frames)"
        if (-not $r.ok -or $r.status.capture_backend -ne 'vulkan-layer' -or $s.encoded_frames -lt 60) { $ok = $false }
    }
    check 'the same game can be armed again and again' $ok $detail
    disarm; Start-Sleep 2; $after = vram $late
    "      video memory of the app: $before MB before, $after MB after capture"
    $late.WaitForExit(40000) | Out-Null
    $text = Get-Content "$work\late.err" -Raw; $longest = if ($text -match 'longest_frame_ms=(\d+)') { [int]$Matches[1] } else { -1 }
    check 'the app never stalled and exits cleanly' ($late.HasExited -and [LatchVkTest]::ExitCode($late) -eq 0 -and $longest -ge 0 -and $longest -lt 60) "exit=$([LatchVkTest]::ExitCode($late)) longest=$longest ms"
    "      longest frame of the app: $longest ms"

    $recreate = Start-Process $app -ArgumentList 14, '--recreate', 2 -PassThru -RedirectStandardError "$work\recreate.err" -RedirectStandardOutput "$work\recreate.out"
    $recreate.Handle | Out-Null; $apps += $recreate; wait-swapchain 'recreate'; Start-Sleep 1
    $r = arm $recreate.Id; Start-Sleep 7; $s = status
    check 'capture goes on when the game replaces its swapchain' ($r.ok -and $s.capture_backend -eq 'vulkan-layer' -and $s.encoded_frames -gt 330) "$($r.error) $($s.capture_backend) frames=$($s.encoded_frames)"
    disarm
    $recreate.WaitForExit(20000) | Out-Null
    check 'and it exits cleanly' ($recreate.HasExited -and [LatchVkTest]::ExitCode($recreate) -eq 0)

    # The layer refuses the next swapchain, here because anti-cheat appears beside the game.
    New-Item -ItemType Directory -Force "$work\turning" | Out-Null; Copy-Item $app "$work\turning\turninggame.exe" -Force
    $turning = Start-Process "$work\turning\turninggame.exe" -ArgumentList 20, '--recreate', 4 -PassThru -RedirectStandardError "$work\turning.err" -RedirectStandardOutput "$work\turning.out"
    $turning.Handle | Out-Null; $apps += $turning; wait-swapchain 'turning'; Start-Sleep 1
    $r = arm $turning.Id; $first = $r.status.capture_backend
    New-Item -ItemType Directory -Force "$work\turning\EasyAntiCheat" | Out-Null
    for ($i = 0; $i -lt 50 -and (status).capture_backend -ne 'wgc'; $i++) { Start-Sleep -Milliseconds 200 }
    $frames = (status).encoded_frames; Start-Sleep 3; $s = status
    check 'a swapchain the layer refuses during a capture: WGC takes over' ($r.ok -and $first -eq 'vulkan-layer' -and $s.capture_backend -eq 'wgc' -and $s.encoded_frames - $frames -gt 100 -and -not (injected $turning)) "$($r.error) $first -> $($s.capture_backend) frames=$frames..$($s.encoded_frames) $($s.last_error)"
    disarm
    $turning.WaitForExit(30000) | Out-Null
    check 'and that app exits cleanly' ($turning.HasExited -and [LatchVkTest]::ExitCode($turning) -eq 0)

    # Destroying the device in the middle of a capture, slots and all.
    $ending = start-app 'ending' 5; wait-swapchain 'ending'; Start-Sleep 1
    $r = arm $ending.Id; $ending.WaitForExit(20000) | Out-Null
    check 'a captured game can exit' ($r.ok -and $r.status.capture_backend -eq 'vulkan-layer' -and $ending.HasExited -and [LatchVkTest]::ExitCode($ending) -eq 0) "$($r.error) $($r.status.capture_backend)"
    disarm

    $old = Start-Process $app -ArgumentList 12, '--api10' -PassThru -RedirectStandardError "$work\api10.err" -RedirectStandardOutput "$work\api10.out"
    $old.Handle | Out-Null; $apps += $old; wait-swapchain 'api10'; Start-Sleep 1
    foreach ($round in 1, 2) {
        $started = Get-Date; $r = arm $old.Id; $took = ((Get-Date) - $started).TotalSeconds
        check "Vulkan 1.0 game falls back to WGC promptly (arm $round)" ($r.ok -and $r.status.capture_backend -eq 'wgc' -and $took -lt 3 -and -not (injected $old) -and ([regex]::Matches((Get-Content "$work\engine-main.err" -Raw), 'layer reported a capture fault')).Count -eq $round) "$($r.error) $($r.status.capture_backend) ${took}s"
        disarm
    }

    # A Direct3D game that also uses Vulkan: hooked only while the layer knows that no instance can present.
    function start-mixed($name, [string[]]$options) {
        $p = Start-Process $app -ArgumentList $options -PassThru -RedirectStandardError "$work\$name.err" -RedirectStandardOutput "$work\$name.out"
        $p.Handle | Out-Null; $script:apps += $p
        for ($i = 0; $i -lt 50 -and -not ((Get-Content "$work\$name.out" -Raw -ErrorAction SilentlyContinue) -match 'instance-ready'); $i++) { Start-Sleep -Milliseconds 100 }
        Start-Sleep -Milliseconds 500
        $script:mixed = $p
    }
    function has-modules($p) { $names = (Get-Process -Id $p.Id).Modules.ModuleName; $names -contains 'latch_vk_layer.dll' -and $names -contains 'd3d11.dll' }
    start-mixed 'offscreen' @(12, '--offscreen', '--present-d3d11')
    $both = has-modules $mixed; $r = arm $mixed.Id; Start-Sleep 3; $s = status
    check 'D3D11 game with an offscreen Vulkan instance gets the hook' ($both -and $r.ok -and $r.status.capture_backend -eq 'd3d11-hook' -and $s.encoded_frames -gt 60) "modules=$both $($r.error) $($r.status.capture_backend) frames=$($s.encoded_frames)"
    check 'its Vulkan side is told apart by the marker' ([LatchVkTest]::Offscreen($mixed.Id))
    disarm
    $mixed.WaitForExit(20000) | Out-Null
    check 'hooked D3D11 and Vulkan app exits cleanly' ($mixed.HasExited -and [LatchVkTest]::ExitCode($mixed) -eq 0)

    start-mixed 'surface' @(12, '--present-d3d11', '--surface')
    $both = has-modules $mixed; $r = arm $mixed.Id
    check 'D3D11 game whose Vulkan could present is not injected' ($both -and $r.ok -and $r.status.capture_backend -eq 'wgc' -and -not (injected $mixed) -and -not [LatchVkTest]::Offscreen($mixed.Id)) "modules=$both $($r.error) $($r.status.capture_backend)"
    disarm

    start-mixed 'starting' @(10, '--offscreen', '--d3d11', '--delay', 4)
    $both = has-modules $mixed; $r = arm $mixed.Id
    check 'starting Vulkan game with D3D11 and an earlier offscreen instance uses the layer, not injection' ($both -and $r.ok -and $r.status.capture_backend -eq 'vulkan-layer' -and -not (injected $mixed)) "modules=$both $($r.error) $($r.status.capture_backend)"
    disarm

    stop-engine; write-config $false; start-engine 'disabled'
    $disabled = start-app 'disabled' 8
    $started = Get-Date; $r = arm $disabled.Id; $took = ((Get-Date) - $started).TotalSeconds
    check 'vulkan_layer=false chooses WGC immediately' ($r.ok -and $r.status.capture_backend -eq 'wgc' -and $took -lt 3) "$($r.error) $($r.status.capture_backend) ${took}s"
    check 'disabled setting leaves the loaded layer inert' (-not [LatchVkTest]::Control($disabled.Id) -and -not (injected $disabled))
    disarm

    stop-engine; write-config $true; start-engine 'protected'
    $env:DISABLE_LATCH_VULKAN_LAYER = '1'
    $missing = Start-Process $app -ArgumentList 8, '--delay', 4 -PassThru -RedirectStandardError "$work\missing.err" -RedirectStandardOutput "$work\missing.out"
    $apps += $missing
    Remove-Item Env:DISABLE_LATCH_VULKAN_LAYER
    for ($i = 0; $i -lt 30 -and -not ((Get-Content "$work\missing.out" -Raw -ErrorAction SilentlyContinue) -match 'instance-ready'); $i++) { Start-Sleep -Milliseconds 50 }
    $r = arm $missing.Id
    check 'enabled but layer not loaded chooses WGC with restart guidance' ($r.ok -and $r.status.capture_backend -eq 'wgc' -and (Get-Content "$work\engine-protected.err" -Raw) -match 'restart the game after enabling') "$($r.error) $($r.status.capture_backend)"
    disarm

    $protected = start-app 'protected' 8 4 "$work\protected\acgame.exe"
    # Deliberately request at the right time: the layer's own policy must still refuse capture.
    $request = [LatchVkTest]::Request($protected.Id)
    $r = arm $protected.Id
    check 'anti-cheat-marked Vulkan copy uses WGC and is not injected' ($r.ok -and $r.status.capture_backend -eq 'wgc' -and -not (injected $protected)) "$($r.error) $($r.status.capture_backend)"
    check 'anti-cheat-marked copy stays inert even with a request object' ($request -ne [IntPtr]::Zero -and -not [LatchVkTest]::Control($protected.Id))
    for ($i = 0; $i -lt 60 -and -not ((Get-Content "$work\protected.err" -Raw -ErrorAction SilentlyContinue) -match 'device-ready'); $i++) { Start-Sleep -Milliseconds 100 }
    check 'and its device is created unchanged' ((Get-Content "$work\protected.err" -Raw) -match 'device-ready external_memory_fn=0')
    disarm

    $marked = Start-Process "$work\protected\acgame.exe" -ArgumentList 6, '--offscreen', '--present-d3d11' -PassThru -RedirectStandardError "$work\marked.err" -RedirectStandardOutput "$work\marked.out"
    $apps += $marked; Start-Sleep 2
    $r = arm $marked.Id
    check 'anti-cheat-marked D3D11 and Vulkan copy publishes nothing and is not injected' ($r.ok -and $r.status.capture_backend -eq 'wgc' -and (has-modules $marked) -and -not (injected $marked) -and -not [LatchVkTest]::Offscreen($marked.Id)) "$($r.error) $($r.status.capture_backend)"
    disarm
    stop-engine

    # Registration: scratch key (LATCH_TEST_VK_KEY), never Khronos'. Own value is added/removed, another copy of Latch's goes, others stay.
    $scratch = 'HKCU\Software\LatchVulkanCheck\ImplicitLayers'
    reg delete 'HKCU\Software\LatchVulkanCheck' /f 2>$null | Out-Null
    reg add $scratch /v 'C:\other\layer.json' /t REG_DWORD /d 0 /f | Out-Null
    reg add $scratch /v 'C:\old copy\latch_vk_layer.json' /t REG_DWORD /d 0 /f | Out-Null
    $own = "$root\$Bin\latch-engine.exe" -replace '[^\\]+$', 'latch_vk_layer.json'
    Remove-Item Env:LATCH_TEST_NO_VK_REGISTER; $env:LATCH_TEST_VK_KEY = $scratch
    Copy-Item "$root\crates\latch-vk-layer\latch_vk_layer.json" (Split-Path $engine) -Force -ErrorAction SilentlyContinue
    function reg-has($name) { (reg query $scratch /v $name 2>$null | Out-String) -match [regex]::Escape($name) }
    write-config $true; start-engine 'reg-on'
    check 'vulkan_layer=true registers only the engine own manifest' ((reg-has $own) -and (reg-has 'C:\other\layer.json'))
    check 'vulkan_layer=true removes the manifest of another copy of Latch' (-not (reg-has 'C:\old copy\latch_vk_layer.json'))
    stop-engine; write-config $false; start-engine 'reg-off'
    check 'vulkan_layer=false removes only the engine own value' (-not (reg-has $own) -and (reg-has 'C:\other\layer.json'))
    stop-engine
    reg delete 'HKCU\Software\LatchVulkanCheck' /f | Out-Null
    $env:LATCH_TEST_NO_VK_REGISTER = '1'; Remove-Item Env:LATCH_TEST_VK_KEY

    check-drawing

    'engine log:'; Get-ChildItem "$work\engine-*.err" | ForEach-Object { Get-Content $_ | Select-String 'capture|Vulkan|WGC' | ForEach-Object { "  $_" } }
} catch {
    $script:fail++
    "FAIL  unexpected test error: $_"
} finally {
    stop-engine
    reg delete 'HKCU\Software\LatchVulkanCheck' /f 2>$null | Out-Null
    foreach ($p in $apps) { if ($p -and -not $p.HasExited) { Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue } }
    if ($request -ne [IntPtr]::Zero) { [LatchVkTest]::CloseHandle($request) | Out-Null }
    if ($fail) { "FAILED: $fail"; exit 1 } else { 'ALL PASSED' }
}
