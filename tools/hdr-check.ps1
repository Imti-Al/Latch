# HDR to SDR tone mapping (hdr.rs) through the D3D12 hook: FP16 scRGB and 10-bit PQ swapchains of
# dx12_target, whose thirds are neutral patches of 100, 203 and 1000 nits, and the unchanged SDR path.
# The first part uses the real display: with HDR on in Windows it also covers telling HDR10 from 10-bit
# SDR and WGC of an SDR window; otherwise those checks are skipped. LATCH_TEST_HDR=1 (engine process only) treats every display as HDR with SDR white 203 nits and every
# 10-bit swapchain as PQ, so no HDR display is needed. Colours are read from a decoded replay frame and,
# for FP16, a screenshot. The last part records real HDR files (`hdr_recording`) and reads their 10-bit codes and tags. Isolated: private control pipe (LATCH_PIPE) and settings; arms by process id.
param([string]$Bin = 'target\release')
$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
$env:LATCH_PIPE = '\\.\pipe\latch-test-hdr'
if ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:LATCH_PIPE) { throw 'an hdr-check engine is already running' }
$work = "$root\artifacts\hdr"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\out" | Out-Null
$oldAppData = $env:APPDATA; $oldTestHdr = $env:LATCH_TEST_HDR
$env:APPDATA = "$work\appdata"; $env:LATCH_TEST_HDR = $null
function set-config([hashtable]$more = @{}) {
@{ output_directory = "$work\out"; auto_capture = $false; notifications = $false; overlay_notifications = $false; audio = @{ system = $false; microphone = $false }
   hotkeys = @{ save_replay = 'Ctrl+Shift+F13'; toggle_recording = 'Ctrl+Shift+F14'; toggle_replay = 'Ctrl+Shift+F15'; toggle_monitor = 'Ctrl+Shift+F19'
                toggle_sidebar = 'Ctrl+Shift+F16'; screenshot = 'Ctrl+Shift+F17' } } + $more |
    ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"
}
set-config
Add-Type -AssemblyName System.Drawing, System.Windows.Forms
Add-Type -Namespace LatchTest -Name Window -MemberDefinition @'
[DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr window, IntPtr after, int x, int y, int w, int h, uint flags);
'@
$script:fail = 0; $script:eng = $null; $script:game = $null
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
$engine = "$root\$Bin\latch-engine.exe"
function send([string[]]$arguments) { & $engine @arguments 2>$null | Out-String | ConvertFrom-Json }
function wait-for([scriptblock]$condition, [int]$seconds = 10) {
    for ($i = 0; $i -lt $seconds * 5; $i++) { if (& $condition) { return $true }; Start-Sleep -Milliseconds 200 }
    return [bool](& $condition)
}
function start-engine([string]$log, [bool]$hdr) {
    if ($hdr) { $env:LATCH_TEST_HDR = '1' }
    $script:eng = Start-Process $engine -ArgumentList '--serve' -PassThru -WindowStyle Hidden -RedirectStandardError "$work\$log.log"
    $env:LATCH_TEST_HDR = $null
    [void](wait-for { (send '--status').ok })
}
function stop-engine {
    if ($script:eng -and -not $script:eng.HasExited) {
        [void](send '--shutdown')
        if (-not $script:eng.WaitForExit(10000)) { Stop-Process -Id $script:eng.Id -Force }
    }
    [void](wait-for { -not ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:LATCH_PIPE) })
}
function stop-game {
    if ($script:game -and -not $script:game.HasExited) { Stop-Process -Id $script:game.Id -Force -ErrorAction SilentlyContinue }
}

function srgb([double]$linear) {
    if ($linear -le 0.0031308) { $v = 12.92 * $linear } else { $v = 1.055 * [math]::Pow($linear, 1 / 2.4) - 0.055 }
    [int][math]::Round(255 * [math]::Min(1.0, $v))
}
# Expected grey of a patch: relative to reference white 203 nits, linear up to the knee k, then
# k + (1-k) * t(1 + t/T^2) / (1 + t), with t = (m-k)/(1-k) and T the same for the 1000 nit peak.
function tone-mapped([double]$nits) {
    $k = 0.5; $m = $nits / 203.0
    if ($m -le $k) { return srgb $m }
    $t = ($m - $k) / (1 - $k); $peak = (1000.0 / 203.0 - $k) / (1 - $k)
    srgb ($k + (1 - $k) * $t * (1 + $t / ($peak * $peak)) / (1 + $t))
}
$greys = @((tone-mapped 100), (tone-mapped 203), (tone-mapped 1000))   # about 186, 225, 255

