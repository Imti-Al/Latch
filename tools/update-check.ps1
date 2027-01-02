# Isolated check of an update from inside the app: installs an older build in a scratch folder, offers it a newer one
# from a local server, and presses Download and Install in the app. Private pipe, settings, folders and registry key.
#   powershell -NoProfile -File tools\update-check.ps1 -Old <Latch-Setup of an older version> -New <Latch-Setup of a newer one>
# Needs Python for the server. The controls are driven through UI Automation.
param([Parameter(Mandatory)][string]$Old, [Parameter(Mandatory)][string]$New)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
. "$root\tools\env.ps1"
Assert-NoLatchEngine
$Old = (Resolve-Path $Old).Path; $New = (Resolve-Path $New).Path
$before = [IO.Path]::GetFileNameWithoutExtension($Old) -replace '^Latch-Setup-'
$after = [IO.Path]::GetFileNameWithoutExtension($New) -replace '^Latch-Setup-'
$work = "$root\artifacts\update"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
$dir = "$work\Latch"; $regroot = 'Software\LatchUpdateCheck'; $port = 18734
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\local", "$work\www", "$work\links" | Out-Null
$saved = @{}; foreach ($name in 'LATCH_PIPE', 'APPDATA', 'LOCALAPPDATA', 'LATCH_UPDATE_URL', 'LATCH_TEST_NO_VK_REGISTER') { $saved[$name] = [Environment]::GetEnvironmentVariable($name) }
$env:LATCH_PIPE = '\\.\pipe\latch-test-update'; $env:APPDATA = "$work\appdata"; $env:LOCALAPPDATA = "$work\local"
$env:LATCH_UPDATE_URL = "http://127.0.0.1:$port/releases.json"; $env:LATCH_TEST_NO_VK_REGISTER = '1'
@{ output_directory = "$work\out"; auto_capture = $false; notifications = $false; overlay_notifications = $false; bitrate_mbps = 47
   hotkeys = @{ save_replay = 'Ctrl+Alt+Shift+F13'; toggle_recording = 'Ctrl+Alt+Shift+F14'; toggle_replay = 'Ctrl+Alt+Shift+F15'; toggle_monitor = 'Ctrl+Alt+Shift+F19'; toggle_sidebar = 'Ctrl+Alt+Shift+F16'; screenshot = 'Ctrl+Alt+Shift+F17' } } |
    ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"

Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
$script:fail = 0; $server = $null
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
function wait-for([scriptblock]$condition, [int]$seconds = 20) {
    for ($i = 0; $i -lt $seconds * 5; $i++) { if (& $condition) { return $true }; Start-Sleep -Milliseconds 200 }
    return [bool](& $condition)
}
function running([string]$name) { @(Get-Process $name -ErrorAction SilentlyContinue | Where-Object { try { $_.Path -like "$dir\*" } catch { $false } }) }
function elements {
    $app = @(running 'latch')[0]
    if (-not $app -or $app.MainWindowHandle -eq [IntPtr]::Zero) { return @() }
    try { @([Windows.Automation.AutomationElement]::FromHandle($app.MainWindowHandle).FindAll([Windows.Automation.TreeScope]::Descendants, [Windows.Automation.Condition]::TrueCondition) | ForEach-Object { $_ }) } catch { @() }
}
function has([string]$text) { @(elements | Where-Object { try { $_.Current.Name -like "*$text*" } catch { $false } }).Count -gt 0 }
# The last one: a question is over the page.
function press([string]$name) {
    $button = @(elements | Where-Object { try { $_.Current.Name -eq $name -and $_.Current.ControlType -ne [Windows.Automation.ControlType]::Text } catch { $false } })[-1]
    if (-not $button) { throw "no control '$name'" }
    $button.GetCurrentPattern([Windows.Automation.InvokePattern]::Pattern).Invoke()
}
function offer([string]$hash) {
    $file = "Latch-Setup-$after.exe"
    ConvertTo-Json -Depth 5 -InputObject @(@{ tag_name = "v$after"; html_url = "http://127.0.0.1:$port/page"; draft = $false; prerelease = $true
        assets = @(@{ name = $file; size = (Get-Item "$work\www\$file").Length; browser_download_url = "http://127.0.0.1:$port/$file"; digest = "sha256:$hash" }) }) |
        Set-Content -Encoding ascii "$work\www\releases.json"
}

