# Isolated check of the audio device list and live levels (Topic::Meters): only while subscribed, with and
# without a capture, at the requested rate. Listens to the default output only (never the microphone) and
# plays nothing, so levels may be zero; that they follow real sound is checked by hand.
param([string]$Bin = 'target\debug')
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
Assert-NoLatchEngine
$oldPipe = $env:LATCH_PIPE; $oldAppdata = $env:APPDATA; $oldNoVkRegister = $env:LATCH_TEST_NO_VK_REGISTER
$env:LATCH_PIPE = '\\.\pipe\latch-test-meters'
$env:LATCH_TEST_NO_VK_REGISTER = '1'
if ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:LATCH_PIPE) { throw 'a meters-check engine is already running' }
$work = "$root\artifacts\meters"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\out" | Out-Null
$env:APPDATA = "$work\appdata"
@{ output_directory = "$work\out"; auto_capture = $false; notifications = $false; overlay_notifications = $false
   audio = @{ system = $true; microphone = $false }
   hotkeys = @{ save_replay = 'Ctrl+Alt+Shift+F13'; toggle_recording = 'Ctrl+Alt+Shift+F14'
                toggle_replay = 'Ctrl+Alt+Shift+F15'; toggle_monitor = 'Ctrl+Alt+Shift+F19'; toggle_sidebar = 'Ctrl+Alt+Shift+F16' } } |
    ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"
