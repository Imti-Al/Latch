# Isolated push-channel check: initial/updated status, notifications, multiple and dropped subscribers,
# and the unchanged control CLI. Uses only its own pipe, settings, engine, subscriber processes and D3D11 target.
param([string]$Bin = 'target\debug')
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
Assert-NoLatchEngine
$oldPipe = $env:LATCH_PIPE; $oldAppdata = $env:APPDATA; $oldEventsOut = $env:LATCH_EVENTS_OUT
$env:LATCH_PIPE = '\\.\pipe\latch-test-events'
$pipes = [IO.Directory]::GetFiles('\\.\pipe\')
if ($pipes -contains $env:LATCH_PIPE -or $pipes -contains "$($env:LATCH_PIPE)-events") {
    throw 'an events-check engine is already running; it has not been touched'
}
$work = "$root\artifacts\events"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\out" | Out-Null
$env:APPDATA = "$work\appdata"
@{ output_directory = "$work\out"; auto_capture = $false; notifications = $false; overlay_notifications = $false
   audio = @{ system = $false; microphone = $false }
   hotkeys = @{ save_replay = 'Ctrl+Shift+F13'; toggle_recording = 'Ctrl+Shift+F14'; toggle_replay = 'Ctrl+Shift+F15'; toggle_monitor = 'Ctrl+Shift+F19' } } |
    ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"
Add-Type -Namespace EV -Name W -MemberDefinition @"
[DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c, string t);
[DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
"@
$engine = "$root\$Bin\latch-engine.exe"
$target = "$root\target\release\dx11_target.exe"
$fail = 0
$eng = $null; $game = $null; $subscribers = @()
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
function send([string[]]$arguments) { & $engine @arguments 2>$null | Out-String | ConvertFrom-Json }
function read-events($path) {
    if (-not (Test-Path $path)) { return @() }
    @(Get-Content $path | ForEach-Object { try { $_ | ConvertFrom-Json } catch {} })
}
function status-count($path, [bool]$capturing) {
    @(read-events $path | Where-Object { $_.event -eq 'status' -and [bool]$_.status.capturing -eq $capturing }).Count
}
function notification-count($path, $kind) {
    @(read-events $path | Where-Object { $_.event -eq 'notification' -and $_.kind -eq $kind }).Count
}
function wait-for([scriptblock]$condition, [int]$seconds = 20) {
    for ($i = 0; $i -lt $seconds * 10; $i++) {
        if (& $condition) { return $true }
        Start-Sleep -Milliseconds 100
    }
    return [bool](& $condition)
}

# Each subscriber is a separate hidden process, so killing one exercises a real abrupt disconnect.
$subscriberCode = @'
$ErrorActionPreference = 'Stop'
$name = $env:LATCH_PIPE.Substring(9) + '-events'
$pipe = New-Object IO.Pipes.NamedPipeClientStream('.', $name, [IO.Pipes.PipeDirection]::InOut)
try {
    $pipe.Connect(10000)
    $writer = New-Object IO.StreamWriter($pipe)
    $writer.AutoFlush = $true
    $writer.NewLine = "`n"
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
function start-subscriber($name) {
    $env:LATCH_EVENTS_OUT = "$work\$name.jsonl"
    Start-Process $powershell -ArgumentList '-NoProfile', '-NonInteractive', '-EncodedCommand', $encoded -WindowStyle Hidden -PassThru
}

try {
    $eng = Start-Process $engine -ArgumentList '--serve' -PassThru -WindowStyle Hidden -RedirectStandardError "$work\engine.log"
    $cli = $null
    $ready = wait-for { try { $script:cli = send @('--status'); $script:cli.ok } catch { $false } } 10
    check 'old CLI --status works on the unchanged control pipe' ($ready -and $cli.ok)

    $one = "$work\one.jsonl"; $two = "$work\two.jsonl"
    $subscribers += start-subscriber 'one'
    $initial = wait-for { (status-count $one $false) -gt 0 } 5
    $first = read-events $one | Select-Object -First 1
    check 'subscriber gets an initial v1 Status event' ($initial -and $first.event -eq 'status' -and $first.version -eq 1)

    $subscribers += start-subscriber 'two'
    $secondInitial = wait-for { (status-count $two $false) -gt 0 } 5
    check 'two subscribers coexist' $secondInitial

    # The target starts hidden, then is shown off-screen: PID arming needs a visible window, but no
    # window is presented to the user. No unrelated application is opened.
    $game = Start-Process $target -ArgumentList 120 -WindowStyle Hidden -PassThru
    $window = [IntPtr]::Zero
    for ($i = 0; $i -lt 50; $i++) {
        $window = [EV.W]::FindWindowW('LatchDx11Target', 'Latch D3D11 target')
        if ($window -ne [IntPtr]::Zero) { break }
        Start-Sleep -Milliseconds 100
    }
    $shown = [EV.W]::SetWindowPos($window, [IntPtr]::Zero, -20000, -20000, 640, 360, 0x50)
    Start-Sleep -Milliseconds 500
    $armed = send @('--arm', "$($game.Id)", 'hook')
    $oneArmed = wait-for { (status-count $one $true) -gt 0 }
    $twoArmed = wait-for { (status-count $two $true) -gt 0 }
    check 'arming pushes Status to both subscribers' ($armed.ok -and $oneArmed -and $twoArmed) $armed.error

    Start-Sleep 3
    $saving = send @('--save')
    $saved = wait-for { (notification-count $one 'replay_saved') -gt 0 } 25
    check 'a save pushes a ReplaySaved notification' ($saving.ok -and $saved) $saving.error

    $oneIdle = status-count $one $false; $twoIdle = status-count $two $false
    $disarmed = send @('--disarm')
    $oneStopped = wait-for { (status-count $one $false) -gt $oneIdle }
    $twoStopped = wait-for { (status-count $two $false) -gt $twoIdle }
    check 'disarming pushes Status to both subscribers' ($disarmed.ok -and $oneStopped -and $twoStopped) $disarmed.error

    Stop-Process -Id $subscribers[0].Id -Force -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 200
    $afterKill = $null; try { $afterKill = send @('--status') } catch {}
    $eng.Refresh()
    check 'killing a subscriber leaves the engine and old CLI healthy' (-not $eng.HasExited -and $afterKill.ok)

    $twoArmedBefore = status-count $two $true
    $rearmed = send @('--arm', "$($game.Id)", 'hook')
    $survivorUpdated = wait-for { (status-count $two $true) -gt $twoArmedBefore }
    check 'the surviving subscriber still receives after the other is killed' ($rearmed.ok -and $survivorUpdated) $rearmed.error
} finally {
    foreach ($subscriber in $subscribers) { Stop-Process -Id $subscriber.Id -Force -ErrorAction SilentlyContinue }
    if ($eng -and -not $eng.HasExited) {
        & $engine --shutdown 2>$null | Out-Null
        if (-not $eng.WaitForExit(5000)) { Stop-Process -Id $eng.Id -Force -ErrorAction SilentlyContinue }
    }
    if ($game -and -not $game.HasExited) { Stop-Process -Id $game.Id -Force -ErrorAction SilentlyContinue }
    if ($null -eq $oldPipe) { Remove-Item Env:LATCH_PIPE -ErrorAction SilentlyContinue } else { $env:LATCH_PIPE = $oldPipe }
    if ($null -eq $oldAppdata) { Remove-Item Env:APPDATA -ErrorAction SilentlyContinue } else { $env:APPDATA = $oldAppdata }
    if ($null -eq $oldEventsOut) { Remove-Item Env:LATCH_EVENTS_OUT -ErrorAction SilentlyContinue } else { $env:LATCH_EVENTS_OUT = $oldEventsOut }
}
if ($fail) { "FAILED: $fail"; exit 1 } else { 'ALL PASSED' }