try {
    # The app starts Setup with its own arguments only. This stand-in adds those that keep the test out of the real
    # registry and Start menu.
    @"
using System.Diagnostics;
static class Program {
    static int Main(string[] given) {
        string all = "";
        foreach (string one in given) all += "\"" + one + "\" ";
        System.IO.File.WriteAllText(@"$work\arguments.txt", all);
        all += @"/REGROOT=$regroot ""/SHORTCUTS=$work\links"" ""/LOG=$work\update.log""";
        ProcessStartInfo start = new ProcessStartInfo(@"$New", all);
        start.UseShellExecute = false;
        using (Process setup = Process.Start(start)) { setup.WaitForExit(); return setup.ExitCode; }
    }
}
"@ | Set-Content -Encoding ascii "$work\standin.cs"
    & "$env:windir\Microsoft.NET\Framework64\v4.0.30319\csc.exe" /nologo /target:winexe "/out:$work\www\Latch-Setup-$after.exe" "$work\standin.cs"
    if ($LASTEXITCODE -ne 0) { throw 'the stand-in was not built' }
    $server = Start-Process python -ArgumentList '-I', '-m', 'http.server', $port, '--bind', '127.0.0.1', '--directory', "`"$work\www`"" -WindowStyle Hidden -PassThru -RedirectStandardError "$work\server.log" -RedirectStandardOutput "$work\server.out"

    $install = Start-Process $Old -ArgumentList '/S', "`"/D=$dir`"", "/REGROOT=$regroot", "`"/SHORTCUTS=$work\links`"", "`"/LOG=$work\install.log`"" -Wait -PassThru
    check "version $before is installed" ($install.ExitCode -eq 0 -and (Get-Content "$dir\installed.txt" -TotalCount 1) -like "*version=$before")

    offer ('0' * 64)
    Start-Process "$dir\latch.exe" -WorkingDirectory $work
    check 'the app offers the newer version by itself' (wait-for { has 'Update available' })
    check 'the engine runs' (wait-for { (running 'latch-engine').Count -eq 1 })
    press 'Update available'
    check 'the page names both versions' (wait-for { (has "Latch $before") -and (has "Version $after is available") })
    press 'Download'
    check 'an installer with another hash is refused' (wait-for { has 'does not match' })
    check 'and deleted' (-not (Test-Path "$work\local\Latch\updates\*.exe"))
    check 'nothing was started' (-not (Test-Path "$work\arguments.txt"))

    # The app keeps the release it has found, so it has to look again.
    running 'latch' | ForEach-Object { [void]$_.CloseMainWindow() }
    [void](wait-for { (running 'latch').Count -eq 0 })
    offer (Get-FileHash "$work\www\Latch-Setup-$after.exe" -Algorithm SHA256).Hash.ToLowerInvariant()
    Start-Process "$dir\latch.exe" -WorkingDirectory $work
    [void](wait-for { has 'Update available' })
    press 'Update available'
    [void](wait-for { has 'is available' })
    press 'Download'
    check 'the installer is downloaded and checked' (wait-for { has 'is ready to install' })
    $app = (running 'latch')[0].Id; $engine = (running 'latch-engine')[0].Id
    press 'Install'
    check 'the app asks first' (wait-for { has 'Install the update now?' })
    Start-Sleep -Seconds 3
    check 'the question stays' (has 'Install the update now?')
    press 'Install'
    check "version $after is installed" (wait-for { (Test-Path "$dir\installed.txt") -and (Get-Content "$dir\installed.txt" -TotalCount 1) -like "*version=$after" } 90)
    check 'the app is open again' (wait-for { (running 'latch').Count -eq 1 -and (running 'latch')[0].Id -ne $app } 30)
    check 'the engine runs again' (wait-for { (running 'latch-engine').Count -eq 1 -and (running 'latch-engine')[0].Id -ne $engine } 30)
    check 'Setup got only the update switch and the folder' ((Get-Content "$work\arguments.txt" -Raw).Trim() -eq "`"/UPDATE`" `"/D=$dir`"") (Get-Content "$work\arguments.txt" -Raw)
    check 'the settings are kept' ((Get-Content "$work\appdata\Latch\config.json" -Raw | ConvertFrom-Json).bitrate_mbps -eq 47)
    check 'nothing is offered any more' ((wait-for { has 'Library' }) -and -not (wait-for { has 'Update available' } 4))
    check 'the downloaded installer is deleted at a later start' $(
        running 'latch' | ForEach-Object { [void]$_.CloseMainWindow() }; [void](wait-for { (running 'latch').Count -eq 0 })
        Start-Process "$dir\latch.exe" -WorkingDirectory $work; wait-for { -not (Test-Path "$work\local\Latch\updates\*.exe") })
} catch { $script:fail++; "FAIL  $_" }
finally {
    running 'latch' | ForEach-Object { [void]$_.CloseMainWindow() }
    if (Test-Path "$dir\latch-engine.exe") { $ErrorActionPreference = 'Continue'; & "$dir\latch-engine.exe" --shutdown 2>$null | Out-Null }
    [void](wait-for { -not (Get-Process | Where-Object { try { $_.Path -like "$dir\*" } catch { $false } }) } 10)
    Get-Process | Where-Object { try { $_.Path -like "$work\*" } catch { $false } } | Stop-Process -Force -ErrorAction SilentlyContinue
    if ($server) { Stop-Process -Id $server.Id -Force -ErrorAction SilentlyContinue }
    Remove-Item "HKCU:\$regroot" -Recurse -Force -ErrorAction SilentlyContinue
    foreach ($name in $saved.Keys) { [Environment]::SetEnvironmentVariable($name, $saved[$name]) }
}
if ($script:fail) { "FAILED: $script:fail"; exit 1 } else { 'ALL PASSED' }