Add-Type -Namespace MT -Name W -MemberDefinition @"
[DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c, string t);
[DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
"@
$engine = "$root\$Bin\latch-engine.exe"
$fail = 0; $eng = $null; $game = $null
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
function send([string[]]$arguments) { & $engine @arguments 2>$null | Out-String | ConvertFrom-Json }
function wait-for([scriptblock]$condition, [int]$seconds = 10) {
    for ($i = 0; $i -lt $seconds * 10; $i++) { if (& $condition) { return $true }; Start-Sleep -Milliseconds 100 }
    return [bool](& $condition)
}
function rpc([string]$command) {
    $pipe = New-Object IO.Pipes.NamedPipeClientStream('.', $env:LATCH_PIPE.Substring(9), [IO.Pipes.PipeDirection]::InOut)
    try {
        $pipe.Connect(5000)
        $writer = New-Object IO.StreamWriter($pipe); $writer.AutoFlush = $true; $writer.NewLine = "`n"
        $writer.WriteLine("{`"version`":1,`"id`":900,`"command`":$command}")
        (New-Object IO.StreamReader($pipe)).ReadLine() | ConvertFrom-Json
    } finally { $pipe.Dispose() }
}
# Reads events for some seconds, then disconnects.
function listen([string]$subscribe, [double]$seconds) {
    $pipe = New-Object IO.Pipes.NamedPipeClientStream('.', ($env:LATCH_PIPE.Substring(9) + '-events'), [IO.Pipes.PipeDirection]::InOut, [IO.Pipes.PipeOptions]::Asynchronous)
    $events = @()
    try {
        $pipe.Connect(5000)
        $writer = New-Object IO.StreamWriter($pipe); $writer.AutoFlush = $true; $writer.NewLine = "`n"
        $writer.WriteLine($subscribe)
        $reader = New-Object IO.StreamReader($pipe); $clock = [Diagnostics.Stopwatch]::StartNew()
        while ($clock.Elapsed.TotalSeconds -lt $seconds) {
            $line = $reader.ReadLineAsync()
            if (-not $line.Wait([int][math]::Max(1, ($seconds - $clock.Elapsed.TotalSeconds) * 1000))) { break }
            $events += $line.Result | ConvertFrom-Json
        }
    } finally { $pipe.Dispose() }
    $events
}
function level-state { "$(Get-Content "$work\engine.log" | Where-Object { $_ -like 'audio levels *' } | Select-Object -Last 1)".Split(' ')[-1] }
$meters = '{"version":1,"topics":["meters"],"meter_hz":10}'
function with-system($events) { @($events | Where-Object { $_.event -eq 'meters' -and @($_.levels | Where-Object source -eq 'system').Count -eq 1 }) }

try {
    $eng = Start-Process $engine -ArgumentList '--serve' -PassThru -WindowStyle Hidden -RedirectStandardError "$work\engine.log" -RedirectStandardOutput "$work\engine.out"
    check 'engine starts' (wait-for { (send '--status').ok })

    $reply = rpc '"list_audio_devices"'
    $listed = @($reply.audio_devices | ForEach-Object { $_.name } | Sort-Object)
    $expected = @(& $engine --audio-devices 2>$null | Where-Object { $_ -match '^(input|output)' } | ForEach-Object { $_.Substring(9) } | Sort-Object)
    check 'the device list matches the CLI' ($reply.ok -and $listed.Count -gt 0 -and ($listed -join '|') -eq ($expected -join '|')) "$($listed.Count) vs $($expected.Count)"
    check 'at most one default per direction' (@($reply.audio_devices | Where-Object { $_.default -and $_.input }).Count -le 1 -and @($reply.audio_devices | Where-Object { $_.default -and -not $_.input }).Count -le 1)

    $status = listen '{"version":1,"topics":["status"]}' 1
    check 'other subscribers get no levels and start no level work' (@($status | Where-Object event -eq 'meters').Count -eq 0 -and -not (level-state))

    $events = @(listen $meters 3)
    $system = @(with-system $events)
    check 'levels arrive without a capture' ($system.Count -ge 10) "$($system.Count) of $($events.Count)"
    check 'levels keep the requested rate' ($events.Count -ge 20 -and $events.Count -le 33) "$($events.Count) in 3 s at 10 Hz"
    check 'peaks are between 0 and 1.5' (@($system | ForEach-Object { $_.levels[0].peak } | Where-Object { $_ -lt 0 -or $_ -gt 1.5 }).Count -eq 0)
    check 'a switched-off source is left out' (@($events | Where-Object { @($_.levels | Where-Object source -eq 'microphone').Count }).Count -eq 0)
    check 'level work stops when nobody listens' (wait-for { (level-state) -eq 'off' } 3)

    $game = Start-Process "$root\target\release\dx11_target.exe" -ArgumentList 60 -WindowStyle Hidden -PassThru
    $window = [IntPtr]::Zero
    [void](wait-for { $script:window = [MT.W]::FindWindowW('LatchDx11Target', [NullString]::Value); $script:window -ne [IntPtr]::Zero })
    [void][MT.W]::SetWindowPos($script:window, [IntPtr]::Zero, -20000, -20000, 640, 360, 0x50)
    Start-Sleep -Milliseconds 500
    $armed = send @('--arm', "$($game.Id)", 'hook')
    check 'test app is captured' $armed.ok $armed.error
    $system = @(with-system (listen $meters 2))
    check 'levels arrive from the running capture' ($system.Count -ge 15) "$($system.Count)"
    check 'disarm works' (send '--disarm').ok
    check 'levels arrive again after the capture' (@(with-system (listen $meters 2)).Count -ge 8)

    $config = (rpc '"get_config"').config
    $config.audio.system_device = 'latch-test-no-such-device'
    $changed = rpc ('{"set_config":{"config":' + ($config | ConvertTo-Json -Depth 6 -Compress) + '}}')
    check 'an unavailable device is accepted as a setting' $changed.ok $changed.error
    # Otherwise the first event can still carry the device being closed.
    [void](wait-for { (level-state) -eq 'off' } 3)
    $events = @(listen $meters 2)
    check 'an unavailable device is left out and levels go on' ($events.Count -ge 12 -and @(with-system $events).Count -eq 0) "$($events.Count) events; with system at: $((0..($events.Count - 1) | Where-Object { @(with-system @($events[$_])).Count }) -join ',')"
    check 'engine is still healthy' (send '--status').ok
} finally {
    if ($eng -and -not $eng.HasExited) { [void](send '--shutdown'); if (-not $eng.WaitForExit(10000)) { Stop-Process -Id $eng.Id -Force } }
    if ($game -and -not $game.HasExited) { Stop-Process -Id $game.Id -Force }
    if ($null -eq $oldPipe) { Remove-Item Env:LATCH_PIPE -ErrorAction SilentlyContinue } else { $env:LATCH_PIPE = $oldPipe }
    $env:APPDATA = $oldAppdata
    if ($null -eq $oldNoVkRegister) { Remove-Item Env:LATCH_TEST_NO_VK_REGISTER -ErrorAction SilentlyContinue } else { $env:LATCH_TEST_NO_VK_REGISTER = $oldNoVkRegister }
}
if ($fail) { "FAILED: $fail"; exit 1 } else { 'ALL PASSED' }
