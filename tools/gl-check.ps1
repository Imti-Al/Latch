# OpenGL game capture (latch-hook gl_hook.rs, WGL_NV_DX_interop2) with gl_target. Isolated: private
# control pipe (LATCH_PIPE) and settings, arms by process id, so a user's engine and windows are
# never touched. -Bin: folder with latch-engine.exe and latch_hook.dll; -Apps: folder with gl_target.exe.
# -OnlyMonitor: only the performance monitor in the game.
param([string]$Bin = 'target\release', [string]$Apps = '', [switch]$OnlyMonitor)
$ErrorActionPreference = 'Continue'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
if (-not $Apps) { $Apps = $Bin }
$env:LATCH_PIPE = '\\.\pipe\latch-test-gl'
if ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:LATCH_PIPE) { throw 'a gl-check engine is already running' }
$work = "$root\artifacts\glcheck"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\out", "$work\plain", "$work\protected\EasyAntiCheat", "$work\browser" | Out-Null
$env:APPDATA = "$work\appdata"
@{ output_directory = "$work\out"; auto_capture = $false; notifications = $false; overlay_notifications = $false; audio = @{ system = $false; microphone = $false }
   hotkeys = @{ save_replay = 'Ctrl+Shift+F13'; toggle_recording = 'Ctrl+Shift+F14'; toggle_replay = 'Ctrl+Shift+F15'; toggle_monitor = 'Ctrl+Shift+F19' } } |
    ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"
$app = "$root\$Apps\gl_target.exe"
Copy-Item $app "$work\plain\glgame.exe"; Copy-Item $app "$work\protected\acgame.exe"; Copy-Item $app "$work\browser\chrome.exe"
$fail = 0
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
$engine = "$root\$Bin\latch-engine.exe"
function arm($id, [string[]]$backend = @()) { & $engine --arm $id @backend 2>&1 | Out-String | ConvertFrom-Json }
function injected($p) { [bool]((Get-Process -Id $p.Id).Modules | Where-Object ModuleName -eq 'latch_hook.dll') }
function game($name, $flags) {
    $report = "$work\$name.report"
    $p = Start-Process "$work\plain\glgame.exe" -ArgumentList (@(120) + $flags + @('--report', $report)) -PassThru
    [pscustomobject]@{ Id = $p.Id; Process = $p; Report = $report }
}
function state-errors($g) {
    $text = (Get-Content $g.Report -ErrorAction SilentlyContinue) -join ' '
    if ($text -match 'state_errors=(\d+)') { [int]$Matches[1] } else { -1 }
}
$eng = Start-Process $engine -ArgumentList '--serve' -PassThru -WindowStyle Hidden -RedirectStandardError "$work\engine.log"; Start-Sleep 2

function save-replay {
    & $engine --save | Out-Null
    for ($i = 0; $i -lt 50 -and (& $engine --status | ConvertFrom-Json).status.save_in_progress; $i++) { Start-Sleep -Milliseconds 200 }
    Get-ChildItem "$work\out" -Recurse -Filter *.mkv | Sort-Object LastWriteTime | Select-Object -Last 1
}
# Frames, a verifying replay and the right way up. $wait lets a resize / context change happen first.
function frames-and-replay($label, $wait = 3) {
    Start-Sleep $wait
    $s = (& $engine --status | ConvertFrom-Json).status
    $file = save-replay
    $ok = $file -and (python -I "$root\tools\verify-mkv.py" $file.FullName | Out-String) -match '"ok": true'
    check "${label}: frames delivered and the replay verifies" ($s.encoded_frames -gt 60 -and $ok) "frames=$($s.encoded_frames) file=$($file.Name)"
    $o = python -I "$root\tools\gl-frame-check.py" $file.FullName | Out-String
    check "${label}: image is the right way up (top red, bottom blue, yellow bottom-left)" ($o -match '"ok": true') $o
}

