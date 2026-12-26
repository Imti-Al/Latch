# Isolated check of the installer: install, update while Latch records, failed update, update from within Latch,
# uninstall. The app opens for a moment. Everything goes to
# artifacts\installer-test, a private pipe and APPDATA, and HKCU\Software\LatchInstallerTest, which is removed again.
#   powershell -NoProfile -File tools\installer\check.ps1 -Setup artifacts\installer\Latch-Setup-<version>.exe
param([Parameter(Mandatory)][string]$Setup)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot); Set-Location $root
. "$root\tools\env.ps1"
$Setup = (Resolve-Path $Setup).Path
$work = "$root\artifacts\installer-test"
if (Test-Path $work) { Remove-Item $work -Recurse -Force }
$dir = "$work\Programs\Latch"; $links = "$work\links"; $data = "$work\appdata\Latch"; $log = "$work\setup.log"
$rootKey = 'Software\LatchInstallerTest'; $reg = "HKCU:\$rootKey"
$run = "$reg\Software\Microsoft\Windows\CurrentVersion\Run"
$approved = "$reg\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run"
$layers = "$reg\Software\Khronos\Vulkan\ImplicitLayers"
$entry = "$reg\Software\Microsoft\Windows\CurrentVersion\Uninstall\Latch"
if (Test-Path $reg) { throw "$reg exists already" }
$saved = @{}; foreach ($name in 'LATCH_PIPE', 'APPDATA', 'LATCH_TEST_NO_VK_REGISTER') { $saved[$name] = [Environment]::GetEnvironmentVariable($name) }
$mine = '\\.\pipe\latch-test-installer'; $other = '\\.\pipe\latch-test-installer-other'
$fail = 0; $started = @()
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
function setup-run([string]$exe, [string[]]$extra) {
    $arguments = @('/S', "/D=$dir", "/REGROOT=$rootKey", "/SHORTCUTS=$links", "/LOG=$log") + @($extra | Where-Object { $_ })
    $process = Start-Process $exe -ArgumentList $arguments -PassThru -WindowStyle Hidden
    $null = $process.Handle   # keeps the exit code
    if (-not $process.WaitForExit(180000)) { throw "$exe did not finish" }
    $process.ExitCode
}
# Empty if the installed files are exactly those of a stage folder.
function differences($stage) {
    $want = Get-ChildItem $stage -Recurse -File | ForEach-Object { "$($_.FullName.Substring($stage.Length)) $((Get-FileHash $_.FullName).Hash)" }
    $have = Get-ChildItem $dir -Recurse -File -Force | ForEach-Object { "$($_.FullName.Substring($dir.Length)) $((Get-FileHash $_.FullName).Hash)" }
    (Compare-Object @($want) @($have) | ForEach-Object { "$($_.SideIndicator)$($_.InputObject)" }) -join '; '
}
function start-engine($exe, $pipe) {
    $env:LATCH_PIPE = $pipe
    $engine = Start-Process $exe -ArgumentList '--serve' -PassThru -WindowStyle Hidden -RedirectStandardError "$work\$($pipe.Substring(9)).log"
    $null = $engine.Handle; $script:started += $engine
    for ($i = 0; $i -lt 100 -and -not ([IO.Directory]::GetFiles('\\.\pipe\') -contains $pipe); $i++) { Start-Sleep -Milliseconds 100 }
    $env:LATCH_PIPE = $mine
    $engine
}
# The programs of the install folder that run, by name.
function inside([string]$name) { @(Get-Process $name -ErrorAction SilentlyContinue | Where-Object { $_.Path -like "$dir\*" }) }
function wait-for([scriptblock]$condition, [int]$seconds = 15) {
    for ($i = 0; $i -lt $seconds * 5 -and -not (& $condition); $i++) { Start-Sleep -Milliseconds 200 }
    [bool](& $condition)
}
function app-window { @(inside 'latch' | Where-Object { $_.MainWindowHandle -ne [IntPtr]::Zero })[0] }
# Moves the window of the app off the screen as soon as it shows; false if there is none.
function hide-app {
    if (-not (wait-for { app-window })) { return $false }
    [IT.W]::SetWindowPos((app-window).MainWindowHandle, [IntPtr]::Zero, -20000, -20000, 0, 0, 0x15) | Out-Null
    $true
}
function start-app {
    Start-Process "$dir\latch.exe" -WorkingDirectory $work
    hide-app | Out-Null
}
function engine-answers { [bool](& "$dir\latch-engine.exe" --status 2>$null | Out-String | Select-String '"ok":\s*true') }
function close-latch {
    foreach ($app in inside 'latch') { $app.CloseMainWindow() | Out-Null; $app.WaitForExit(10000) | Out-Null }
    if (inside 'latch-engine') { & "$dir\latch-engine.exe" --shutdown 2>$null | Out-Null }
    if (-not (wait-for { -not (inside 'latch*') })) { throw 'Latch did not close' }
}
function write-config([bool]$startEngine) {
    @{ output_directory = "$work\out"; auto_capture = $false; notifications = $false; overlay_notifications = $false
       start_engine_with_app = $startEngine; check_for_updates = $false
       audio = @{ system = $false; microphone = $false }
       hotkeys = @{ save_replay = 'Ctrl+Shift+F13'; toggle_recording = 'Ctrl+Shift+F14'; toggle_replay = 'Ctrl+Shift+F15' } } |
        ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$data\config.json"
}
function start-target {
    $game = Start-Process "$root\target\release\dx11_target.exe" -ArgumentList 180 -WindowStyle Hidden -PassThru
    $script:started += $game
    for ($i = 0; $i -lt 50; $i++) {
        $window = [IT.W]::FindWindowW('LatchDx11Target', 'Latch D3D11 target')
        if ($window -ne [IntPtr]::Zero) { break }
        Start-Sleep -Milliseconds 100
    }
    [IT.W]::SetWindowPos($window, [IntPtr]::Zero, -20000, -20000, 640, 360, 0x50) | Out-Null
    Start-Sleep -Milliseconds 500
    $game
}
function holds-hook($process) { @((Get-Process -Id $process.Id).Modules | Where-Object { $_.ModuleName -eq 'latch_hook.dll' }).Count -gt 0 }
Add-Type -Namespace IT -Name W -MemberDefinition @"
[DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c, string t);
[DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
"@
try {
    New-Item -ItemType Directory -Force "$work\out", $data, "$work\elsewhere", "$work\first", "$work\second", "$work\third" | Out-Null
    $env:APPDATA = "$work\appdata"; $env:LATCH_PIPE = $mine; $env:LATCH_TEST_NO_VK_REGISTER = '1'
    write-config $true

    # An older build with a file that the real one no longer has and with other contents, and the real one.
    $new = "$work\second\stage"; New-Item -ItemType Directory $new | Out-Null
    Add-Type -AssemblyName System.IO.Compression.FileSystem, System.IO.Compression
    $assembly = [Reflection.Assembly]::Load([IO.File]::ReadAllBytes($Setup))
    $stream = $assembly.GetManifestResourceStream('payload.zip')
    [IO.Compression.ZipFileExtensions]::ExtractToDirectory((New-Object IO.Compression.ZipArchive $stream), $new)
    $version = (Get-Content "$new\installed.txt" -TotalCount 1) -replace '^.*version='
    New-Item -ItemType Directory "$work\programs-old" | Out-Null
    Copy-Item "$new\*.exe", "$new\*.dll", "$new\*.json" "$work\programs-old"
    foreach ($name in 'latch.exe', 'latch-engine.exe', 'latch_hook.dll', 'latch_vk_layer.dll') {
        $file = [IO.File]::Open("$work\programs-old\$name", 'Append'); $file.Write([byte[]](1..16), 0, 16); $file.Dispose()
    }
    'old' | Set-Content "$work\programs-old\dropped.dll"
    & "$root\tools\installer.ps1" -Version '2020.1.1-old' -From "$work\programs-old" -OutDir "$work\first" -Guide "$PSCommandPath" | Out-Null
    $old = "$work\first\stage"; $oldSetup = "$work\first\Latch-Setup-2020.1.1-old.exe"
    & "$root\tools\installer.ps1" -Version '0.0.1-alpha.1' -From "$work\programs-old" -OutDir "$work\third" -Guide "$PSCommandPath" | Out-Null

    'ORDER OF VERSIONS'
    $older = $assembly.GetType('Versions').GetMethod('Older')
    $order = '2026.12.26-64b122c', '0.1.0-alpha', '0.1.0-alpha.2', '0.1.0-alpha.10', '0.1.0-alpha.beta', '0.1.0-beta.1', '0.1.0', '0.1.1', '0.2.0', '0.10.0', '1.0.0'
    $wrong = for ($i = 0; $i -lt $order.Count; $i++) {
        for ($j = 0; $j -lt $order.Count; $j++) {
            if ($older.Invoke($null, @($order[$i], $order[$j])) -ne ($i -lt $j)) { "$($order[$i]) and $($order[$j])" }
        }
    }
    check 'pre-releases, releases and old test builds' (-not $wrong) ($wrong -join '; ')
    $wrong = foreach ($pair in @('0.1.0-alpha.1', '2026.12.26-64b122c-modified'), @('2026.12.25-0abcdef', '2026.12.26-64b122c'),
        @('0.1.0-alpha.1', '0.1.0-alpha.1-modified'), @('0.1.0-alpha.2', '0.1.0-alpha.1-modified'), @('0.1.0', 'unknown'), @('unknown', '0.1.0')) {
        if ($older.Invoke($null, $pair)) { $pair -join ' over ' }
    }
    check 'test builds, modified and unknown versions can be replaced' (-not $wrong) ($wrong -join '; ')

    'FRESH INSTALL'
    check 'installs' ((setup-run $oldSetup '/DESKTOP') -eq 0)
    check 'every file equals the staged one, nothing else' (-not (differences $old)) (differences $old)
    $value = Get-ItemProperty $entry
    check 'uninstall entry' ($value.DisplayVersion -eq '2020.1.1-old' -and $value.InstallLocation -eq $dir)
    check 'shortcuts' ((Test-Path "$links\Programs\Latch\Latch.lnk") -and (Test-Path "$links\Programs\Latch\Latch quick guide.lnk") -and (Test-Path "$links\Desktop\Latch.lnk"))

    'FAILED UPDATE (every kind of step)'
    foreach ($at in 1, 9, 20, 21) {
        $code = setup-run $Setup "/FAILAT=$at"
        $kept = (Get-ItemProperty $entry).DisplayVersion -eq '2020.1.1-old'
        $hit = (Get-Content $log -Raw) -match "Simulated failure at step $at\."
        if ($hit) { check "failure at step $at leaves the old version complete" ($code -eq 1 -and $kept -and -not (differences $old)) (differences $old) }
        else { "note  there is no step $at"; setup-run $oldSetup | Out-Null }
    }

    'UPDATE FROM WITHIN LATCH'
    write-config $false
    $inside = start-engine "$dir\latch-engine.exe" $mine
    start-app
    $app = app-window
    $code = setup-run $Setup '/UPDATE', '/FAILAT=9'
    check 'a failed update leaves the old version complete' ($code -eq 1 -and $app.HasExited -and $inside.HasExited -and -not (differences $old)) (differences $old)
    check 'and opens it again, engine and app' ((hide-app) -and (engine-answers) -and (inside 'latch').Count -eq 1)
    $before = @(inside 'latch-engine').Id
    $code = setup-run $Setup '/UPDATE'
    check 'updates from a build named by date' ($code -eq 0 -and (Get-ItemProperty $entry).DisplayVersion -eq $version -and -not (differences $new)) (differences $new)
    check 'opens the app and the engine that ran' ((hide-app) -and (engine-answers) -and @(inside 'latch-engine').Id -ne $before)
    $running = @(inside 'latch*').Id
    $code = setup-run "$work\third\Latch-Setup-0.0.1-alpha.1.exe" '/UPDATE'
    Start-Sleep 2
    check 'does not go back to an older version' ($code -eq 0 -and -not (differences $new) -and (Get-Content $log -Raw) -match 'not updated: 0\.0\.1-alpha\.1 is older') (differences $new)
    check 'and leaves the running one alone' (-not (Compare-Object $running @(inside 'latch*').Id))
    close-latch
    $code = setup-run "$work\third\Latch-Setup-0.0.1-alpha.1.exe" '/UPDATE'
    check 'a refused update opens the app' ($code -eq 0 -and (hide-app) -and -not (differences $new))
    $code = setup-run $Setup '/UPDATE'
    Start-Sleep 3
    check 'an engine that did not run stays off' ($code -eq 0 -and (hide-app) -and -not (inside 'latch-engine'))
    close-latch
    write-config $true
    $inside = start-engine "$dir\latch-engine.exe" $mine
    start-app
    $code = setup-run $Setup '/UPDATE'
    $shown = hide-app
    Start-Sleep 3
    $engineLog = [IO.File]::Open("$data\engine.log", 'Open', 'Read', 'ReadWrite'); $reader = New-Object IO.StreamReader $engineLog
    $text = $reader.ReadToEnd(); $reader.Dispose()
    check 'one engine if the app may start it too' ($code -eq 0 -and $shown -and (inside 'latch-engine').Count -eq 1 -and (engine-answers) -and $text -match 'recordings go to') $text
    close-latch

    'UPDATE WHILE THE APP SAVES A FILE'
    # In place of the app, one that does not close.
    Remove-Item "$dir\latch.exe"
    Add-Type -OutputType WindowsApplication -OutputAssembly "$dir\latch.exe" -ReferencedAssemblies System.Windows.Forms, System.Drawing -TypeDefinition @"
using System.Drawing; using System.Threading; using System.Windows.Forms;
class Busy : Form {
    static void Main() {
        bool first;
        using (new Mutex(true, "LatchInstallerTestBusy", out first)) if (first) Application.Run(new Busy());
    }
    Busy() {
        StartPosition = FormStartPosition.Manual; Location = new Point(-20000, -20000); ShowInTaskbar = false;
        FormClosing += delegate(object sender, FormClosingEventArgs e) { e.Cancel = true; };
    }
}
"@
    $inside = start-engine "$dir\latch-engine.exe" $mine
    $busy = Start-Process "$dir\latch.exe" -PassThru; $script:started += $busy
    Start-Sleep 2
    $state = differences $new
    $code = setup-run $Setup '/UPDATE'
    check 'cancels, with the app, the engine and the files as they were' ($code -eq 1 -and -not $busy.HasExited -and -not $inside.HasExited -and (differences $new) -eq $state -and (Get-Content $log -Raw) -match 'OperationCanceled')
    Stop-Process -Id $busy.Id -Force; $busy.WaitForExit()
    close-latch
    check 'an older version can be installed by hand' ((setup-run $oldSetup) -eq 0 -and -not (differences $old)) (differences $old)

    'UPDATE WHILE RECORDING, HOOK LOADED IN A GAME, ANOTHER ENGINE RUNNING'
    Copy-Item "$new\*" "$work\elsewhere" -Recurse
    $outside = start-engine "$work\elsewhere\latch-engine.exe" $other
    $inside = start-engine "$dir\latch-engine.exe" $mine
    $game = start-target
    $armed = & "$dir\latch-engine.exe" --arm $game.Id hook | Out-String | ConvertFrom-Json
    $recording = & "$dir\latch-engine.exe" --start clean | Out-String | ConvertFrom-Json
    Start-Sleep 4
    check 'the engine records and the hook is loaded in the target' ($armed.ok -and $recording.ok -and (holds-hook $game)) "$($armed.error) $($recording.error)"
    $code = setup-run $Setup
    check 'updates' ($code -eq 0)
    check 'the engine exited cleanly' ($inside.HasExited -and $inside.ExitCode -eq 0 -and (Get-Content $log -Raw) -match 'engine exited cleanly')
    $video = Get-ChildItem "$work\out" -Recurse -Filter *.mkv | Select-Object -First 1
    $seconds = if ($video) { [double](ffprobe -v error -show_entries format=duration -of csv=p=0 $video.FullName) } else { 0 }
    check 'the recording is complete' ($seconds -gt 2) "$seconds s"
    check 'the other engine still runs' (-not $outside.HasExited)
    check 'the target still runs with the old hook' (-not $game.HasExited -and (holds-hook $game))
    $held = @(Get-ChildItem $dir -Force -Directory -Filter '.old-*' | Get-ChildItem -Recurse -File).Name -join ','
    check 'only the loaded hook is left, aside' ($held -eq 'latch_hook.dll') $held
    Stop-Process -Id $game.Id -Force; $game.WaitForExit()
    check 'version in the uninstall entry' ((Get-ItemProperty $entry).DisplayVersion -eq $version)
    check 'installing again removes the rest' ((setup-run $Setup) -eq 0 -and -not (differences $new)) (differences $new)
    check 'the dropped file is gone' (-not (Test-Path "$dir\dropped.dll"))
    check 'the desktop shortcut and the settings are kept' ((Test-Path "$links\Desktop\Latch.lnk") -and (Test-Path "$data\config.json"))

    'ENGINE OF THE FOLDER NOT REACHABLE, PIPE OWNED BY ANOTHER'
    $inside = start-engine "$dir\latch-engine.exe" $mine
    $env:LATCH_PIPE = $other
    $code = setup-run $Setup
    $env:LATCH_PIPE = $mine
    check 'ends its own engine only' ($code -eq 0 -and $inside.HasExited -and -not $outside.HasExited)

    'UNINSTALL, KEEPING SETTINGS'
    New-Item -Force $run, $approved, $layers | Out-Null
    Set-ItemProperty $run Latch "`"$dir\latch-engine.exe`" --background"; Set-ItemProperty $run Other 'x'
    Set-ItemProperty $approved Latch ([byte[]](2, 0))
    New-ItemProperty $layers "$dir\latch_vk_layer.json" -Value 0 -PropertyType DWord | Out-Null
    New-ItemProperty $layers "$work\elsewhere\latch_vk_layer.json" -Value 0 -PropertyType DWord | Out-Null
    'mine' | Set-Content "$dir\notes.txt"
    $inside = start-engine "$dir\latch-engine.exe" $mine
    check 'uninstalls from the installed uninstaller' ((setup-run "$dir\latch-uninstall.exe") -eq 0)
    check 'closed the engine' ($inside.HasExited -and $inside.ExitCode -eq 0)
    check 'a file that is not Latch''s is kept, the rest is gone' ((Get-ChildItem $dir -Recurse -Force).Name -eq 'notes.txt')
    check 'autostart entry removed, others kept' (-not (Get-ItemProperty $run).Latch -and (Get-ItemProperty $run).Other -and -not (Get-ItemProperty $approved).Latch)
    check 'only its own Vulkan layer removed' ((Get-Item $layers).Property -eq "$work\elsewhere\latch_vk_layer.json")
    check 'uninstall entry and shortcuts removed' (-not (Test-Path $entry) -and -not (Get-ChildItem $links -Recurse -File) -and -not (Test-Path "$links\Programs\Latch"))
    check 'settings and recordings kept' ((Test-Path "$data\config.json") -and (Test-Path $video.FullName))
    Remove-Item "$dir\notes.txt"
    for ($i = 0; $i -lt 100 -and (Get-ChildItem "$work\Programs" -Filter 'Latch.removed-*'); $i++) { Start-Sleep -Milliseconds 100 }
    check 'the uninstaller itself is deleted soon after' (-not (Get-ChildItem "$work\Programs" -Filter 'Latch.removed-*'))

    'UNINSTALL WITH THE HOOK LOADED, DELETING SETTINGS'
    check 'failed first install leaves nothing' ((setup-run $Setup '/FAILAT=5') -eq 1 -and -not (Get-ChildItem "$work\Programs" -Recurse -Force -File) -and -not (Test-Path $entry))
    check 'installs again' ((setup-run $Setup) -eq 0 -and -not (differences $new))
    Set-ItemProperty $run Latch "`"$work\elsewhere\latch-engine.exe`" --background"
    New-Item -ItemType Directory "$data\Videos" | Out-Null; 'clip' | Set-Content "$data\Videos\clip.mkv"
    $inside = start-engine "$dir\latch-engine.exe" $mine
    $game = start-target
    & "$dir\latch-engine.exe" --arm $game.Id hook | Out-Null
    check 'hook loaded' (holds-hook $game)
    check 'uninstalls' ((setup-run "$dir\latch-uninstall.exe" '/DELETESETTINGS') -eq 0)
    check 'the folder is gone' (-not (Test-Path $dir))
    check 'settings deleted, a recording beside them kept' (-not (Test-Path "$data\config.json") -and (Test-Path "$data\Videos\clip.mkv"))
    check 'autostart of another copy kept' ((Get-ItemProperty $run).Latch -like "*elsewhere*")
    check 'cleanup at the next sign-in is registered' ((Get-ItemProperty "$reg\Software\Microsoft\Windows\CurrentVersion\RunOnce").LatchCleanup -like '*rd /s /q*Latch.removed-*')
    Stop-Process -Id $game.Id -Force; $game.WaitForExit()
    for ($i = 0; $i -lt 100 -and (Get-ChildItem "$work\Programs" -Filter 'Latch.removed-*'); $i++) { Start-Sleep -Milliseconds 100 }
    check 'the loaded hook is deleted after the game closes' (-not (Get-ChildItem "$work\Programs" -Filter 'Latch.removed-*'))
    check 'the other engine was never touched' (-not $outside.HasExited)
} finally {
    if ($outside -and -not $outside.HasExited) {
        $env:LATCH_PIPE = $other; & "$work\elsewhere\latch-engine.exe" --shutdown 2>$null | Out-Null; $outside.WaitForExit(5000) | Out-Null
    }
    foreach ($process in $started) { if (-not $process.HasExited) { Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue } }
    # Also what Setup started.
    Get-Process 'latch*' -ErrorAction SilentlyContinue | Where-Object { $_.Path -like "$work\*" } | Stop-Process -Force -ErrorAction SilentlyContinue
    Remove-Item $reg -Recurse -Force -ErrorAction SilentlyContinue
    foreach ($name in $saved.Keys) { [Environment]::SetEnvironmentVariable($name, $saved[$name]) }
}
if ($fail) { "FAILED: $fail"; exit 1 } else { 'ALL PASSED' }