# Mean colour of a small square around the middle of each third; $pixel returns r, g, b at x, y.
function thirds([int]$width, [int]$height, [scriptblock]$pixel) {
    foreach ($third in 0..2) {
        $cx = [int][math]::Floor($width * (2 * $third + 1) / 6); $cy = [int][math]::Floor($height / 2)
        $sum = 0, 0, 0; $count = 0
        foreach ($y in ($cy - 4)..($cy + 3)) {
            foreach ($x in ($cx - 4)..($cx + 3)) {
                $p = & $pixel $x $y
                foreach ($c in 0..2) { $sum[$c] += $p[$c] }
                $count++
            }
        }
        , @($sum | ForEach-Object { [int][math]::Round($_ / $count) })
    }
}
function check-patches($label, $colours, $expected = $greys) {
    $names = '100', '203', '1000'
    foreach ($i in 0..2) {
        $c = @($colours[$i]); $grey = $expected[$i]
        $near = @($c | Where-Object { [math]::Abs($_ - $grey) -gt 5 }).Count -eq 0
        $spread = ($c | Measure-Object -Maximum -Minimum)
        check "${label}: $($names[$i]) nits is neutral grey about $grey" ($c.Count -eq 3 -and $near -and ($spread.Maximum - $spread.Minimum) -le 6) "rgb=$($c -join ',')"
    }
}
# The SDR clear is red .35, animated green, blue .15 over the whole picture.
function check-sdr($label, $colours) {
    $bad = @($colours | Where-Object { [math]::Abs($_[0] - 89) -gt 5 -or [math]::Abs($_[2] - 38) -gt 5 })
    check "${label}: SDR colours unchanged (red about 89, blue about 38)" (@($colours).Count -eq 3 -and $bad.Count -eq 0) (($colours | ForEach-Object { $_ -join ',' }) -join ' | ')
}

# The frame in the middle of the file as rgb24. The MKV has no colour tags; its data is BT.709 limited.
function frame-colours($file) {
    $probe = & ffprobe -v error -select_streams v:0 -show_entries 'stream=width,height:format=duration' -of json $file | Out-String | ConvertFrom-Json
    $width = [int]$probe.streams[0].width; $height = [int]$probe.streams[0].height
    $middle = ([double]::Parse($probe.format.duration, [Globalization.CultureInfo]::InvariantCulture) / 2).ToString('0.###', [Globalization.CultureInfo]::InvariantCulture)
    $raw = "$work\frame.rgb"; Remove-Item $raw -ErrorAction SilentlyContinue
    & ffmpeg -v error -y -ss $middle -i $file -frames:v 1 -vf 'scale=in_color_matrix=bt709:in_range=tv:out_range=pc,format=rgb24' -f rawvideo $raw
    if (-not (Test-Path $raw)) { return }
    $bytes = [IO.File]::ReadAllBytes($raw)
    if ($bytes.Length -ne $width * $height * 3) { return }
    thirds $width $height { param($x, $y) $o = ($y * $width + $x) * 3; $bytes[$o], $bytes[$o + 1], $bytes[$o + 2] }
}
function picture-colours($file) {
    $image = New-Object Drawing.Bitmap $file
    try { thirds $image.Width $image.Height { param($x, $y) $p = $image.GetPixel($x, $y); $p.R, $p.G, $p.B } }
    finally { $image.Dispose() }
}

# Saves a replay, verifies it and reads the colours of its middle frame.
function save-and-read($label) {
    $s = (send '--status').status
    $before = @(Get-ChildItem "$work\out" -Recurse -Filter *.mkv | ForEach-Object FullName)
    [void](send '--save')
    Start-Sleep -Milliseconds 200
    [void](wait-for { -not (send '--status').status.save_in_progress })
    $file = Get-ChildItem "$work\out" -Recurse -Filter *.mkv | Where-Object { $before -notcontains $_.FullName } | Select-Object -Last 1
    $ok = $file -and (python -I "$root\tools\verify-mkv.py" $file.FullName | Out-String) -match '"ok": true'
    check "${label}: frames delivered and the replay verifies" ($s.encoded_frames -gt 60 -and $ok) "frames=$($s.encoded_frames) file=$($file.Name)"
    $script:file = $file
    $script:colours = @(); if ($file) { $script:colours = @(frame-colours $file.FullName) }
}