if (-not $OnlyMonitor) {
# 1. wglSwapBuffers
$g = game 'wgl' @()
Start-Sleep 1
$started = Get-Date; $r = arm $g.Id; $took = ((Get-Date) - $started).TotalSeconds
check 'OpenGL app: hook chosen and armed' ($r.ok -and $r.status.capture_backend -eq 'd3d11-hook' -and $took -lt 4) "$($r.error) $($r.status.capture_backend) ${took}s"
check 'OpenGL app was injected' (injected $g.Process)
"  (OpenGL arm took $([math]::Round($took, 2)) s)"
frames-and-replay 'wglSwapBuffers'
& $engine --disarm | Out-Null; Start-Sleep 1
$r = arm $g.Id
check 're-arming the same OpenGL process works' ($r.ok -and $r.status.capture_backend -eq 'd3d11-hook') "$($r.error) $($r.status.capture_backend)"
frames-and-replay 're-armed OpenGL app' 2
& $engine --disarm | Out-Null; Start-Sleep 1
check 'the hook restored every GL binding and left no error pending' ((state-errors $g) -eq 0) "state_errors=$(state-errors $g)"
Stop-Process $g.Process -ErrorAction SilentlyContinue

# 2. gdi32 SwapBuffers
$g = game 'gdi' @('--gdi'); Start-Sleep 1
$r = arm $g.Id
check 'gdi32 SwapBuffers app: hook' ($r.ok -and $r.status.capture_backend -eq 'd3d11-hook') "$($r.error) $($r.status.capture_backend)"
frames-and-replay 'gdi32 SwapBuffers'
& $engine --disarm | Out-Null; Start-Sleep 1
check 'gdi32 SwapBuffers: GL state restored' ((state-errors $g) -eq 0) "state_errors=$(state-errors $g)"
Stop-Process $g.Process -ErrorAction SilentlyContinue

# 3. resize at 3 s, during the capture
$g = game 'resize' @('--resize'); Start-Sleep 1
$r = arm $g.Id
check 'resizing OpenGL app: hook' ($r.ok -and $r.status.capture_backend -eq 'd3d11-hook') "$($r.error) $($r.status.capture_backend)"
frames-and-replay 'resize' 5
check 'resizing app: GL state restored' ((state-errors $g) -eq 0) "state_errors=$(state-errors $g)"
& $engine --disarm | Out-Null; Start-Sleep 1
Stop-Process $g.Process -ErrorAction SilentlyContinue

# 4. context deleted and recreated at 3 s
$g = game 'context' @('--second-context'); Start-Sleep 1
$r = arm $g.Id
check 'context-recreating OpenGL app: hook' ($r.ok -and $r.status.capture_backend -eq 'd3d11-hook') "$($r.error) $($r.status.capture_backend)"
frames-and-replay 'context recreated' 5
check 'context-recreating app: GL state restored' ((state-errors $g) -eq 0) "state_errors=$(state-errors $g)"
& $engine --disarm | Out-Null; Start-Sleep 1
Stop-Process $g.Process -ErrorAction SilentlyContinue

# 5. interop unavailable: immediate WGC fallback (the hook faults with E_NOINTERFACE on its first swap)
$g = game 'nointerop' @('--no-interop'); Start-Sleep 1
$started = Get-Date; $r = arm $g.Id; $took = ((Get-Date) - $started).TotalSeconds
check 'no WGL_NV_DX_interop2: WGC well under the 5 s timeout' ($r.ok -and $r.status.capture_backend -eq 'wgc' -and $took -lt 4) "$($r.error) $($r.status.capture_backend) ${took}s"
"  (no-interop arm took $([math]::Round($took, 2)) s)"
check 'no-interop app was injected before the fast fallback' (injected $g.Process)
frames-and-replay 'WGC after the interop fallback'
& $engine --disarm | Out-Null; Start-Sleep 1
Stop-Process $g.Process -ErrorAction SilentlyContinue

# 6. unchanged exclusions
$protected = Start-Process "$work\protected\acgame.exe" -ArgumentList 90 -PassThru
$browser = Start-Process "$work\browser\chrome.exe" -ArgumentList 90 -PassThru; Start-Sleep 2
$started = Get-Date; $r = arm $protected.Id; $took = ((Get-Date) - $started).TotalSeconds
check 'OpenGL app with an anti-cheat folder: WGC at once' ($r.ok -and $r.status.capture_backend -eq 'wgc' -and $took -lt 3) "$($r.error) $($r.status.capture_backend) ${took}s"
check 'anti-cheat OpenGL app was not injected' (-not (injected $protected))
& $engine --disarm | Out-Null; Start-Sleep 1
$r = arm $protected.Id 'hook'
check 'explicit hook request on an anti-cheat OpenGL app is refused' (-not $r.ok -and $r.error -match 'anti-cheat') $r.error
$r = arm $browser.Id
check 'excluded application (chrome) with OpenGL: WGC' ($r.ok -and $r.status.capture_backend -eq 'wgc') "$($r.error) $($r.status.capture_backend)"
check 'excluded OpenGL application was not injected' (-not (injected $browser))
& $engine --disarm | Out-Null
}

