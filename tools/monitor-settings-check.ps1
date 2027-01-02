# Isolated check of the settings of the performance monitor, the status indicators and the game hook in games with
# anti-cheat: the app's pages and the sidebar's Monitor view, up to the stored settings. Private pipe, settings and output
# folder. It never presses "Allow..." for FPS in games without the hook: that changes a group of Windows.
# The app and then the sidebar are in the foreground for a few seconds each.
param([string]$Bin = 'target\debug')
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
Assert-NoLatchEngine
$oldPipe = $env:LATCH_PIPE; $oldAppdata = $env:APPDATA; $oldNoVkRegister = $env:LATCH_TEST_NO_VK_REGISTER
$env:LATCH_PIPE = '\\.\pipe\latch-test-monitor-settings'
$env:LATCH_TEST_NO_VK_REGISTER = '1'
if ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:LATCH_PIPE) { throw 'a monitor-settings-check engine is already running' }
$work = "$root\artifacts\monitor-settings"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$work\out" | Out-Null
$env:APPDATA = "$work\appdata"
@{ output_directory = "$work\out"; auto_capture = $false; notifications = $false; overlay_notifications = $false
   audio = @{ system = $false; microphone = $false }
   game_profiles = @(@{ exe = 'Ironvale.exe'; hook_despite_anti_cheat = $true })
   hotkeys = @{ save_replay = 'Ctrl+Alt+Shift+F13'; toggle_recording = 'Ctrl+Alt+Shift+F14'
                toggle_replay = 'Ctrl+Alt+Shift+F15'; toggle_sidebar = 'Ctrl+Alt+Shift+F16'; toggle_monitor = 'Ctrl+Alt+Shift+F17' } } |
    ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"

Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes, System.Windows.Forms
Add-Type -Namespace MS -Name W -MemberDefinition '[DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int w, int height, uint flags);'
$engine = "$root\$Bin\latch-engine.exe"
$script:fail = 0; $eng = $null; $script:ui = $null; $started = @()
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
# An engine that is still starting answers with an error on stderr, which must not end the script.
function send([string[]]$arguments) { $ErrorActionPreference = 'Continue'; & $engine @arguments 2>$null | Out-String | ConvertFrom-Json }
function wait-for([scriptblock]$condition, [int]$seconds = 10) {
    for ($i = 0; $i -lt $seconds * 5; $i++) { if (& $condition) { return $true }; Start-Sleep -Milliseconds 200 }
    return [bool](& $condition)
}
# Of the program that was opened last.
function elements {
    if ($script:ui.HasExited) { return @() }
    try {
        $mine = New-Object Windows.Automation.PropertyCondition([Windows.Automation.AutomationElement]::ProcessIdProperty, $script:ui.Id)
        $window = [Windows.Automation.AutomationElement]::RootElement.FindFirst([Windows.Automation.TreeScope]::Children, $mine)
        @($window.FindAll([Windows.Automation.TreeScope]::Descendants, [Windows.Automation.Condition]::TrueCondition) | ForEach-Object { $_ })
    } catch { @() }
}
function named([string]$name) { @(elements | Where-Object { try { $_.Current.Name -eq $name -and $_.Current.ControlType -ne [Windows.Automation.ControlType]::Text } catch { $false } }) }
function has([string]$text) { @(elements | Where-Object { try { $_.Current.Name -like "*$text*" } catch { $false } }).Count -gt 0 }
function enabled([string]$name) { $found = named $name; $found.Count -gt 0 -and $found[0].Current.IsEnabled }
function press([string]$name) {
    $script:pattern = $null
    $ready = wait-for {
        $found = named $name
        if (-not $found.Count -or -not $found[0].Current.IsEnabled) { return $false }
        $found[0].TryGetCurrentPattern([Windows.Automation.InvokePattern]::Pattern, [ref]$script:pattern) -or
            $found[0].TryGetCurrentPattern([Windows.Automation.TogglePattern]::Pattern, [ref]$script:pattern)
    }
    if (-not $ready) { throw "control '$name' is not available" }
    if ($script:pattern -is [Windows.Automation.TogglePattern]) { $script:pattern.Toggle() } else { $script:pattern.Invoke() }
}
function slide([string]$name, [double]$value) {
    if (-not (wait-for { enabled $name })) { throw "slider '$name' is not available" }
    (named $name)[0].GetCurrentPattern([Windows.Automation.RangeValuePattern]::Pattern).SetValue($value)
}
function config {
    $pipe = New-Object IO.Pipes.NamedPipeClientStream('.', $env:LATCH_PIPE.Substring(9), [IO.Pipes.PipeDirection]::InOut)
    try {
        $pipe.Connect(5000)
        $writer = New-Object IO.StreamWriter($pipe); $writer.AutoFlush = $true; $writer.NewLine = "`n"
        $writer.WriteLine('{"version":1,"id":901,"command":"get_config"}')
        ((New-Object IO.StreamReader($pipe)).ReadLine() | ConvertFrom-Json).config
    } finally { $pipe.Dispose() }
}
function open([string]$program, [string[]]$arguments) {
    $options = @{ FilePath = "$root\$Bin\$program"; PassThru = $true }
    if ($arguments) { $options.ArgumentList = $arguments }
    $script:ui = Start-Process @options
}

