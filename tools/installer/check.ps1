# Isolated check of the installer: install, update while Latch records, failed update, uninstall. Everything goes to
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
    New-Item -ItemType Directory -Force "$work\out", $data, "$work\elsewhere", "$work\first", "$work\second" | Out-Null
    $env:APPDATA = "$work\appdata"; $env:LATCH_PIPE = $mine; $env:LATCH_TEST_NO_VK_REGISTER = '1'
    @{ output_directory = "$work\out"; auto_capture = $false; notifications = $false; overlay_notifications = $false
       audio = @{ system = $false; microphone = $false }
       hotkeys = @{ save_replay = 'Ctrl+Shift+F13'; toggle_recording = 'Ctrl+Shift+F14'; toggle_replay = 'Ctrl+Shift+F15' } } |
        ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$data\config.json"

    # An older build with a file that the real one no longer has and with other contents, and the real one.
    $new = "$work\second\stage"; New-Item -ItemType Directory $new | Out-Null
    Add-Type -AssemblyName System.IO.Compression.FileSystem, System.IO.Compression
    $stream = [Reflection.Assembly]::Load([IO.File]::ReadAllBytes($Setup)).GetManifestResourceStream('payload.zip')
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
    Remove-Item $reg -Recurse -Force -ErrorAction SilentlyContinue
    foreach ($name in $saved.Keys) { [Environment]::SetEnvironmentVariable($name, $saved[$name]) }
}
if ($fail) { "FAILED: $fail"; exit 1 } else { 'ALL PASSED' }