# 7. the performance monitor in the game: place and colours, state of the context, FPS
function monitor($label, [string[]]$flags, [string[]]$options = @(), $capture = 'd3d11-hook', $wait = 0) {
    $name = $label -replace '\W', '-'
    $shot = "$work\$name.ppm"
    $g = game $name ($flags + @('--shot', $shot)); Start-Sleep 1
    $r = arm $g.Id
    check "monitor, ${label}: capture is $capture" ($r.status.capture_backend -eq $capture) "$($r.error) $($r.status.capture_backend)"
    Start-Sleep $wait
    $o = python -I "$root\tools\gl-monitor.py" $g.Id $shot @options 2>&1 | Out-String
    check "monitor, ${label}: pictures and frame rate" ($o -match '"ok": true') $o
    if ($options -contains '--timing') { "  $o" }
    if ($capture -ne 'wgc') {
        $o = python -I "$root\tools\gl-frame-check.py" (save-replay).FullName --clean 2>&1 | Out-String
        check "monitor, ${label}: no trace of the picture in the replay" ($o -match '"ok": true') $o
    }
    check "monitor, ${label}: state and errors as before" ((state-errors $g) -eq 0) (Get-Content $g.Report)
    & $engine --disarm | Out-Null
    check "monitor, ${label}: the app still runs" (-not $g.Process.HasExited)
    Stop-Process $g.Process -ErrorAction SilentlyContinue; Start-Sleep 1
}
monitor 'plain context' @()
monitor 'core profile' @('--gl', 'core')
monitor 'compatibility profile, resized' @('--gl', 'compat', '--resize') -wait 3
monitor 'OpenGL 2.1' @('--gl', '2.1')
monitor 'sRGB' @('--gl', 'core', '--srgb')
monitor 'MSAA, sRGB' @('--gl', 'compat', '--samples', '4', '--srgb') -capture 'wgc'
monitor 'context recreated' @('--gl', 'core', '--second-context') -wait 3
monitor 'two windows, threads' @('--gl', 'core', '--awkward') -options '--second'
monitor 'transform feedback' @('--gl', 'core', '--feedback') -options '--refused'
monitor 'subroutines' @('--gl', 'core', '--subroutines') -options '--refused'
monitor 'no error checks' @('--gl', 'core', '--no-error', '--plain') -options '--refused'
monitor 'no error checks, compatibility' @('--gl', 'compat', '--no-error', '--plain') -options '--refused'
monitor 'names of its own' @('--gl', 'compat', '--own-names', '--plain')
monitor 'swap copies, redrawn now and then' @('--gl', 'compat', '--still')
monitor 'timing' @('--plain') -options '--timing'

& $engine --shutdown | Out-Null
Stop-Process $protected, $browser -ErrorAction SilentlyContinue
"engine log:"; Get-Content "$work\engine.log" | Select-String 'capture|hook' | ForEach-Object { "  $_" }
if ($fail) { "FAILED: $fail"; exit 1 } else { 'ALL PASSED' }