try {
    $eng = Start-Process $engine -ArgumentList '--serve' -PassThru -WindowStyle Hidden -RedirectStandardError "$work\engine.log"
    if (-not (wait-for { try { (send '--status').ok } catch { $false } })) { throw 'the isolated engine did not start' }

    open 'latch.exe'; $started += $script:ui
    # Controls scrolled out of view are not reachable: a window that is tall enough, without the focus.
    if (-not (wait-for { $script:ui.Refresh(); $script:ui.MainWindowHandle -ne [IntPtr]::Zero })) { throw 'the app did not open' }
    [void][MS.W]::SetWindowPos($script:ui.MainWindowHandle, [IntPtr]::Zero, 0, 0, 1700, 2600, 0x414)
    press 'Settings'; press 'Performance monitor'
    press 'Show: Bar'; press 'Detail: Full details'; press 'Graph'
    press 'Position of the monitor: Bottom right'; press 'Position of the status indicators: Top right'
    slide 'Text size' 16; slide 'Contrast' 70; slide 'Background opacity' 30
    press 'Recording'; press 'Instant replay'; press 'Microphone'
    press 'Visible to other capture apps'; press 'Draw it inside the game'
    $stored = {
        $c = config; $m = $c.monitor; $s = $c.status_indicators
        "$($m.view) $($m.detail) $($m.graph) $($m.position) $($m.text_size) $($m.contrast) $($m.background) $($m.visible_to_capture) $($m.draw_in_game) | $($s.recording) $($s.replay) $($s.microphone) $($s.position)"
    }
    $expected = 'bar full False bottom_right 16 70 30 True False | True True True top_right'
    check 'every setting of the page is stored' (wait-for { (& $stored) -eq $expected }) (& $stored)
    check 'FPS without the hook waits for the approval' ((send '--status').status.fps_access -ne 'not_allowed' -or -not (enabled 'Show FPS in these games'))
    press 'Reset Performance monitor to defaults'
    [void](wait-for { has 'Reset Performance monitor to defaults?' }); press 'Reset'
    check 'a reset brings back the defaults and keeps the shortcut' (wait-for { (& $stored) -eq 'off usage True top_left 13 100 80 False True | False False False top_left' -and (config).hotkeys.toggle_monitor -eq 'Ctrl+Alt+Shift+F17' }) (& $stored)

    press 'Capture'
    check 'the anti-cheat setting is hidden at first' ((wait-for { (named 'Show advanced settings').Count -eq 1 }) -and (named 'Allow the game hook in games with anti-cheat').Count -eq 0)
    press 'Show advanced settings'; press 'Allow the game hook in games with anti-cheat'
    [void](wait-for { has "Latch can't prevent a ban or undo it." }); press 'Cancel'
    check 'Cancel leaves it off' ((wait-for { (named 'Allow it').Count -eq 0 }) -and -not (config).allow_hook_with_anti_cheat)
    press 'Allow the game hook in games with anti-cheat'; press 'Allow it'
    check 'it is stored and turns no game on' (wait-for { $c = config; $c.allow_hook_with_anti_cheat -and -not $c.game_profiles[0].hook_despite_anti_cheat })
    press 'Games'; press 'Change Ironvale'
    check 'a game without known anti-cheat cannot use it' ((wait-for { has 'No anti-cheat was found in this game so far.' }) -and -not (enabled 'Use the game hook despite anti-cheat'))
    press 'Capture'; press 'Show advanced settings'; press 'Allow the game hook in games with anti-cheat'
    check 'it can be switched off without a question' (wait-for { -not (config).allow_hook_with_anti_cheat })
    Stop-Process -Id $script:ui.Id -Force; $script:ui.WaitForExit()

    $screen = [Windows.Forms.Screen]::PrimaryScreen.Bounds
    open 'latch-overlay.exe' @('--sidebar', $screen.Left, $screen.Top, $screen.Right, $screen.Bottom); $started += $script:ui
    press 'Monitor: Off'
    press 'Show: Panel'; press 'Graph'; press 'Position: Top right'; press 'Visible to other capture apps'
    # Two sliders at once: the second must not take back the first.
    slide 'Text size' 11; slide 'Text size' 18; slide 'Contrast' 55; slide 'Background opacity' 25
    $expected = 'panel usage False top_right 18 55 25 True True | False False False top_left'
    check 'the sidebar stores its settings at once' (wait-for { (& $stored) -eq $expected }) (& $stored)
    press 'Back'
    check 'the main view names the current view' (wait-for { (named 'Monitor: Panel').Count -eq 1 -and (named 'Settings').Count -eq 1 })
} finally {
    foreach ($process in $started) { if (-not $process.HasExited) { Stop-Process -Id $process.Id -Force } }
    if ($eng -and -not $eng.HasExited) { [void](send '--shutdown'); if (-not $eng.WaitForExit(10000)) { Stop-Process -Id $eng.Id -Force } }
    if ($null -eq $oldPipe) { Remove-Item Env:LATCH_PIPE -ErrorAction SilentlyContinue } else { $env:LATCH_PIPE = $oldPipe }
    $env:APPDATA = $oldAppdata
    if ($null -eq $oldNoVkRegister) { Remove-Item Env:LATCH_TEST_NO_VK_REGISTER -ErrorAction SilentlyContinue } else { $env:LATCH_TEST_NO_VK_REGISTER = $oldNoVkRegister }
}
if ($fail) { "FAILED: $fail"; exit 1 } else { 'ALL PASSED' }
