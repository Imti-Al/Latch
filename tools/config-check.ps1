# Isolated config IPC check: GetConfig/SetConfig persistence and validation, live notification flags,
# live hotkey replacement, restart_required, status push and compatibility with existing v1 commands.
param([string]$Bin = 'target\debug')
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
Assert-NoLatchEngine
$oldPipe = $env:LATCH_PIPE; $oldAppdata = $env:APPDATA; $oldEventsOut = $env:LATCH_EVENTS_OUT
$oldNoVkRegister = $env:LATCH_TEST_NO_VK_REGISTER
$env:LATCH_PIPE = '\\.\pipe\latch-test-config'
$env:LATCH_TEST_NO_VK_REGISTER = '1'
$pipes = [IO.Directory]::GetFiles('\\.\pipe\')
if ($pipes -contains $env:LATCH_PIPE -or $pipes -contains "$($env:LATCH_PIPE)-events") {
    throw 'a config-check engine is already running; it has not been touched'
}
$work = "$root\artifacts\config"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\out" | Out-Null
$env:APPDATA = "$work\appdata"
@{
    output_directory = "$work\out"; auto_capture = $false; recording_includes_replay = $false
    notifications = $false; overlay_notifications = $false; overlay_sidebar = $false; vulkan_layer = $false
    bitrate_mbps = 20; capture_target = @{ mode = 'any_game' }
    replay = @{ mode = 'ram'; duration_seconds = 120; memory_bytes = 1073741824 }
    audio = @{ system = $false; microphone = $false; system_device = $null; microphone_device = $null }
    hotkeys = @{ save_replay = 'Ctrl+Shift+F13'; toggle_recording = 'Ctrl+Shift+F14'
                 toggle_replay = 'Ctrl+Shift+F15'; toggle_monitor = 'Ctrl+Shift+F19'; toggle_sidebar = 'Ctrl+Shift+F16' }
} | ConvertTo-Json -Depth 8 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"

Add-Type -Namespace CFG -Name W -MemberDefinition @"
[DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c, string t);
[DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr h);
[DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
"@
$engine = "$root\$Bin\latch-engine.exe"
$fail = 0; $eng = $null; $subscribers = @(); $nextId = 100
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
function wait-for([scriptblock]$condition, [int]$seconds = 10) {
    for ($i = 0; $i -lt $seconds * 10; $i++) {
        if (& $condition) { return $true }
        Start-Sleep -Milliseconds 100
    }
    return [bool](& $condition)
}
function rpc([object]$command) {
    $name = $env:LATCH_PIPE.Substring(9)
    $pipe = New-Object IO.Pipes.NamedPipeClientStream('.', $name, [IO.Pipes.PipeDirection]::InOut)
    try {
        $pipe.Connect(10000)
        $id = $script:nextId; $script:nextId++
        $json = @{ version = 1; id = $id; command = $command } | ConvertTo-Json -Depth 20 -Compress
        $writer = New-Object IO.StreamWriter($pipe, (New-Object Text.UTF8Encoding($false)))
        $writer.AutoFlush = $true; $writer.NewLine = "`n"; $writer.WriteLine($json)
        $reader = New-Object IO.StreamReader($pipe)
        return ($reader.ReadLine() | ConvertFrom-Json)
    } finally {
        $pipe.Dispose()
    }
}
function current-config { (rpc 'get_config').config }
function set-config($config) { rpc (@{ set_config = @{ config = $config } }) }
function copy-object($value) { $value | ConvertTo-Json -Depth 20 -Compress | ConvertFrom-Json }
function json($value) { $value | ConvertTo-Json -Depth 20 -Compress }
function read-events {
    $path = "$work\events.jsonl"
    if (-not (Test-Path $path)) { return @() }
    @(Get-Content $path | ForEach-Object { try { $_ | ConvertFrom-Json } catch {} })
}
function notification-count($kind) { @(read-events | Where-Object { $_.event -eq 'notification' -and $_.kind -eq $kind }).Count }
function foreground-status-count { @(read-events | Where-Object { $_.event -eq 'status' -and $_.status.capture_target.mode -eq 'foreground' }).Count }
function overlay-visible {
    $window = [CFG.W]::FindWindowW('LatchOverlay', 'Latch overlay')
    $window -ne [IntPtr]::Zero -and [CFG.W]::IsWindowVisible($window)
}
function press-hotkey([byte]$vk) {
    [CFG.W]::keybd_event(0x11, 0, 0, [UIntPtr]::Zero); [CFG.W]::keybd_event(0x10, 0, 0, [UIntPtr]::Zero)
    [CFG.W]::keybd_event($vk, 0, 0, [UIntPtr]::Zero); [CFG.W]::keybd_event($vk, 0, 2, [UIntPtr]::Zero)
    [CFG.W]::keybd_event(0x10, 0, 2, [UIntPtr]::Zero); [CFG.W]::keybd_event(0x11, 0, 2, [UIntPtr]::Zero)
}

$subscriberCode = @'
$ErrorActionPreference = 'Stop'
$name = $env:LATCH_PIPE.Substring(9) + '-events'
$pipe = New-Object IO.Pipes.NamedPipeClientStream('.', $name, [IO.Pipes.PipeDirection]::InOut)
try {
    $pipe.Connect(10000)
    $writer = New-Object IO.StreamWriter($pipe)
    $writer.AutoFlush = $true; $writer.NewLine = "`n"
    $writer.WriteLine('{"version":1,"topics":["status","notifications"]}')
    $reader = New-Object IO.StreamReader($pipe)
    while (($line = $reader.ReadLine()) -ne $null) {
        [IO.File]::AppendAllText($env:LATCH_EVENTS_OUT, $line + "`n")
    }
} finally {
    $pipe.Dispose()
}
'@
$encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($subscriberCode))
$powershell = (Get-Process -Id $PID).Path

try {
    $eng = Start-Process $engine -ArgumentList '--serve' -PassThru -WindowStyle Hidden -RedirectStandardError "$work\engine.log"
    $legacy = $null
    $ready = wait-for { try { $script:legacy = rpc 'query_status'; $script:legacy.ok } catch { $false } }
    check 'existing v1 QueryStatus client works unchanged' ($ready -and $legacy.ok -and $legacy.version -eq 1 -and $null -ne $legacy.status)

    $env:LATCH_EVENTS_OUT = "$work\events.jsonl"
    $subscribers += Start-Process $powershell -ArgumentList '-NoProfile', '-NonInteractive', '-EncodedCommand', $encoded -WindowStyle Hidden -PassThru
    check 'status subscriber connects' (wait-for { @(read-events | Where-Object { $_.event -eq 'status' }).Count -gt 0 } 5)

    $first = rpc 'get_config'
    $second = rpc 'get_config'
    check 'GetConfig round-trip returns the current config' ($first.ok -and $second.ok -and (json $first.config) -eq (json $second.config) -and $first.config.bitrate_mbps -eq 20)

    $next = copy-object $first.config
    $next.bitrate_mbps = 37
    $next.replay.duration_seconds = 135
    $next.replay.memory_bytes = 536870912
    $next.recording_includes_replay = $true
    $next.output_directory = "$work\out2"
    $next.capture_target = @{ mode = 'foreground' }
    $next.hotkeys.save_replay = 'Ctrl+Shift+F17'
    $set = set-config $next
    $disk = Get-Content "$work\appdata\Latch\config.json" -Raw | ConvertFrom-Json
    $roundTrip = rpc 'get_config'
    check 'valid SetConfig succeeds without restart' ($set.ok -and @($set.restart_required).Count -eq 0) $set.error
    check 'valid SetConfig saved file matches response config' ((json $disk) -eq (json $set.config))
    check 'GetConfig returns the valid saved config' ((json $roundTrip.config) -eq (json $set.config) -and $roundTrip.config.replay.memory_bytes -eq 536870912)
    check 'config change with status change pushes Status' (wait-for { (foreground-status-count) -gt 0 } 5)

    $beforeBad = (Get-FileHash "$work\appdata\Latch\config.json").Hash
    $invalid = copy-object $roundTrip.config; $invalid.bitrate_mbps = 0
    $badBitrate = set-config $invalid
    check 'bitrate 0 is rejected clearly' (-not $badBitrate.ok -and $badBitrate.error -like '*bitrate_mbps*')
    check 'invalid bitrate leaves saved file unchanged' ((Get-FileHash "$work\appdata\Latch\config.json").Hash -eq $beforeBad)
    $invalid = copy-object $roundTrip.config; $invalid.hotkeys.save_replay = 'Ctrl+Esc'
    $badHotkey = set-config $invalid
    check 'bad hotkey is rejected clearly' (-not $badHotkey.ok -and $badHotkey.error -like '*unsupported hotkey*')
    check 'invalid hotkey leaves saved file and engine config unchanged' ((Get-FileHash "$work\appdata\Latch\config.json").Hash -eq $beforeBad -and (current-config).hotkeys.save_replay -eq 'Ctrl+Shift+F17')

    $errors = notification-count 'error'
    press-hotkey 0x80 # F17: newly registered Save Replay; no session means a visible error event.
    check 'new hotkey is registered live' (wait-for { (notification-count 'error') -gt $errors } 5)
    $errors = notification-count 'error'
    press-hotkey 0x7C # F13: previous binding must now be gone.
    Start-Sleep -Milliseconds 700
    check 'old hotkey is unregistered live' ((notification-count 'error') -eq $errors)

    $live = copy-object (current-config); $live.notifications = $true; $live.overlay_notifications = $true
    $liveReply = set-config $live
    [void](rpc 'save_replay')
    check 'notification and overlay flags enable the overlay live' ($liveReply.ok -and (wait-for { overlay-visible } 5))
    check 'test overlay notification hides' (wait-for { -not (overlay-visible) } 6)

    $live = copy-object (current-config); $live.notifications = $true; $live.overlay_notifications = $false
    $liveReply = set-config $live
    [void](rpc 'save_replay')
    Start-Sleep -Milliseconds 600
    check 'overlay flag change routes later notifications to tray live' ($liveReply.ok -and -not (overlay-visible))

    $live = copy-object (current-config); $live.notifications = $false; $live.overlay_notifications = $true
    $liveReply = set-config $live
    [void](rpc 'save_replay')
    Start-Sleep -Milliseconds 600
    check 'master notification flag silences the overlay live' ($liveReply.ok -and -not (overlay-visible))

    $clash = copy-object (current-config); $clash.hotkeys.toggle_replay = $clash.hotkeys.toggle_recording
    $clashReply = set-config $clash
    check 'unregistrable hotkey (duplicate combination) is reported as restart-required' ($clashReply.ok -and @($clashReply.restart_required) -contains 'hotkeys')
    $fixed = copy-object (current-config); $fixed.hotkeys.toggle_replay = 'Ctrl+Shift+F15'
    $fixedReply = set-config $fixed
    check 'a clean hotkey set registers live again with no restart note' ($fixedReply.ok -and @($fixedReply.restart_required).Count -eq 0)

    $restart = copy-object (current-config); $restart.vulkan_layer = $true
    $restartReply = set-config $restart
    check 'vulkan_layer change is reported as restart-required' ($restartReply.ok -and @($restartReply.restart_required) -contains 'vulkan_layer')

    $legacyTarget = rpc (@{ set_capture_target = @{ target = @{ mode = 'any_game' } } })
    check 'existing v1 SetCaptureTarget remains compatible' ($legacyTarget.ok -and $legacyTarget.status.capture_target.mode -eq 'any_game')
} finally {
    foreach ($subscriber in $subscribers) { Stop-Process -Id $subscriber.Id -Force -ErrorAction SilentlyContinue }
    if ($eng -and -not $eng.HasExited) {
        & $engine --shutdown 2>$null | Out-Null
        if (-not $eng.WaitForExit(5000)) { Stop-Process -Id $eng.Id -Force -ErrorAction SilentlyContinue }
    }
    if ($null -eq $oldPipe) { Remove-Item Env:LATCH_PIPE -ErrorAction SilentlyContinue } else { $env:LATCH_PIPE = $oldPipe }
    if ($null -eq $oldAppdata) { Remove-Item Env:APPDATA -ErrorAction SilentlyContinue } else { $env:APPDATA = $oldAppdata }
    if ($null -eq $oldEventsOut) { Remove-Item Env:LATCH_EVENTS_OUT -ErrorAction SilentlyContinue } else { $env:LATCH_EVENTS_OUT = $oldEventsOut }
    if ($null -eq $oldNoVkRegister) { Remove-Item Env:LATCH_TEST_NO_VK_REGISTER -ErrorAction SilentlyContinue } else { $env:LATCH_TEST_NO_VK_REGISTER = $oldNoVkRegister }
}
if ($fail) { "FAILED: $fail"; exit 1 } else { 'ALL PASSED' }
