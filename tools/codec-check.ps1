# Recording format (`video_codec`): a replay and a recording in H.264, HEVC and AV1, through the hook and
# through Windows, from the engine to files that decode without an error. Isolated: private control pipe (LATCH_PIPE) and settings; arms by process id.
param([string]$Bin = 'target\release')
$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
$env:LATCH_PIPE = '\\.\pipe\latch-test-codec'
if ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:LATCH_PIPE) { throw 'a codec-check engine is already running' }
$work = "$root\artifacts\codec"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\out" | Out-Null
$oldAppData = $env:APPDATA; $env:APPDATA = "$work\appdata"
$script:fail = 0; $eng = $null; $game = $null
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
$engine = "$root\$Bin\latch-engine.exe"
function send([string[]]$arguments) { & $engine @arguments 2>$null | Out-String | ConvertFrom-Json }
function status { (send '--status').status }
function wait-for([scriptblock]$condition, [int]$seconds = 10) {
    for ($i = 0; $i -lt $seconds * 5; $i++) { if (& $condition) { return $true }; Start-Sleep -Milliseconds 200 }
    return [bool](& $condition)
}
function files { @(Get-ChildItem "$work\out" -Recurse -Filter *.mkv -ErrorAction SilentlyContinue | Sort-Object LastWriteTime) }
function start-engine([string]$codec) {
    @{ output_directory = "$work\out"; auto_capture = $false; video_codec = $codec; notifications = $false; overlay_notifications = $false
       audio = @{ system = $true; microphone = $false }
       hotkeys = @{ save_replay = 'Ctrl+Shift+F13'; toggle_recording = 'Ctrl+Shift+F14'; toggle_replay = 'Ctrl+Shift+F15'; toggle_monitor = 'Ctrl+Shift+F19'
                    toggle_sidebar = 'Ctrl+Shift+F16'; screenshot = 'Ctrl+Shift+F17' } } |
        ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"
    $script:eng = Start-Process $engine -ArgumentList '--serve' -PassThru -WindowStyle Hidden -RedirectStandardError "$work\$codec.log"
    [void](wait-for { (send '--status').ok })
}
function stop-engine {
    if ($script:eng -and -not $script:eng.HasExited) {
        [void](send '--shutdown')
        if (-not $script:eng.WaitForExit(10000)) { Stop-Process -Id $script:eng.Id -Force }
    }
    [void](wait-for { -not ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:LATCH_PIPE) })
}

try {
    $game = Start-Process "$root\target\release\dx11_target.exe" 180 -PassThru
    Start-Sleep 1
    foreach ($codec in 'h264', 'hevc', 'av1') {
        start-engine $codec
        foreach ($backend in 'hook', 'wgc') {
            $before = (files).Count
            check "$codec, ${backend}: armed" (send @('--arm', "$($game.Id)", $backend)).ok
            check "$codec, ${backend}: the status names the format" (wait-for { (status).video_codec -eq $codec }) (status).video_codec
            Start-Sleep 3
            [void](send '--save'); [void](wait-for { (files).Count -eq $before + 1 -and -not (status).save_in_progress })
            [void](send '--start'); Start-Sleep 3; [void](send '--stop')
            [void](wait-for { (files).Count -eq $before + 2 -and -not (status).recording })
            [void](send '--disarm')
            $made = @(files | Select-Object -Skip $before)
            check "$codec, ${backend}: replay and recording saved" ($made.Count -eq 2) $made.Count
            foreach ($file in $made) {
                $report = python -I "$root\tools\verify-mkv.py" $file.FullName | ConvertFrom-Json
                $video = (ffprobe -v error -select_streams v -show_entries stream=codec_name,profile,pix_fmt -of csv=p=0 $file.FullName) -join ''
                check "$codec, ${backend}: $($file.Name): $video, $($report.'0:video'.packets) pictures, $($report.'0:video'.keyframes) key pictures" `
                    ($report.ok -and $video -like "$codec,*yuv420p*" -and $report.'0:video'.packets -gt 90) "$($report | ConvertTo-Json -Compress)"
            }
        }
        check "${codec}: no error" (-not (status).last_error) (status).last_error
        stop-engine
    }
} finally {
    stop-engine
    if ($game -and -not $game.HasExited) { Stop-Process -Id $game.Id -Force -ErrorAction SilentlyContinue }
    $env:APPDATA = $oldAppData; $env:LATCH_PIPE = $null
}
if ($script:fail) { "$($script:fail) FAILED"; exit 1 } else { 'ALL PASSED' }