# The replay of the last case is an HDR10 file in $codec whose thirds have the PQ codes of 100, 203 and 1000 nits.
function check-hdr-file($label, [string]$codec) {
    $status = (send '--status').status
    check "${label}: the status says HDR and $codec" ($status.hdr -eq $true -and $status.video_codec -eq $codec) "$($status.hdr) $($status.video_codec)"
    $stream = (& ffprobe -v error -select_streams v:0 -show_streams -show_frames -read_intervals '%+#1' -of json $script:file.FullName | Out-String | ConvertFrom-Json).streams[0]
    $tags = "$($stream.codec_name) $($stream.pix_fmt) $($stream.color_range) $($stream.color_primaries) $($stream.color_transfer) $($stream.color_space)"
    check "${label}: 10 bits with HDR10 tags" ($tags -eq "$codec yuv420p10le tv bt2020 smpte2084 bt2020nc") $tags
    check "${label}: the file names a mastering display" ([bool](@($stream.side_data_list) | Where-Object { $_.side_data_type -like 'Mastering display*' }))
    $raw = "$work\frame.yuv"; Remove-Item $raw -ErrorAction SilentlyContinue
    & ffmpeg -v error -y -ss 1 -i $script:file.FullName -frames:v 1 -pix_fmt yuv420p10le -f rawvideo $raw
    $bytes = [IO.File]::ReadAllBytes($raw); $width = [int]$stream.width; $height = [int]$stream.height
    $sample = { param([int]$index) [BitConverter]::ToUInt16($bytes, 2 * $index) }
    foreach ($third in 0..2) {
        $x = [int][math]::Floor($width * (2 * $third + 1) / 6); $y = [int][math]::Floor($height / 2); $expected = (509, 573, 723)[$third]
        $chroma = $width * $height + [int][math]::Floor($y / 2) * ($width / 2) + [int][math]::Floor($x / 2)
        $codes = (& $sample ($y * $width + $x)), (& $sample $chroma), (& $sample ($chroma + $width * $height / 4))
        check "${label}: $((100, 203, 1000)[$third]) nits has the code $expected and no colour" `
            ([math]::Abs($codes[0] - $expected) -le 4 -and [math]::Abs($codes[1] - 512) -le 4 -and [math]::Abs($codes[2] - 512) -le 4) ($codes -join ',')
    }
}

# Arms a new dx12_target through the hook, saves a replay and checks it; leaves the capture running.
function start-case($label, [string[]]$flags, $backend = @(), $expected = 'd3d12-hook') {
    $script:game = Start-Process "$root\target\release\dx12_target.exe" -ArgumentList (@('90') + $flags) -PassThru -NoNewWindow
    Start-Sleep 1
    $r = send (@('--arm', "$($script:game.Id)") + $backend)
    check "${label}: captured by $expected" ($r.ok -and $r.status.capture_backend -eq $expected) "$($r.error) $($r.status.capture_backend)"
    Start-Sleep 4
    save-and-read $label
}
function end-case { [void](send '--disarm'); stop-game; Start-Sleep 1 }

try {
    $real = $true
    start-engine 'engine-sdr' $false
    start-case 'SDR' @()
    check-sdr 'SDR replay' $script:colours
    end-case
    start-case 'PQ, real display' @('--pq')
    if (Select-String -Path "$work\engine-sdr.log" -Pattern 'the display is not in HDR' -Quiet) {
        '      (display not in HDR: detection and WGC checks skipped)'
        $real = $false
        end-case
    } else {
        check-patches 'PQ replay, detected' $script:colours
        end-case
        start-case '10-bit SDR, real display' @('--sdr10')
        check-patches '10-bit SDR replay, detected' $script:colours @(130, 148, 192)
        end-case
        start-case 'FP16, real display' @('--hdr')
        check-patches 'FP16 replay, real display' $script:colours
        end-case
        start-case 'SDR window by WGC' @() @('wgc') 'wgc'
        check-sdr 'SDR window by WGC on an HDR display' $script:colours
        # The same capture goes on while the window moves to another display (HDR or not) and back.
        $other = [Windows.Forms.Screen]::AllScreens | Where-Object { -not $_.Primary } | Select-Object -First 1
        $primary = [Windows.Forms.Screen]::PrimaryScreen
        if ($other) {
            $script:game.Refresh()
            foreach ($screen in $other, $primary) {
                $where = if ($screen.Primary) { 'primary' } else { 'second' }
                [void][LatchTest.Window]::SetWindowPos($script:game.MainWindowHandle, [IntPtr]::Zero, $screen.Bounds.X + 200, $screen.Bounds.Y + 200, 0, 0, 0x15)
                Start-Sleep 4; [void](send @('--replay', 'off')); [void](send @('--replay', 'on')); Start-Sleep 4
                save-and-read "SDR window by WGC, moved to the $where display"
                # The left third only: with less display scaling the window is smaller than the picture.
                $left = @($script:colours)[0]
                check "SDR window by WGC, moved to the $where display: SDR colours unchanged" ($left -and [math]::Abs($left[0] - 89) -le 5 -and [math]::Abs($left[2] - 38) -le 5) ($left -join ',')
            }
        } else { '      (one display: moving between displays skipped)' }
        end-case
    }
    stop-engine

    start-engine 'engine-hdr' $true
    start-case 'SDR with LATCH_TEST_HDR' @()
    check-sdr 'SDR replay with LATCH_TEST_HDR' $script:colours
    end-case

    start-case 'FP16 scRGB' @('--hdr')
    check-patches 'FP16 replay' $script:colours
    $shot = (send '--screenshot').ok
    $png = $null
    if ($shot -and (wait-for { Get-ChildItem "$work\out" -Recurse -Filter *.png })) {
        Start-Sleep -Milliseconds 500   # the file appears before it is complete
        $png = Get-ChildItem "$work\out" -Recurse -Filter *.png | Select-Object -First 1
    }
    check 'FP16: a screenshot is saved' ([bool]$png)
    if ($png) { check-patches 'FP16 screenshot' @(picture-colours $png.FullName) }
    end-case

    start-case 'PQ 10-bit' @('--pq')
    check-patches 'PQ replay' $script:colours
    end-case
    stop-engine

    if ($real) {
        set-config @{ hdr_recording = $true }
        start-engine 'engine-files-real' $false
        start-case 'HDR file by WGC, real display' @('--hdr') @('wgc') 'wgc'
        check-hdr-file 'HDR file by WGC, real display' 'hevc'
        end-case
        start-case 'HDR file from PQ, detected' @('--pq')
        check-hdr-file 'HDR file from PQ, detected' 'hevc'
        end-case
        start-case '10-bit SDR with HDR files on, detected' @('--sdr10')
        check '10-bit SDR with HDR files on, detected: not HDR' (-not (send '--status').status.hdr)
        check-patches '10-bit SDR with HDR files on, detected' $script:colours @(130, 148, 192)
        end-case
        stop-engine
    }
    foreach ($codec in 'hevc', 'av1') {
        # H.264 has no HDR: the engine takes HEVC.
        set-config @{ hdr_recording = $true; video_codec = @{ hevc = 'h264'; av1 = 'av1' }[$codec] }
        start-engine "engine-files-$codec" $true
        start-case "HDR file from FP16, $codec" @('--hdr')
        check-hdr-file "HDR file from FP16, $codec" $codec
        Get-ChildItem "$work\out" -Recurse -Filter *.png | Remove-Item
        [void](send '--screenshot')
        $saved = wait-for { Get-ChildItem "$work\out" -Recurse -Filter *.png }
        check "HDR file, ${codec}: a screenshot is saved" $saved
        Start-Sleep -Milliseconds 500
        if ($saved) { check-patches "HDR file, ${codec}: screenshot" @(picture-colours (Get-ChildItem "$work\out" -Recurse -Filter *.png | Select-Object -First 1).FullName) }
        end-case
        start-case "HDR file from PQ, $codec" @('--pq')
        check-hdr-file "HDR file from PQ, $codec" $codec
        end-case
        start-case "SDR game with HDR files on, $codec" @()
        check-sdr "SDR game with HDR files on, $codec" $script:colours
        check "SDR game with HDR files on, ${codec}: not HDR" (-not (send '--status').status.hdr)
        end-case
        stop-engine
    }
} finally {
    stop-engine
    stop-game
    $env:APPDATA = $oldAppData; $env:LATCH_TEST_HDR = $oldTestHdr
}
foreach ($log in Get-ChildItem "$work\*.log") {
    "$($log.Name):"; Get-Content $log.FullName | Select-String 'capture|hook|hdr|10-bit' | ForEach-Object { "  $_" }
}
if ($script:fail) { "FAILED: $($script:fail)"; exit 1 } else { 'ALL PASSED' }
