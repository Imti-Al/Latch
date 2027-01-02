# Isolated check of the Latch app (latch.exe): library, delete to the Recycle Bin, files in use, settings,
# single instance, engine independence and offline mode. Private pipe, settings and output folder; it
# never presses Show in folder (also in the export panel) / Open folder / Open in default app, so no other application is opened. The
# player and trimming are tested with their own clip (a very quiet tone on the default output). Controls are
# driven through UI Automation; the player's keys and one drag are posted to its window (no global
# mouse or key input). Its own test files leave the Recycle Bin again.
param([string]$Bin = 'target\debug')
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
Assert-NoLatchEngine
$oldPipe = $env:LATCH_PIPE; $oldAppdata = $env:APPDATA; $oldNoVkRegister = $env:LATCH_TEST_NO_VK_REGISTER
$env:LATCH_PIPE = '\\.\pipe\latch-test-app'
$env:LATCH_TEST_NO_VK_REGISTER = '1'
if ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:LATCH_PIPE) { throw 'an app-check engine is already running' }
$work = "$root\artifacts\app"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
$out = "$work\out"
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$out\alpha", "$out\beta" | Out-Null
$env:APPDATA = "$work\appdata"
@{ output_directory = $out; auto_capture = $false; notifications = $false; overlay_notifications = $false
   audio = @{ system = $true; microphone = $false }
   hotkeys = @{ save_replay = 'Ctrl+Alt+Shift+F13'; toggle_recording = 'Ctrl+Alt+Shift+F14'
                toggle_replay = 'Ctrl+Alt+Shift+F15'; toggle_monitor = 'Ctrl+Alt+Shift+F19'; toggle_sidebar = 'Ctrl+Alt+Shift+F16' } } |
    ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"
$doomed = "$out\alpha\alpha_2026-01-02_03-04-05_Replay.mkv"
$kept = "$out\alpha\alpha_2026-01-03_03-04-05.mkv"
[IO.File]::WriteAllBytes($doomed, (New-Object byte[] 2048))
[IO.File]::WriteAllBytes($kept, (New-Object byte[] 2048))
[IO.File]::WriteAllBytes("$out\beta\beta_2026-01-01_03-04-05.mkv", (New-Object byte[] 2048))

Add-Type -AssemblyName System.Drawing, UIAutomationClient, UIAutomationTypes
Add-Type -Namespace AP -Name W -MemberDefinition @"
[DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr value);
[DllImport("user32.dll")] public static extern bool GetWindowRect(IntPtr h, out RECT r);
[DllImport("user32.dll")] public static extern bool PrintWindow(IntPtr h, IntPtr dc, uint flags);
[DllImport("user32.dll")] public static extern bool ShowWindow(IntPtr h, int cmd);
[DllImport("user32.dll")] public static extern bool IsIconic(IntPtr h);
[DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
[DllImport("user32.dll")] public static extern uint MapVirtualKeyW(uint code, uint type);
[DllImport("user32.dll", CharSet=CharSet.Unicode)] public static extern IntPtr FindWindowW(string c, string t);
[DllImport("user32.dll")] public static extern bool SetWindowPos(IntPtr h, IntPtr after, int x, int y, int cx, int cy, uint flags);
[DllImport("user32.dll")] public static extern bool ScreenToClient(IntPtr h, ref POINT p);
public struct RECT { public int L,T,R,B; }
public struct POINT { public int X,Y; }
"@
$oldThreadDpi = [AP.W]::SetThreadDpiAwarenessContext([IntPtr](-4))
$engine = "$root\$Bin\latch-engine.exe"; $exe = "$root\$Bin\latch.exe"
$target = "$root\target\release\dx11_target.exe"
$engineLog = "$work\appdata\Latch\engine.log"   # only an engine started by the app writes it
$script:fail = 0; $eng = $null; $app = $null; $game = $null
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
# An engine that is still starting answers with an error on stderr, which must not end the script.
function send([string[]]$arguments) { $ErrorActionPreference = 'Continue'; & $engine @arguments 2>$null | Out-String | ConvertFrom-Json }
function wait-for([scriptblock]$condition, [int]$seconds = 10) {
    for ($i = 0; $i -lt $seconds * 5; $i++) { if (& $condition) { return $true }; Start-Sleep -Milliseconds 200 }
    return [bool](& $condition)
}
function start-engine {
    $process = Start-Process $engine -ArgumentList '--serve' -WindowStyle Hidden -PassThru -RedirectStandardError "$work\engine.err" -RedirectStandardOutput "$work\engine.out"
    [void](wait-for { (send '--status').ok })
    $process
}
function elements {
    $script:app.Refresh()
    if ($script:app.HasExited -or $script:app.MainWindowHandle -eq [IntPtr]::Zero) { return @() }
    try {
        $window = [Windows.Automation.AutomationElement]::FromHandle($script:app.MainWindowHandle)
        @($window.FindAll([Windows.Automation.TreeScope]::Descendants, [Windows.Automation.Condition]::TrueCondition) | ForEach-Object { $_ })
    } catch { @() }
}
function named([string]$name) { @(elements | Where-Object { try { $_.Current.Name -eq $name -and $_.Current.ControlType -ne [Windows.Automation.ControlType]::Text } catch { $false } }) }
function has([string]$text) { @(elements | Where-Object { try { $_.Current.Name -like "*$text*" } catch { $false } }).Count -gt 0 }
function press([string]$name, [int]$index = 0) {
    $script:pattern = $null
    # The row of a list can be replaced between finding and pressing it.
    $ready = wait-for {
        $found = named $name
        if ($found.Count -le $index -or -not $found[$index].Current.IsEnabled) { return $false }
        $found[$index].TryGetCurrentPattern([Windows.Automation.InvokePattern]::Pattern, [ref]$script:pattern) -or
            $found[$index].TryGetCurrentPattern([Windows.Automation.TogglePattern]::Pattern, [ref]$script:pattern)
    }
    if (-not $ready) { throw "control '$name' is not available" }
    if ($script:pattern -is [Windows.Automation.InvokePattern]) { $script:pattern.Invoke() } else { $script:pattern.Toggle() }
}
function key([int]$vk) {
    $scan = [int64][AP.W]::MapVirtualKeyW($vk, 0) -shl 16
    [void][AP.W]::PostMessageW($app.MainWindowHandle, 0x100, [IntPtr]$vk, [IntPtr]($scan -bor 1))
    [void][AP.W]::PostMessageW($app.MainWindowHandle, 0x101, [IntPtr]$vk, [IntPtr]($scan -bor 0xC0000001L))
}
# With the Tab key. Slint takes SetFocus for a click, which these controls do not accept: it only clears the focus.
function focus([string]$name) {
    [void](wait-for { (named $name).Count -gt 0 })
    (named $name)[0].SetFocus(); Start-Sleep -Milliseconds 100
    $stops = @(elements | Where-Object { $_.Current.IsEnabled -and $_.Current.IsKeyboardFocusable -and $_.Current.ControlType -ne [Windows.Automation.ControlType]::Window } | ForEach-Object { $_.Current.Name })
    foreach ($step in 0..([array]::IndexOf($stops, $name))) { key 0x09 }
    Start-Sleep -Milliseconds 200
}
# A right click in the middle of a control, inside the window only.
function context([string]$name) {
    [void](wait-for { (named $name).Count -gt 0 })
    $area = (named $name)[0].Current.BoundingRectangle
    $point = New-Object AP.W+POINT; $point.X = $area.X + $area.Width / 2; $point.Y = $area.Y + $area.Height / 2
    [void][AP.W]::ScreenToClient($app.MainWindowHandle, [ref]$point)
    foreach ($step in @(0x200, 0), @(0x204, 2), @(0x205, 0)) {
        [void][AP.W]::PostMessageW($app.MainWindowHandle, $step[0], [IntPtr]$step[1], [IntPtr](($point.Y -shl 16) -bor $point.X))
        Start-Sleep -Milliseconds 100
    }
}
# Drags from the middle of a control by some pixels, inside the window only.
function drag([string]$name, [int]$by) {
    $area = (named $name)[0].Current.BoundingRectangle
    $point = New-Object AP.W+POINT; $point.X = $area.X + $area.Width / 2; $point.Y = $area.Y + $area.Height / 2
    [void][AP.W]::ScreenToClient($app.MainWindowHandle, [ref]$point)
    $steps = @(@(0x200, 0, 0), @(0x201, 1, 0), @(0x200, 1, 0.5), @(0x200, 1, 1), @(0x202, 0, 1))
    foreach ($step in $steps) {
        $x = [int]($point.X + $by * $step[2])
        [void][AP.W]::PostMessageW($app.MainWindowHandle, $step[0], [IntPtr]$step[1], [IntPtr](($point.Y -shl 16) -bor $x))
        Start-Sleep -Milliseconds 100
    }
}
function fill([string]$name, [string]$value) {
    [void](wait-for { $found = named $name; $found.Count -gt 0 -and $found[0].Current.IsEnabled })
    (named $name)[0].GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern).SetValue($value)
}
function shot([string]$name) {
    Start-Sleep -Milliseconds 400
    $r = New-Object AP.W+RECT; [void][AP.W]::GetWindowRect($app.MainWindowHandle, [ref]$r)
    $bitmap = New-Object Drawing.Bitmap(($r.R - $r.L), ($r.B - $r.T)); $graphics = [Drawing.Graphics]::FromImage($bitmap)
    $dc = $graphics.GetHdc(); [void][AP.W]::PrintWindow($app.MainWindowHandle, $dc, 2); $graphics.ReleaseHdc($dc)
    $bitmap.Save("$work\$name.png"); $graphics.Dispose(); $bitmap.Dispose()
}
# The colour near the lower right corner of a picture taken by `shot`.
function corner([string]$name) {
    $bitmap = New-Object Drawing.Bitmap("$work\$name.png")
    $pixel = $bitmap.GetPixel($bitmap.Width - 30, $bitmap.Height - 30); $bitmap.Dispose()
    "$($pixel.R) $($pixel.G) $($pixel.B)"
}
# The engine logs when level work starts and stops.
function level-state {
    $line = Get-Content "$work\engine.err" | Where-Object { $_ -like 'audio levels *' } | Select-Object -Last 1
    "$line".Split(' ')[-1]
}
function slider([string]$name) { (named $name)[0].GetCurrentPattern([Windows.Automation.RangeValuePattern]::Pattern) }
function position { (slider 'Position').Current.Value }
# The engine may be writing the file at this moment; then it is read again.
# Controls scrolled out of view are not reachable; the longer pages need a taller window.
function enlarge([int]$by = 300) {
    $r = New-Object AP.W+RECT; [void][AP.W]::GetWindowRect($app.MainWindowHandle, [ref]$r)
    # To the top of the screen: what is below its edge is black in the pictures.
    [void][AP.W]::SetWindowPos($app.MainWindowHandle, [IntPtr]::Zero, $r.L, 0, ($r.R - $r.L), ($r.B - $r.T + $by), 0x414)
}
function saved {
    for ($try = 0; ; $try++) {
        try {
            $config = Get-Content "$work\appdata\Latch\config.json" -Raw | ConvertFrom-Json
            if ($null -eq $config) { throw 'empty' }
            return $config
        }
        catch { if ($try -ge 5) { throw }; Start-Sleep -Milliseconds 100 }
    }
}
function binned {
    @((New-Object -ComObject Shell.Application).Namespace(10).Items() | Where-Object {
        "$($_.ExtendedProperty('System.Recycle.DeletedFrom'))".StartsWith($out, [StringComparison]::OrdinalIgnoreCase) })
}

try {
    $eng = start-engine
    $app = Start-Process $exe -PassThru -RedirectStandardError "$work\app.err"
    check 'app opens and shows the library' (wait-for { has '3 files' })
    check 'app follows the engine' (wait-for { has 'Not capturing' })
    check 'it starts no second engine' (-not (Test-Path $engineLog))
    check 'replays and recordings are told apart' (wait-for { (has 'alpha * Replay * 2 KB') -and (has 'alpha * Recording * 2 KB') })
    shot 'library'
    press 'alpha'
    check 'selecting a game filters the list' (wait-for { (has '2 files') -and -not (has 'beta_2026-01-01') })

    Start-Process $exe -Wait
    check 'a second start exits and keeps the first' (-not $app.HasExited)
    [void][AP.W]::ShowWindow($app.MainWindowHandle, 6)
    $minimised = wait-for { [AP.W]::IsIconic($app.MainWindowHandle) }
    Start-Process $exe -Wait
    check 'a second start restores the minimised window' ($minimised -and (wait-for { -not [AP.W]::IsIconic($app.MainWindowHandle) }))

    # Folders, views and order.
    function files { ,@(elements | Where-Object { try { $_.Current.ControlType -eq [Windows.Automation.ControlType]::Button -and $_.Current.Name -match '_20\d\d-' } catch { $false } } | ForEach-Object { $_.Current.Name }) }
    function remembered { Get-Content "$work\appdata\Latch\app.json" -Raw | ConvertFrom-Json }
    $doomedName = [IO.Path]::GetFileNameWithoutExtension($doomed); $keptName = [IO.Path]::GetFileNameWithoutExtension($kept)
    press 'All videos'
    check 'a heading names each day' (wait-for { (has 'Saturday, 3 January') -and (has 'Friday, 2 January') -and (has 'Thursday, 1 January') })
    check 'the newest file is first' ((files)[0] -eq $keptName) "$(files)"
    press 'Show: Replays'
    check 'the filter shows replays only' (wait-for { (has '1 file *') -and (files).Count -eq 1 -and (files)[0] -eq $doomedName })
    press 'Edits'
    check 'an empty folder says so' (wait-for { has 'No edits yet' })
    press 'Screenshots'
    check 'without screenshots it tells how to take one' (wait-for { has 'Press the shortcut for a screenshot while you play.' })
    press 'All videos'
    press 'Details'
    check 'the details have columns' (wait-for { (named 'Created').Count -eq 1 -and (has '2026-01-03 03:04') -and -not (has 'Saturday') })
    press 'Name'
    check 'a column sorts' (wait-for { (files)[0] -eq $doomedName -and (files)[2] -like 'beta*' })
    press 'Name'
    check 'the same column turns the order' (wait-for { (files)[0] -like 'beta*' })
    check 'the view is remembered' ((remembered).view -eq 'details')
    shot 'details-view'
    foreach ($view in 'Small previews', 'List', 'Large previews') { press $view; [void](wait-for { (files).Count -eq 3 }); shot $view.Split(' ')[0].ToLower() }
    press 'By date'
    check 'the view by date sorts by date again' (wait-for { (has 'Saturday, 3 January') -and (files)[0] -eq $keptName })
    press 'Hide the games'
    check 'the list of games can be closed' (wait-for { (named 'alpha').Count -eq 0 })
    press 'Show the games'
    [void](wait-for { (named 'alpha').Count -eq 1 })
    press 'Collapse'
    check 'the main sidebar can be collapsed' ((wait-for { (named 'Expand').Count -eq 1 }) -and (remembered).collapsed)
    press 'Expand'
    [void](wait-for { (named 'Collapse').Count -eq 1 })

    # Search and game filter.
    fill 'Search' 'ALPHA replay'
    check 'the search finds every word in name and game' (wait-for { (has '1 file *') -and (files).Count -eq 1 -and (files)[0] -eq $doomedName })
    fill 'Search' 'nothing like it'
    check 'a search without result says so' (wait-for { has 'No match for "nothing like it"' })
    press 'Clear search'
    check 'the search can be cleared' (wait-for { has '3 files *' })
    (named 'Filter by game')[0].GetCurrentPattern([Windows.Automation.ExpandCollapsePattern]::Pattern).Expand()
    [void](wait-for { (named 'beta').Count -eq 2 }); shot 'game-filter'
    key 0x23; key 0x0D
    check 'one game can be chosen' (wait-for { (files).Count -eq 1 -and (files)[0] -like 'beta*' })
    press 'Captures'
    check 'another folder starts without the filter' (wait-for { has '3 files *' })
    press 'All videos'

    # Selecting. Ctrl and Shift cannot be posted; the unit tests cover them.
    press 'Select'
    press $doomedName; press $keptName
    check 'ticked files are counted' (wait-for { has '2 selected * 4 KB' })
    shot 'ticks'
    press $keptName
    check 'a second click takes the tick away' (wait-for { has '1 selected * 2 KB' })
    fill 'Search' 'beta'
    check 'only ticked files that are shown count' (wait-for { (has '0 selected') -and -not (named 'Delete')[0].Current.IsEnabled })
    fill 'Search' ''
    check 'a tick stays through a search' (wait-for { has '1 selected' })
    press $keptName; press 'Favourite'
    check 'several files become favourites' (wait-for { $doomed, $kept | ForEach-Object { if (-not (Get-Item -LiteralPath $_ -Stream 'latch.favourite' -ErrorAction SilentlyContinue)) { return $false } }; $true })
    press 'Favourite'
    check 'and stop being ones' (wait-for { -not ($doomed, $kept | Where-Object { Get-Item -LiteralPath $_ -Stream 'latch.favourite' -ErrorAction SilentlyContinue }) })
    press 'Delete'
    check 'deleting several asks with their number' (wait-for { (has 'Move 2 files to the Recycle Bin?') -and (has '2 files, 4 KB') })
    press 'Cancel'
    [void](wait-for { -not (has 'Move 2 files') })
    key 0x1B
    check 'Esc ends selecting' ((wait-for { -not (has 'selected') }) -and (Test-Path $doomed) -and (Test-Path $kept))

    # Arrow keys.
    function focused { @(elements | Where-Object { $_.Current.HasKeyboardFocus -and $_.Current.Name -match '_20\d\d-' } | ForEach-Object { $_.Current.Name })[0] }
    press 'Large previews'
    key 0x27
    check 'an arrow key goes to the first file' (wait-for { (focused) -eq $keptName }) (focused)
    key 0x27
    check 'and to the next one' (wait-for { (focused) -eq $doomedName }) (focused)
    key 0x23
    check 'End goes to the last file' (wait-for { (focused) -like 'beta*' }) (focused)
    key 0x25
    check 'and back' (wait-for { (focused) -eq $doomedName }) (focused)

    # Rename: the type and time stay.
    key 0x71
    [void](wait-for { (named 'New name').Count -eq 1 }); shot 'rename'
    fill 'New name' 'a:b'; press 'Rename file'
    check 'a name that is not allowed is refused' (wait-for { has 'cannot contain' })
    fill 'New name' 'Lost in the swamp'; press 'Rename file'
    $renamed = "$out\alpha\Lost in the swamp.mkv"
    check 'a file is renamed' (wait-for { (Test-Path $renamed) -and -not (Test-Path $doomed) -and (named 'New name').Count -eq 0 })
    check 'it is still a replay of that day' (wait-for { has 'alpha * 2 Jan* 03:04 * Replay * 2 KB' })
    context 'Lost in the swamp'; press 'Info'
    check 'the info names the file and its old name' (wait-for { (has 'Name: Lost in the swamp.mkv') -and (has "Original name: $doomedName") -and (has 'Type: Replay') })
    shot 'info'
    press 'Close'
    context 'Lost in the swamp'; press 'Rename'
    fill 'New name' $doomedName; press 'Rename file'
    check 'the old name can be given back' (wait-for { (Test-Path $doomed) -and (files) -contains $doomedName })

    # The page with all games.
    press 'Games'
    check 'the page shows all games' (wait-for { (has '2 games * 3 files * 6 KB') -and (has '2 files * 4 KB') -and (named 'alpha').Count -eq 2 })
    shot 'games-page'
    fill 'Search' 'bet'
    check 'games can be searched' (wait-for { has '1 game * 1 file' })
    fill 'Search' ''
    press 'Details'
    check 'the games have columns too' (wait-for { (has 'Last saved') -and (has 'Files') })
    shot 'games-details'
    press 'By date'
    press 'beta' 1
    check 'a click opens the game' (wait-for { (has '1 file *') -and (files).Count -eq 1 -and (files)[0] -like 'beta*' })
    press 'All videos'

    context $doomedName
    check 'a right click opens the menu' (wait-for { (named 'Delete').Count -eq 1 -and (named 'Export...').Count -eq 1 })
    shot 'menu'
    press 'Favourite'
    check 'a favourite is marked in the file itself' (wait-for { [bool](Get-Item -LiteralPath $doomed -Stream 'latch.favourite' -ErrorAction SilentlyContinue) })
    press 'Favourites'
    check 'it is in the favourites' (wait-for { (has '1 file *') -and (files)[0] -eq $doomedName })
    focus $doomedName; key 0x46
    check 'the F key removes it again' (wait-for { (has 'No favourites yet') -and -not (Get-Item -LiteralPath $doomed -Stream 'latch.favourite' -ErrorAction SilentlyContinue) })
    press 'alpha'
    focus $doomedName
    [IO.File]::WriteAllBytes("$out\alpha\alpha_2026-01-04_03-04-05.mkv", (New-Object byte[] 2048))
    press 'Refresh'; [void](wait-for { has '3 files' }); Start-Sleep 1
    Remove-Item "$out\alpha\alpha_2026-01-04_03-04-05.mkv"
    key 0x74
    check 'the keys of the window work after the focused row was replaced' (wait-for { has '2 files' })

    focus $doomedName; key 0x2E
    check 'delete asks first and names the file' (wait-for { (has 'Move to the Recycle Bin?') -and (has (Split-Path $doomed -Leaf)) })
    shot 'confirm'
    press 'Cancel'
    check 'cancel keeps the file' ((wait-for { -not (has 'Move to the Recycle Bin?') }) -and (Test-Path $doomed))
    context $doomedName
    press 'Delete'
    press 'Move to Recycle Bin'
    check 'confirmed delete removes the file and the row' ((wait-for { -not (Test-Path $doomed) }) -and (wait-for { has '1 file *' }))
    check 'the file is in the Recycle Bin' (wait-for { @(binned).Count -eq 1 })
    check 'other recordings are untouched' ((Test-Path $kept) -and (Test-Path "$out\beta\beta_2026-01-01_03-04-05.mkv"))

    $game = Start-Process $target -ArgumentList 900 -PassThru -WindowStyle Hidden
    $window = [IntPtr]::Zero
    [void](wait-for {
        $script:window = [AP.W]::FindWindowW('LatchDx11Target', [NullString]::Value); $script:window -ne [IntPtr]::Zero })
    [void][AP.W]::SetWindowPos($script:window, [IntPtr]::Zero, -20000, -20000, 640, 360, 0x50)
    $armed = send @('--arm', "$($game.Id)")
    check 'test app is captured' $armed.ok $armed.error
    check 'app shows the capture' (wait-for { (has 'Replay on, last') -and (named 'Save replay').Count -eq 1 })
    check 'recording starts' (send @('--start', 'clean')).ok
    press 'All videos'
    check 'the file being recorded appears as in use' (wait-for { (has 'in use') -and (has 'Recording') } 15)
    $recorded = (files)[0]
    focus $recorded; key 0x2E; Start-Sleep 1
    check 'the file being recorded cannot be deleted' (-not (has 'Move to the Recycle Bin?'))
    check 'the sidebar shows the recording' ((has 'Recording, 0:') -and (named 'Stop recording').Count -eq 1)
    shot 'recording'
    Start-Sleep 3
    press 'Stop recording'
    check 'the sidebar stops the recording' (wait-for { (named 'Record').Count -eq 1 -and -not (has 'in use') })
    check 'the folders show that it is new' ((wait-for { has '3 files *' }) -and @((remembered).opened).Count -eq 0)
    check 'the finished recording shows its length' (wait-for { @(elements | Where-Object { $_.Current.Name -match '^0:\d\d$' }).Count -eq 1 })
    shot 'details'

    function exact([string]$text) { @(elements | Where-Object { try { $_.Current.Name -eq $text } catch { $false } }).Count -gt 0 }
    function value([string]$name) { (named $name)[0].GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern).Current.Value }
    function chosen([string]$name) { (named $name)[0].GetCurrentPattern([Windows.Automation.TogglePattern]::Pattern).Current.ToggleState -eq 'On' }
    function open-page([string]$name, [string]$control) { press $name; [void](wait-for { (named $control).Count -gt 0 }) }

    # The longest settings pages need a much taller window.
    enlarge 700
    press 'Settings'

    open-page 'Capture' 'Quality: High'
    check 'the bitrate and the memory it needs are told' (wait-for { (has '30 Mbps, about 13.5 GB per hour of recording.') -and (has 'about 450 MB') })
    shot 'capture'
    press 'Quality: High'
    check 'a quality preset is stored at once' (wait-for { (saved).bitrate_mbps -eq 50 })
    press 'Length: 5 min'
    check 'a number is chosen by its chip' (wait-for { (saved).replay.duration_seconds -eq 300 })
    press 'Memory limit: 1 GB'
    check 'a memory limit that is too small warns' (wait-for { has 'Over the 1 GB limit: only about 2 min 51 s is kept.' })
    press 'Length: Other'
    fill 'Length in seconds' '90'
    check 'an own number is stored' (wait-for { (saved).replay.duration_seconds -eq 90 })
    fill 'Length in seconds' '30'
    [void](wait-for { (saved).replay.duration_seconds -eq 30 })
    check 'the field stays when the number is one of the choices' ((named 'Length in seconds').Count -eq 1)
    fill 'Length in seconds' '90'; [void](wait-for { (saved).replay.duration_seconds -eq 90 })
    fill 'Bitrate in Mbps' '500'
    Start-Sleep 2
    check 'an invalid number is explained and not stored' ((has 'Enter a whole number: 1 to 200.') -and (saved).bitrate_mbps -eq 50)
    fill 'Bitrate in Mbps' '35'
    press 'General'
    check 'another page keeps the typed number' (wait-for { (saved).bitrate_mbps -eq 35 })
    open-page 'Capture' 'Quality: Balanced'
    press 'Quality: Balanced'
    [void](wait-for { (saved).bitrate_mbps -eq 30 })
    press 'Format: HEVC'
    check 'the video format is saved by the engine' (wait-for { (saved).video_codec -eq 'hevc' })
    press 'Format: H.264'
    check 'the video format is set back' (wait-for { (saved).video_codec -eq 'h264' })
    press 'Record HDR games in HDR'
    check 'HDR recording is saved by the engine' (wait-for { (saved).hdr_recording -eq $true })
    press 'Record HDR games in HDR'
    check 'HDR recording is set back' (wait-for { (saved).hdr_recording -eq $false })
    press 'Source: Display'
    check 'the capture target is saved by the engine' (wait-for { (saved).capture_target.mode -eq 'display' })
    press 'Turn on replay when a game starts'
    check 'automatic capture is saved by the engine' (wait-for { (saved).auto_capture -eq $true })
    fill 'Never for these programs' 'blender, photoshop.exe'
    check 'the ignore list is saved' (wait-for { ((saved).auto_capture_ignore -join '|') -eq 'blender|photoshop.exe' })

    # Search over all settings.
    fill 'Search all settings' 'oled'
    check 'the search finds a setting by its explanation' (wait-for { (has '1 setting') -and (named 'Theme').Count -eq 1 })
    shot 'settings-search'
    fill 'Search all settings' 'xyz'
    check 'a search without result says so' (wait-for { (has 'No setting matches "xyz"') -and (named 'Clear search').Count -eq 1 })
    fill 'Search all settings' 'oled'
    press 'Theme'
    check 'a result opens its page and clears the search' (wait-for { (named 'Theme: OLED black').Count -eq 1 -and (value 'Search all settings') -eq '' })

    open-page 'Audio' 'System sound device'
    press 'Several tracks in an exported MP4: Keep separate'
    check 'the export setting is saved' (wait-for { (saved).export_audio -eq 'separate' })
    press 'Several tracks in an exported MP4: Choose when exporting'
    [void](wait-for { (saved).export_audio -eq 'ask' })
    check 'a live level appears while capturing' (wait-for { (has ' dB') -or (has 'silent') })
    check 'the captured program is found for its icon' (wait-for { (remembered).programs.dx11_target -eq $target })
    $combo = named 'System sound device'
    check 'the device picker shows the current device' ($combo.Count -eq 1 -and $combo[0].GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern).Current.Value -like 'Windows default*')
    check 'levels run while the Audio page is open' ((level-state) -eq 'on')
    check 'one source leaves no track layout to choose' (-not (named 'Audio tracks in recordings: One mixed track')[0].Current.IsEnabled)
    press 'Record microphone: Always on'
    [void](wait-for { (named 'Audio tracks in recordings: One mixed track')[0].Current.IsEnabled })
    press 'Audio tracks in recordings: One mixed track'
    check 'the track layout is saved' (wait-for { (saved).audio.tracks -eq 'mixed' -and (has 'cannot be separated later') })
    shot 'audio'
    press 'Audio tracks in recordings: Separate'
    [void](wait-for { (saved).audio.tracks -ne 'mixed' })
    press 'Record microphone: Off'
    [void](wait-for { -not (saved).audio.microphone })
    [void][AP.W]::ShowWindow($app.MainWindowHandle, 6)
    check 'levels stop while minimised' (wait-for { (level-state) -eq 'off' } 5)
    [void][AP.W]::ShowWindow($app.MainWindowHandle, 9)
    check 'levels resume after restoring' (wait-for { (level-state) -eq 'on' } 5)

    open-page 'Shortcuts' 'Screenshot: Alt+F1'
    check 'levels stop on another page' (wait-for { (level-state) -eq 'off' } 5)
    check 'the shortcuts are shown' ((named 'Save replay: Ctrl+Alt+Shift+F13').Count -eq 1)
    press 'Screenshot: Alt+F1'
    check 'a shortcut waits for its keys' (wait-for { (named 'Screenshot: Press keys...').Count -eq 1 -and (has 'Esc cancels') })
    key 0x1B
    check 'Esc keeps the old shortcut' (wait-for { (named 'Screenshot: Alt+F1').Count -eq 1 -and -not (has 'Esc cancels') })
    press 'Screenshot: Alt+F1'
    [void](wait-for { (named 'Screenshot: Press keys...').Count -eq 1 })
    key 0x20
    check 'an unsupported key is refused' (wait-for { has 'Use a letter, a digit or F1 to F24.' })
    key 0x53
    check 'a letter alone is refused' (wait-for { has 'Add Ctrl, Alt, Shift or Win, or use an F key.' })
    key 0x82
    check 'a new shortcut is saved' (wait-for { (saved).hotkeys.screenshot -eq 'F19' -and (named 'Screenshot: F19').Count -eq 1 })
    press 'Push to talk (hold): V'
    [void](wait-for { (named 'Push to talk (hold): Press keys...').Count -eq 1 })
    key 0x42
    check 'push to talk takes a letter alone' (wait-for { (saved).hotkeys.push_to_talk -eq 'B' })
    press 'Start or stop recording: Ctrl+Alt+Shift+F14'
    [void](wait-for { (named 'Start or stop recording: Press keys...').Count -eq 1 })
    key 0x82
    check 'the same keys twice are warned about' (wait-for { has 'Same keys as Screenshot. Only one of them will work.' })
    shot 'shortcuts'

    open-page 'Games' 'Program name'
    fill 'Program name' 'C:\x.exe'
    press 'Add game'
    check 'a path is refused as a program name' ((wait-for { has 'Enter a program name such as valheim.exe.' }) -and @((saved).game_profiles).Count -eq 0)
    fill 'Program name' 'Valheim.exe'
    press 'Add game'
    check 'a game is added and opened' (wait-for { (saved).game_profiles.exe -eq 'Valheim.exe' -and (named 'Back to the games').Count -eq 1 })
    press 'Capture method: Whole display'
    press 'Microphone: Push to talk'
    press 'Audio tracks: Separate'
    press 'System sound: Off'
    press 'Replay length: 5 min'
    press 'Bitrate: Other'
    fill 'Bitrate in Mbps' '45'
    check 'its settings are saved' (wait-for { $p = (saved).game_profiles[0]; $p.capture -eq 'display' -and $p.microphone_mode -eq 'push_to_talk' -and $p.audio_tracks -eq 'separate' -and $p.system_audio -eq $false -and $p.replay_seconds -eq 300 -and $p.bitrate_mbps -eq 45 })
    shot 'game'
    press 'Capture'
    press 'Games'
    check 'another page returns to the list of games' (wait-for { (named 'Program name').Count -eq 1 -and (named 'Change Valheim').Count -eq 1 })
    fill 'Program name' 'valheim'
    press 'Add game'
    check 'a game is not added twice' ((wait-for { has 'already has its own settings.' }) -and @((saved).game_profiles).Count -eq 1)
    fill 'Program name' 'other'
    press 'Add game'
    check 'a second game starts with the defaults' (wait-for { @((saved).game_profiles).Count -eq 2 -and (saved).game_profiles[1].exe -eq 'other.exe' -and $null -eq (saved).game_profiles[1].bitrate_mbps -and (chosen 'Bitrate: Default (30 Mbps)') })
    press 'Back to the games'
    check 'the list sums up each game' (wait-for { (has 'Valheim.exe * 45 Mbps, ') -and (has 'other.exe * same as everywhere') })
    shot 'games-list'
    press 'Change Valheim'
    check 'a game shows its own settings again' (wait-for { (named 'Bitrate in Mbps').Count -eq 1 -and (value 'Bitrate in Mbps') -eq '45' })
    press 'Remove game'
    check 'removing a game keeps the others' (wait-for { @((saved).game_profiles).Count -eq 1 -and (saved).game_profiles[0].exe -eq 'other.exe' -and (named 'Change other').Count -eq 1 })
    check 'the general bitrate is unchanged' ((saved).bitrate_mbps -eq 30)

    # The storage card of the main sidebar; its name carries the numbers.
    $card = @(elements | Where-Object { $_.Current.Name -like 'Storage: *' })[0].Current.Name
    press $card
    check 'the storage card opens the Storage page' (wait-for { (named 'Keep at most: No limit').Count -eq 1 })
    check 'the used space is told' (wait-for { has 'files, *B' })
    check 'the folder can be changed' ((named 'Change the folder').Count -eq 1)
    press 'Keep at most: 50 GB'
    check 'the storage limit is saved' (wait-for { (saved).storage_limit_gb -eq 50 })
    press 'Keep at most: No limit'
    [void](wait-for { (saved).storage_limit_gb -eq 0 })
    press 'Keep at most: Other'
    fill 'Keep at most in GB' '2'
    check 'a tiny storage limit is refused' ((wait-for { has 'Enter a whole number: 5 or more, or 0 for no limit.' }) -and (saved).storage_limit_gb -eq 0)
    fill 'Keep at most in GB' '60'
    Start-Sleep 3
    check 'a typed limit waits for Enter' ((saved).storage_limit_gb -eq 0 -and (has 'Press Enter to set this limit.'))
    shot 'storage'
    (named 'Keep at most in GB')[0].SetFocus(); Start-Sleep -Milliseconds 300; key 0x0D
    check 'Enter stores it' (wait-for { (saved).storage_limit_gb -eq 60 -and -not (has 'Press Enter') })
    fill 'Keep at most in GB' '6'
    press 'General'; Start-Sleep 1
    check 'without Enter it is dropped with the page' ((saved).storage_limit_gb -eq 60)
    open-page 'Storage' 'Keep at most: No limit'
    press 'Keep at most: No limit'
    [void](wait-for { (saved).storage_limit_gb -eq 0 })

    open-page 'Appearance' 'Theme: OLED black'
    press 'Theme: OLED black'
    check 'the theme is saved' (wait-for { (saved).appearance.theme -eq 'oled' })
    shot 'oled'
    check 'the window turns black' ((corner 'oled') -eq '0 0 0')
    press 'Time format: 2 h ago'
    [void](wait-for { (saved).appearance.relative_times })
    press 'Play a preview under the mouse'
    check 'the settings of the library are saved' (wait-for { $a = (saved).appearance; $a.relative_times -and -not $a.hover_preview })
    press 'Play a preview under the mouse'; [void](wait-for { (saved).appearance.hover_preview })
    press 'Time format: Exact'; [void](wait-for { -not (saved).appearance.relative_times })
    press 'Storage in the collapsed sidebar: Ring'
    check 'the ring for the storage is saved' (wait-for { (saved).appearance.storage_ring })
    press 'Collapse'; [void](wait-for { (named 'Expand').Count -eq 1 })
    shot 'storage-ring'
    press 'Storage in the collapsed sidebar: Bar'; [void](wait-for { -not (saved).appearance.storage_ring })
    shot 'storage-bar'
    press 'Expand'; [void](wait-for { (named 'Collapse').Count -eq 1 })
    press 'Size: Roomy'
    check 'the size is saved' (wait-for { $a = (saved).appearance; $a.size -eq 'roomy' -and $a.theme -eq 'oled' })
    shot 'roomy'
    press 'Size: Normal'
    [void](wait-for { (saved).appearance.size -eq 'normal' })
    press 'Theme: Blue-grey'
    check 'the first theme comes back' (wait-for { (saved).appearance.theme -eq 'blue_grey' })
    shot 'appearance'
    check 'its background is not black' ((corner 'appearance') -eq '18 22 28')

    # A reset is for one page and asks first.
    check 'a page at its defaults has nothing to reset' (-not (named 'Reset Appearance to defaults')[0].Current.IsEnabled)
    press 'Theme: OLED black'; press 'Size: Roomy'
    [void](wait-for { $a = (saved).appearance; $a.theme -eq 'oled' -and $a.size -eq 'roomy' })
    press 'Reset Appearance to defaults'
    check 'a reset asks first' ((wait-for { has 'Reset Appearance to defaults?' }) -and (saved).appearance.theme -eq 'oled')
    press 'Reset'
    check 'a reset brings back the defaults of its page' (wait-for { $a = (saved).appearance; $a.theme -eq 'blue_grey' -and $a.size -eq 'normal' -and $a.hover_preview -and -not $a.relative_times -and -not $a.storage_ring })
    check 'then there is nothing left to reset' (wait-for { -not (named 'Reset Appearance to defaults')[0].Current.IsEnabled })
    check 'the other pages keep their settings' ((saved).hotkeys.screenshot -eq 'F19' -and (saved).hotkeys.push_to_talk -eq 'B')

    # An entry of a dropdown is reached with its keys: Home, then down to it.
    function choose([string]$name, [int]$index) {
        [void](wait-for { $found = named $name; $found.Count -eq 1 -and $found[0].Current.IsEnabled })
        (named $name)[0].GetCurrentPattern([Windows.Automation.ExpandCollapsePattern]::Pattern).Expand()
        Start-Sleep -Milliseconds 400
        key 0x24
        for ($i = 0; $i -lt $index; $i++) { key 0x28 }
        key 0x0D
    }
    open-page 'Notifications' 'Show notifications'
    check 'the kinds need notifications' (-not (named 'Problems')[0].Current.IsEnabled)
    press 'Show notifications'
    check 'a toggle is saved by the engine' (wait-for { (saved).notifications -eq $true })
    [void](wait-for { (named 'Problems')[0].Current.IsEnabled })
    press 'Problems'
    check 'a kind of notification is saved by the engine' (wait-for { (saved).notification_types.problems -eq $false -and (saved).notification_types.replay_saved -eq $true })
    press 'Problems'
    [void](wait-for { (saved).notification_types.problems -eq $true })
    check 'the position needs notifications over the game' (-not (named 'Position')[0].Current.IsEnabled)
    press 'Show them over the game'
    [void](wait-for { (saved).overlay_notifications })
    choose 'Position' 3
    check 'the position of the notifications is saved by the engine' (wait-for { (saved).notification_position -eq 'bottom_left' })
    choose 'Shown for' 14
    check 'the time of the notifications is saved by the engine' (wait-for { (saved).notification_seconds -eq 15 })
    shot 'notifications'
    press 'Show them over the game'; [void](wait-for { -not (saved).overlay_notifications })
    open-page 'General' 'Sidebar over the game'
    shot 'general'
    check 'the side of the sidebar needs the sidebar' (-not (named 'Side of the sidebar: Right')[0].Current.IsEnabled)
    check 'the monitor of the sidebar needs the sidebar' (-not (named 'Monitor of the sidebar')[0].Current.IsEnabled)
    press 'Sidebar over the game'
    [void](wait-for { (saved).overlay_sidebar -and (named 'Side of the sidebar: Right')[0].Current.IsEnabled })
    press 'Side of the sidebar: Right'
    check 'the side of the sidebar is saved' (wait-for { (saved).sidebar_side -eq 'right' })
    press 'Side of the sidebar: Left'
    check 'the left side comes back' (wait-for { (saved).sidebar_side -eq 'left' })
    choose 'Monitor of the sidebar' 2
    check 'the monitor of the sidebar is saved by the engine' (wait-for { (saved).sidebar_monitor.mode -eq 'primary' })
    choose 'Monitor of the sidebar' 0
    check 'the monitor with the focused window comes back' (wait-for { (saved).sidebar_monitor.mode -eq 'focused' })
    press 'Sidebar over the game'; [void](wait-for { -not (saved).overlay_sidebar })
    press 'Start the engine when this app opens'
    check 'the engine start can be turned off' (wait-for { (saved).start_engine_with_app -eq $false })
    check 'unrelated settings survive' ((saved).output_directory -eq $out -and (saved).hotkeys.save_replay -eq 'Ctrl+Alt+Shift+F13')
    enlarge -400

    check 'a screenshot is taken' (send '--screenshot').ok
    press 'Library'
    press 'Screenshots'
    check 'the screenshot appears in the library' (wait-for { (has '1 file *') -and (files).Count -eq 1 })
    shot 'screenshot'

    # Two tracks and 20 s, named like a replay; the file is removed again before the counts below.
    $clip = "$out\beta\beta_2026-01-04_03-04-05_Replay.mkv"
    $ffmpeg = "$root\third_party\ffmpeg\bin\ffmpeg.exe"; $ffprobe = "$root\third_party\ffmpeg\bin\ffprobe.exe"
    & $ffmpeg -v error -f lavfi -i 'testsrc2=s=1280x720:r=60:d=20' -f lavfi -i 'sine=440:d=20' -f lavfi -i 'sine=660:d=20' `
        -filter_complex '[1]volume=0.02[a];[2]volume=0.02[b]' -map 0:v -map '[a]' -map '[b]' -c:v h264_nvenc -preset p4 -tune ll -profile:v high -bf 0 -pix_fmt yuv420p -g 120 -c:a aac `
        -metadata:s:a:0 title=Game -metadata:s:a:1 title=Microphone $clip
    function streams([string]$file, [string]$type) {
        $found = & $ffprobe -v error -count_packets -show_entries stream=codec_type,nb_read_packets:stream_tags=title -of json $file | ConvertFrom-Json
        @($found.streams | Where-Object codec_type -eq $type)
    }
    function frames([string]$file) { [int]@(streams $file 'video')[0].nb_read_packets }
    function titles([string]$file) { @(streams $file 'audio' | ForEach-Object { $_.tags.title }) -join ',' }
    # Both as stereo: a changed track is saved as stereo, which spreads a mono one over two channels.
    function loudness([string]$file, [int]$track, [string[]]$part = @()) {
        $ErrorActionPreference = 'Continue'
        $text = & $ffmpeg -hide_banner -nostats @part -i $file -map "0:a:$track" -af 'aformat=channel_layouts=stereo,volumedetect' -f null - 2>&1 | Out-String
        [double]::Parse([regex]::Match($text, 'mean_volume: (-?[\d.]+) dB').Groups[1].Value, [Globalization.CultureInfo]::InvariantCulture)
    }
    function packets([string]$file, [int]$track) { "$(& $ffprobe -v error -select_streams "a:$track" -show_packets -show_data_hash md5 -show_entries packet=data_hash -of csv=p=0 $file)" }
    function expected([string]$text) { wait-for { has $text } 20 }
    function go([double]$time) { (slider 'Position').SetValue($time); [void](wait-for { [Math]::Abs((position) - $time) -lt 0.05 }); Start-Sleep -Milliseconds 700 } # marks use the picture shown
    # Invoke moves the keyboard to the next text field; a letter would be typed there.
    function unfocus {
        $typing = @(elements | Where-Object { try { $_.Current.HasKeyboardFocus -and $_.Current.Name -and $_.Current.ControlType -ne [Windows.Automation.ControlType]::Window } catch { $false } })
        if ($typing.Count) { key 0x1B; Start-Sleep -Milliseconds 300 }
    }
    function tap([int]$vk) { unfocus; key $vk }
    function part-is([double]$from, [double]$to) {
        wait-for { try { [Math]::Abs((slider 'Start of the part').Current.Value - $from) -lt 0.012 -and [Math]::Abs((slider 'End of the part').Current.Value - $to) -lt 0.012 } catch { $false } }
    }
    function part-values { try { "$((slider 'Start of the part').Current.Value) $((slider 'End of the part').Current.Value)" } catch { 'no part' } }
    function part-count { @(elements | Where-Object { try { $_.Current.Name -match '^Remove part \d+$' } catch { $false } }).Count }
    function row([int]$number) { @(elements | Where-Object { try { $_.Current.Name -like "Part ${number}: *" } catch { $false } })[0].Current.Name }
    function clear-parts { for ($i = 0; $i -lt 6 -and (named 'Remove part')[0].Current.IsEnabled; $i++) { press 'Remove part'; Start-Sleep -Milliseconds 300 } }
    # The new files of an export from the panel.
    function export-now([int]$seconds = 30) {
        $before = @(Get-ChildItem "$out\beta" -File | ForEach-Object FullName)
        press 'Export now'
        [void](wait-for { (named 'Export again').Count -eq 1 } $seconds)
        @(Get-ChildItem "$out\beta" -File | Where-Object { $_.FullName -notin $before -and $_.Extension -ne '.part' } | ForEach-Object FullName)
    }
    function level([string]$name) { (slider "$name level").Current.Value }

    press 'Refresh'
    press 'beta'
    [void](wait-for { has '2 files' })
    $clipName = [IO.Path]::GetFileNameWithoutExtension($clip)
    press $clipName
    check 'a click opens the player and plays' (wait-for { (named 'Pause').Count -eq 1 -and (exact 'beta') -and (has "Name: $clipName.mkv") -and (position) -gt 1 })
    shot 'player'
    $from = position; Start-Sleep 2; $moved = (position) - $from
    check 'it plays in real time' ($moved -gt 1.5 -and $moved -lt 2.8) $moved
    press 'Pause'
    [void](wait-for { (named 'Play').Count -eq 1 })
    $from = position; Start-Sleep 1
    check 'pause holds the position' ((position) -eq $from)
    (slider 'Position').SetValue(15)
    check 'the position can be chosen' (wait-for { [Math]::Abs((position) - 15) -lt 0.1 -and (has '0:15 / 0:20') })
    shot 'player-seek'
    tap 0x4D
    $muted = wait-for { (named 'Unmute playback').Count -eq 1 }
    tap 0x4D
    check 'the M key mutes the playback and back' ($muted -and (wait-for { (named 'Mute playback').Count -eq 1 }))
    $original = (Get-FileHash $clip).Hash
    check 'the plain player has no clip controls' ((named 'Edit').Count -eq 1 -and (named 'Export now').Count -eq 0 -and (named 'Start here').Count -eq 0)
    press 'Hide the side panel'
    $hidden = wait-for { -not (has "Name: $clipName.mkv") }
    press 'Show the side panel'
    check 'the side panel can be hidden' ($hidden -and (wait-for { has "Name: $clipName.mkv" }))

    # Rename while the player holds the file.
    $at = position
    tap 0x71
    [void](wait-for { (named 'New name').Count -eq 1 })
    fill 'New name' 'Renamed clip'; press 'Rename file'
    check 'F2 renames the open recording' (wait-for { (Test-Path "$out\beta\Renamed clip.mkv") -and -not (Test-Path $clip) -and (has 'Name: Renamed clip.mkv') -and (exact 'Renamed clip') })
    press 'Play'
    check 'the player keeps it' (wait-for { (position) -gt $at + 0.5 -and -not (has 'Cannot') })
    press 'Pause'; [void](wait-for { (named 'Play').Count -eq 1 })
    tap 0x71
    [void](wait-for { (named 'New name').Count -eq 1 })
    fill 'New name' $clipName; press 'Rename file'
    check 'and the old name can be given back' (wait-for { (Test-Path $clip) -and (has "Name: $clipName.mkv") })
    go 15

    $from = position
    press 'Edit'
    check 'Edit shows them at the same position' ((wait-for { (named 'Export now').Count -eq 1 -and (named 'Done editing').Count -eq 1 }) -and (position) -eq $from)
    check 'without marks only the whole recording is offered' ((has 'No parts marked') -and (named 'Save: Uncut').Count -eq 0 -and -not (named 'Remove part')[0].Current.IsEnabled)
    # Trim: 5.5 s is between two key pictures.
    go 5.5; press 'Start here'
    go 12; press 'End here'
    check 'the marks are shown' ((part-is 5.5 12) -and (exact 'Part 1: 0:05 to 0:12')) "$(part-values) $(row 1)"
    tap 0xBE; Start-Sleep -Milliseconds 300; tap 0xBE; Start-Sleep -Milliseconds 300; tap 0xBC; Start-Sleep -Milliseconds 700; press 'End here'
    check 'single pictures can be reached' (part-is 5.5 12.0167) (part-values)
    press 'Format: MKV, original'
    check 'an MKV offers no size or picture choices' (wait-for { (named 'Largest size: No limit').Count -eq 0 -and (named 'Picture: Automatic').Count -eq 0 })
    $made = @(export-now)
    $trimmed = "$out\beta\beta_2026-01-04_03-04-05_Replay_Clip.mkv"
    check 'the clip is saved with an exact start' ((wait-for { exact 'Exported: beta_2026-01-04_03-04-05_Replay_Clip.mkv' }) -and "$made" -eq $trimmed -and -not (has 'before the mark')) "$made"
    check 'the file can be shown' ((named 'Show the exported file').Count -eq 1 -and (exact 'Saved'))
    shot 'player-clip'
    $probe = & $ffprobe -v error -count_frames -show_entries stream=codec_type,nb_read_frames -of json $trimmed | ConvertFrom-Json
    $pictures = [int]($probe.streams | Where-Object codec_type -eq 'video').nb_read_frames
    check 'it has exactly the marked pictures and both tracks' ($pictures -eq 392 -and (titles $trimmed) -eq 'Game,Microphone') "$pictures $(titles $trimmed)"
    check 'the original is unchanged and nothing is left over' ((Get-FileHash $clip).Hash -eq $original -and @(Get-ChildItem "$out\beta" -Filter '*.part').Count -eq 0)

    # MP4: the marked part with one merged track (the default), then everything with both tracks.
    press 'Format: MP4'
    check 'a free name is suggested' (wait-for { (value 'File name') -eq 'beta_2026-01-04_03-04-05_Replay_Clip_02' }) (value 'File name')
    check 'the expected result of a copy is shown' ((expected 'About *MB') -and (expected '720p, 60 fps, picture copied'))
    shot 'export-panel'
    (named 'File name')[0].SetFocus(); Start-Sleep -Milliseconds 300
    $from = position; key 0x20; key 0x25; Start-Sleep 1
    check 'the keys of the player rest while a name is typed' ((position) -eq $from -and (named 'Play').Count -eq 1)
    key 0x1B; Start-Sleep -Milliseconds 300
    check 'Esc first leaves the text field' ((named 'Done editing').Count -eq 1)
    fill 'File name' 'a/b'
    check 'a name that is not allowed is refused' (wait-for { (has 'cannot contain') -and -not (named 'Export now')[0].Current.IsEnabled })
    fill 'File name' 'beta_2026-01-04_03-04-05_Replay_Clip'
    check 'a name that is taken is refused' (wait-for { (has 'already a file with this name') -and -not (named 'Export now')[0].Current.IsEnabled })
    fill 'File name' 'my best.mp4'
    $made = @(export-now)
    $sharedClip = "$out\beta\my best.mp4"
    check 'the marked part is exported under the chosen name' ((wait-for { exact 'Exported: my best.mp4' }) -and "$made" -eq $sharedClip) "$made"
    $exported = @($made)
    check 'it has the marked pictures and one track' ($exported.Count -eq 1 -and (frames $exported[0]) -eq 392 -and @(streams $exported[0] 'audio').Count -eq 1)
    shot 'export-done'
    press 'Export again'
    check 'exporting again suggests the next name' (wait-for { (named 'Export now').Count -eq 1 -and (value 'File name') -eq 'beta_2026-01-04_03-04-05_Replay_Clip_02' }) (value 'File name')
    press 'Save: Uncut'
    press 'Sound tracks: Separate'
    check 'the whole recording gets its own name' (wait-for { (value 'File name') -eq 'beta_2026-01-04_03-04-05_Replay' }) (value 'File name')
    $made = @(export-now)
    $shared = "$out\beta\beta_2026-01-04_03-04-05_Replay.mp4"
    check 'the whole recording is exported' ((wait-for { exact 'Exported: beta_2026-01-04_03-04-05_Replay.mp4' }) -and "$made" -eq $shared) "$made"
    check 'it has all pictures and both tracks' ((frames $shared) -eq 1200 -and @(streams $shared 'audio').Count -eq 2)
    check 'exporting leaves the original unchanged' ((Get-FileHash $clip).Hash -eq $original -and @(Get-ChildItem "$out\beta" -Filter '*.part').Count -eq 0)
    # A size limit: the 20 s need far more than 2 MB as they are.
    press 'Largest size: 10 MB'
    check 'a size can be picked' (wait-for { (chosen 'Largest size: 10 MB') -and (named 'Largest size in MB').Count -eq 0 })
    press 'Largest size: Other'
    [void](wait-for { (named 'Largest size in MB').Count -eq 1 })
    fill 'Largest size in MB' '0'
    check 'an impossible size is refused' (wait-for { (has 'must be a number of MB') -and -not (named 'Export now')[0].Current.IsEnabled })
    fill 'Largest size in MB' '2'
    check 'the expected result of a size is shown' (expected 'At most 2 MB*')
    shot 'export-size'
    $made = @(export-now 60)
    $small = "$out\beta\beta_2026-01-04_03-04-05_Replay_02.mp4"
    check 'an export within a size is saved' ((wait-for { exact 'Exported: beta_2026-01-04_03-04-05_Replay_02.mp4' }) -and "$made" -eq $small) "$made"
    $size = (Get-Item $small).Length
    check 'it keeps the size and uses it' ($size -le 2000000 -and $size -gt 1600000) $size
    check 'it has all pictures and both tracks too' ((frames $small) -eq 1200 -and @(streams $small 'audio').Count -eq 2)
    press 'Largest size: No limit'
    press 'Picture: 480p'
    check 'the expected result of a picture size is shown' ((expected 'Roughly *MB') -and (expected '*480p, 60 fps*'))
    $made = @(export-now 60)
    check 'an export with a picture size is saved' ($made.Count -eq 1 -and (wait-for { has 'long, 480p' })) "$made"
    if ($made.Count) { Remove-Item $made }
    press 'Picture: Automatic'
    Remove-Item (@($shared, $small) + $exported)

    # The export button stands in while the options are not shown.
    check 'no second export button beside the options' ((named 'Export').Count -eq 0)
    press 'Details'
    check 'the details are a tab while editing' (wait-for { (has "Name: $clipName.mkv") -and (named 'Export').Count -eq 1 -and (named 'Export now').Count -eq 0 })
    press 'Export'
    check 'Export shows the options again' (wait-for { (named 'Export now').Count -eq 1 -and (named 'Export').Count -eq 0 })
    press 'Hide the side panel'
    [void](wait-for { (named 'Export now').Count -eq 0 })
    press 'Export'
    check 'also from a hidden panel' (wait-for { (named 'Export now').Count -eq 1 })

    # Levels of the tracks.
    press 'Save: Clip'
    press 'Sound tracks: Merged'
    press 'Format: MKV, original'
    (slider 'Game level').SetValue(50)
    check 'a level is set and shown' (wait-for { (level 'Game') -eq 50 -and (level 'Microphone') -eq 100 })
    shot 'editor-levels'
    $made = @(export-now)
    $range = '-ss', '5.5', '-t', '6.52'
    if ($made.Count -eq 1) {
        $quieter = (loudness $clip 0 $range) - (loudness $made[0] 0)
        check 'the game is about 6 dB quieter in the file' ([Math]::Abs($quieter - 6.02) -lt 1.5) $quieter
        $copy = packets $made[0] 1
        check 'the microphone is copied byte for byte' ($copy.Length -gt 1000 -and (packets $clip 1).Contains($copy) -and (titles $made[0]) -eq 'Game,Microphone') (titles $made[0])
        Remove-Item $made
    } else { check 'an export with a changed level is saved' $false "$made" }
    press 'Mute Game'
    check 'a track can be muted' (wait-for { (named 'Unmute Game').Count -eq 1 })
    $made = @(export-now)
    check 'a muted track is left out of the file' ($made.Count -eq 1 -and (titles $made[0]) -eq 'Microphone') "$made"
    if ($made.Count) { Remove-Item $made }
    press 'Unmute Game'
    (slider 'Game level').SetValue(50)
    press 'Combine tracks'
    check 'the tracks can be combined' (wait-for { (named 'All sound level').Count -eq 1 -and (level 'All sound') -eq 100 })
    (slider 'All sound level').SetValue(50)
    [void](wait-for { (level 'All sound') -eq 50 })
    press 'Separate tracks'
    check 'combined levels keep their difference' (wait-for { (level 'Game') -eq 25 -and (level 'Microphone') -eq 50 }) "$(level 'Game') $(level 'Microphone')"
    (slider 'Game level').SetValue(100); (slider 'Microphone level').SetValue(100)
    press 'Format: MP4'

    # Fullscreen.
    function window-size { $r = New-Object AP.W+RECT; [void][AP.W]::GetWindowRect($app.MainWindowHandle, [ref]$r); "$($r.R - $r.L)x$($r.B - $r.T)" }
    $windowed = window-size
    tap 0x46
    check 'the F key goes fullscreen' (wait-for { (named 'Leave fullscreen').Count -eq 1 -and (named 'Back to library').Count -eq 0 -and (named 'Position').Count -eq 1 -and (window-size) -ne $windowed }) (window-size)
    shot 'fullscreen'
    tap 0x46
    check 'and back' (wait-for { (named 'Fullscreen').Count -eq 1 -and (named 'Back to library').Count -eq 1 -and (window-size) -eq $windowed }) "$windowed $(window-size)"
    press 'Fullscreen'
    [void](wait-for { (named 'Leave fullscreen').Count -eq 1 })
    key 0x1B
    check 'Esc leaves fullscreen only' (wait-for { (named 'Fullscreen').Count -eq 1 -and (named 'Done editing').Count -eq 1 })

    unfocus; key 0x1B
    check 'Esc leaves editing, not the player' (wait-for { (named 'Edit').Count -eq 1 -and (named 'Export now').Count -eq 0 -and (named 'Position').Count -eq 1 })
    press 'Edit'
    check 'the marks are kept' (part-is 5.5 12.0167) (part-values)
    clear-parts
    check 'marks can be cleared' (wait-for { (part-count) -eq 0 -and (has 'No parts marked') })
    press 'Done editing'
    [void](wait-for { (named 'Edit').Count -eq 1 })
    go 3
    tap 0x49
    check 'I starts editing and sets the start' ((wait-for { (named 'Done editing').Count -eq 1 }) -and (part-is 3 ((slider 'Position').Current.Maximum))) (part-values)
    clear-parts; press 'Done editing'
    [void](wait-for { (named 'Edit').Count -eq 1 })
    go 9
    tap 0x4F
    check 'O starts editing and sets the end' ((wait-for { (named 'Done editing').Count -eq 1 }) -and (part-is 0 9)) (part-values)

    # Several parts.
    clear-parts
    go 2; press 'Start here'; go 4; press 'End here'
    press 'New part'
    check 'a new part inside another is refused' (wait-for { has 'There is a part here already' })
    go 6; tap 0x4E; [void](wait-for { (part-count) -eq 2 }); go 7; press 'End here'
    check 'a second part can be marked' ((part-count) -eq 2 -and (part-is 6 7)) (part-values)
    go 6.5; tap 0x53
    check 'a part can be split' (wait-for { (part-count) -eq 3 -and (part-is 6.5 7) }) (part-values)
    tap 0x2E
    check 'a part can be removed' (wait-for { (part-count) -eq 2 -and (part-is 6 6.4833) }) (part-values)
    (slider 'End of the part').SetValue(7.255)
    check 'an end goes to the picture at its place' ((part-is 6 7.2667) -and (wait-for { [Math]::Abs((position) - 7.255) -lt 0.05 })) (part-values)
    check 'the timeline starts with everything' (-not (named 'Zoom out')[0].Current.IsEnabled)
    press 'Zoom in'
    check 'the timeline can be zoomed' (wait-for { (named 'Zoom out')[0].Current.IsEnabled })
    press 'Show the whole recording'
    $fitted = wait-for { -not (named 'Zoom out')[0].Current.IsEnabled }
    tap 0xBB
    $keyed = wait-for { (named 'Zoom out')[0].Current.IsEnabled }
    tap 0x30
    check 'and with the keys' ($fitted -and $keyed -and (wait-for { -not (named 'Zoom out')[0].Current.IsEnabled }))
    press 'Zoom in'
    Start-Sleep 1
    shot 'editor'
    press 'Repeat the part'
    $places = 1..12 | ForEach-Object { Start-Sleep -Milliseconds 300; position }
    $back = @(1..11 | Where-Object { $places[$_] -lt $places[$_ - 1] }).Count
    check 'the part plays in a loop' ($back -ge 2 -and -not ($places | Where-Object { $_ -lt 5.95 -or $_ -gt 7.4 })) "$places"
    press 'Stop repeating'; press 'Pause'; [void](wait-for { (named 'Play').Count -eq 1 })

    press 'Format: MKV, original'
    press 'Save: Stitched'
    check 'the expected result of joined parts is shown' ((expected 'picture copied') -and (has '0:03 in total'))
    $made = @(export-now)
    $counts = "$($made | ForEach-Object { frames $_ })"
    check 'the parts are saved joined' ($made.Count -eq 1 -and $counts -eq '198' -and (wait-for { exact "Exported: $(Split-Path $made[0] -Leaf)" })) "$made $counts"
    if ($made.Count) { Remove-Item $made }
    press 'Save: Clips'
    $made = @(export-now)
    $counts = "$($made | ForEach-Object { frames $_ })"
    check 'the parts are saved in a file each' ($made.Count -eq 2 -and $counts -eq '121 77') "$made $counts"
    if ($made.Count) { Remove-Item $made }
    press 'Format: MP4'
    $made = @(export-now)
    $counts = "$($made | ForEach-Object { frames $_ })"
    check 'MP4 files of the parts have the marked pictures too' ($made.Count -eq 2 -and $counts -eq '121 77') "$made $counts"
    if ($made.Count) { Remove-Item $made }
    press 'Settings: Per part'
    press (row 1); press 'Format: MKV, original'
    press (row 2); [void](wait-for { chosen 'Format: MP4' })
    check 'each part has its own settings' ((chosen 'Format: MP4') -and (has 'MKV * original') -and (has 'MP4 * No limit'))
    fill 'File name of part 1' 'one'; fill 'File name of part 2' 'one'
    check 'the same name twice is refused' (wait-for { (has 'Two files have the same name') -and -not (named 'Export now')[0].Current.IsEnabled })
    fill 'File name of part 2' 'two'
    [void](wait-for { (named 'Export now')[0].Current.IsEnabled })
    shot 'clips'
    $made = @(export-now)
    $names = "$($made | ForEach-Object { Split-Path $_ -Leaf })"
    $counts = "$($made | ForEach-Object { frames $_ })"
    check 'clips get their own names and types' ($names -eq 'one.mkv two.mp4' -and $counts -eq '121 77') "$names $counts"
    # The card tells only the first name to UI Automation.
    check 'the saved files are listed' (wait-for { exact 'Exported: one.mkv' })
    shot 'clips-saved'
    if ($made.Count) { Remove-Item $made }
    press (row 1); press 'Use for all parts'
    press (row 2)
    check 'settings can be used for all parts' (wait-for { chosen 'Format: MKV, original' })
    press 'Settings: Same for all'
    press 'Format: MP4'

    $from = (slider 'Start of the part').Current.Value
    press (row 1); [void](wait-for { [Math]::Abs((position) - 2) -lt 0.1 }); press (row 2); [void](wait-for { [Math]::Abs((position) - 6) -lt 0.1 })
    $from = (slider 'Start of the part').Current.Value
    drag 'Start of the part' -60
    $moved = (slider 'Start of the part').Current.Value
    check 'an end can be dragged' ((wait-for { [Math]::Abs((position) - (slider 'Start of the part').Current.Value) -lt 0.05 }) -and $moved -lt $from - 0.5 -and $moved -gt $from - 5) "$from $moved"
    clear-parts
    go 9; press 'End here'
    (slider 'Position').SetValue(15); [void](wait-for { [Math]::Abs((position) - 15) -lt 0.1 })
    press 'Play'
    [void](wait-for { (position) -gt 15.3 })
    [void][AP.W]::ShowWindow($app.MainWindowHandle, 6)
    Start-Sleep 2
    [void][AP.W]::ShowWindow($app.MainWindowHandle, 9)
    check 'minimising pauses' ((wait-for { (named 'Play').Count -eq 1 }) -and (position) -lt 18) (position)
    press 'Play'
    check 'it stops at the end' (wait-for { (named 'Play').Count -eq 1 -and (has '0:20 / 0:20') })
    press 'Play'
    check 'playing again starts over' (wait-for { (named 'Pause').Count -eq 1 -and (position) -lt 5 })
    unfocus; key 0x1B; [void](wait-for { (named 'Edit').Count -eq 1 })
    key 0x1B
    check 'leaving the player shows the clip and releases the file' (wait-for { (has '3 files') -and (has '* Clip * MB') -and -not (has 'in use') })
    press 'Edits'
    check 'a clip says where it comes from' (wait-for { has 'From replay, * 03:04' })
    press 'beta'
    focus $clipName; key 0x45
    check 'the E key opens the editing mode' (wait-for { (named 'Done editing').Count -eq 1 })
    press 'Back to library'
    [void](wait-for { (named $clipName).Count -eq 1 })
    context $clipName; press 'Export...'
    check 'the menu opens the export options' (wait-for { (named 'Export now').Count -eq 1 -and (named 'Done editing').Count -eq 1 })
    press 'Back to library'
    [void](wait-for { (has '3 files') -and -not (has 'in use') })
    context $clipName; press 'Info'
    check 'the info describes picture, video and sound' (wait-for { (has 'Picture: 1280 * 720 at 60 fps') -and (has 'Video: H.264, * Mbit/s average') -and (has 'Sound: Game, Microphone') -and (has 'Length: 0:20') })
    shot 'info-video'
    press 'Close'
    $trimmedName = [IO.Path]::GetFileNameWithoutExtension($trimmed)
    context $trimmedName; press 'Open the recording'
    check 'a clip leads to its recording' (wait-for { has "Name: $clipName.mkv" })
    press 'Back to library'; [void](wait-for { (named $clipName).Count -eq 1 -and -not (has 'in use') })
    press 'Select'; press $clipName; press $trimmedName
    press 'Export'
    [void](wait-for { has 'Export 2 videos as MP4' }); shot 'export-files'
    fill 'Largest size of each file (MB)' 'x'; press 'Export MP4'
    check 'a size that is no number is refused' (wait-for { has 'must be a number of MB' })
    fill 'Largest size of each file (MB)' ''; press 'Export MP4'
    check 'several files are exported' (wait-for { has 'Saved 2 files. Together they have' } 30)
    $made = @(Get-ChildItem "$out\beta" -Filter '*.mp4' | ForEach-Object FullName)
    check 'each has all its pictures' ("$($made | ForEach-Object { frames $_ } | Sort-Object)" -eq '392 1200') "$made"
    shot 'exported-files'
    Remove-Item $made
    Copy-Item $clip "$work\spare.mkv"
    Remove-Item $clip, $trimmed, "$clip.latch" -ErrorAction SilentlyContinue
    [IO.File]::WriteAllBytes("$out\beta\broken.mkv", (New-Object byte[] 2048))
    press 'Refresh'
    press 'broken'
    check 'a damaged file is reported' (wait-for { has 'This file cannot be played' })
    check 'it cannot be edited' (-not (named 'Edit')[0].Current.IsEnabled)
    shot 'player-broken'
    press 'Back to library'
    Remove-Item "$out\beta\broken.mkv"
    press 'Refresh'
    [void](wait-for { has '1 file *' })

    # A recording in another format than H.264, which an MP4 changes unless told otherwise.
    $hevc = "$out\beta\beta_2026-01-06_03-04-05_Replay.mkv"; $hevcName = [IO.Path]::GetFileNameWithoutExtension($hevc)
    & $ffmpeg -v error -i "$work\spare.mkv" -t 6 -map 0 -c:a copy -c:v hevc_nvenc -preset p4 -tune ll -bf 0 -g 120 $hevc
    $pictures = frames $hevc
    function video-format([string]$file) { (& $ffprobe -v error -select_streams v -show_entries stream=codec_name,codec_tag_string -of csv=p=0 $file) -join '' }
    press 'Refresh'; [void](wait-for { (named $hevcName).Count -eq 1 })
    focus $hevcName; key 0x58
    check 'an HEVC recording is offered as H.264' (wait-for { (named 'Export now').Count -eq 1 -and (chosen 'Video: H.264') -and (has 'The recording is HEVC') })
    [void](wait-for { has 'Roughly * MB' }); shot 'export-hevc'
    $made = export-now
    check 'its MP4 is H.264 with all pictures' ((video-format "$made") -like 'h264,*' -and (frames "$made") -eq $pictures) "$made $(video-format "$made") $(frames "$made") of $pictures"
    press 'Export again'; [void](wait-for { (named 'Export now').Count -eq 1 })
    press 'Video: HEVC, original'
    check 'keeping HEVC is a copy' (wait-for { has 'picture copied' })
    $copy = export-now
    check 'the copy is HEVC as Apple players want it' ((video-format "$copy") -eq 'hevc,hvc1' -and (frames "$copy") -eq $pictures) "$copy $(video-format "$copy") $(frames "$copy") of $pictures"
    press 'Back to library'; [void](wait-for { -not (has 'in use') })
    Remove-Item $hevc, "$made", "$copy", "$hevc.latch" -ErrorAction SilentlyContinue
    press 'Refresh'; [void](wait-for { has '1 file *' })

    # Projects: the edit of a recording is kept in a file beside it.
    $source = "$out\beta\beta_2026-01-05_03-04-05_Replay.mkv"; $sourceName = [IO.Path]::GetFileNameWithoutExtension($source)
    $moved = "$out\beta\Moved clip.mkv"
    function stored([string]$file) { try { Get-Content -LiteralPath "$file.latch" -Raw | ConvertFrom-Json } catch { $null } }
    function to-library { press 'Back to library'; [void](wait-for { (named 'Done editing').Count -eq 0 -and -not (has 'in use') }) }
    Copy-Item "$work\spare.mkv" $source
    press 'Refresh'
    press $sourceName
    [void](wait-for { (named 'Pause').Count -eq 1 -and (position) -gt 1 })
    press 'Pause'; [void](wait-for { (named 'Play').Count -eq 1 })
    check 'a recording that was only played has no project' (-not (Test-Path "$source.latch"))
    press 'Edit'
    check 'while it is edited it has one, so that the storage limit keeps it' (wait-for { Test-Path "$source.latch" })
    press 'Done editing'
    check 'without a change nothing is left of it' (wait-for { -not (Test-Path "$source.latch") })
    press 'Edit'
    go 2; press 'Start here'; go 4; press 'End here'
    go 6; tap 0x4E; [void](wait-for { (part-count) -eq 2 }); go 7; press 'End here'
    (slider 'Game level').SetValue(50)
    check 'the edit is saved by itself beside the recording' (wait-for { $p = stored $source; @($p.edit.parts).Count -eq 2 -and [Math]::Abs($p.edit.parts[0].first - 2000000) -lt 100000 -and $p.edit.levels[0].level -eq 0.5 })
    to-library
    focus $sourceName; key 0x45
    check 'opening the recording again brings back parts and levels' (wait-for { (named 'Done editing').Count -eq 1 -and (part-count) -eq 2 -and (level 'Game') -eq 50 })
    to-library
    press 'Projects'
    check 'the library lists the project with its recording' (wait-for { (has '1 project') -and (named $sourceName).Count -eq 1 -and (has "beta * $sourceName") -and (has '2 parts * changed ') })
    check 'projects cannot be selected' ((named 'Select').Count -eq 0)
    shot 'projects'
    press 'Details'
    check 'the projects have columns too' (wait-for { (named 'Name').Count -and (named 'Changed').Count -and (has 'Recording') -and (has 'Parts') })
    shot 'projects-details'
    press 'By date'
    press $sourceName
    check 'a click on a project continues the editing' (wait-for { (named 'Done editing').Count -eq 1 -and (part-count) -eq 2 })
    to-library
    press 'Projects'
    context $sourceName; press 'Rename'
    fill 'New name' 'Best fight'; press 'Rename file'
    check 'a project gets its own name and the recording keeps its name' (wait-for { (stored $source).name -eq 'Best fight' -and (named 'Best fight').Count -eq 1 -and (Test-Path $source) })
    press 'All videos'
    focus $sourceName; key 0x71
    [void](wait-for { (named 'New name').Count -eq 1 })
    fill 'New name' 'Moved clip'; press 'Rename file'
    check 'renaming the recording takes its project along' (wait-for { (Test-Path $moved) -and (Test-Path "$moved.latch") -and -not (Test-Path "$source.latch") })
    context 'Moved clip'; press 'Delete'
    # The sidebar row "Projects" does not count.
    check 'deleting a recording tells about its project' (wait-for { (has 'Move to the Recycle Bin?') -and @(elements | Where-Object { $_.Current.Name -like '*project*' -and $_.Current.Name -ne 'Projects' }).Count })
    press 'Move to Recycle Bin'
    check 'the project stays without its recording' ((wait-for { -not (Test-Path $moved) }) -and (Test-Path "$moved.latch"))
    press 'Projects'
    check 'it says that the recording is missing' (wait-for { (has 'Recording missing') -and (named 'Best fight').Count -eq 1 })
    press 'Best fight'
    check 'a click on it stays in the library and explains' ((wait-for { has 'is missing' }) -and (named 'Done editing').Count -eq 0 -and (named 'Best fight').Count -eq 1)
    Copy-Item "$work\spare.mkv" $moved
    context 'Best fight'; press 'Delete project'
    check 'deleting a project asks first' ((wait-for { has 'Delete the project?' }) -and (Test-Path "$moved.latch"))
    press 'Move to Recycle Bin'
    check 'only the project is deleted' ((wait-for { -not (Test-Path "$moved.latch") -and (has 'No projects yet') }) -and (Test-Path $moved))
    Remove-Item $moved, "$work\spare.mkv"
    press 'All videos'
    press 'Refresh'
    [void](wait-for { has '3 files' })

    $before = (send '--status').status.encoded_frames
    [void]$app.CloseMainWindow()
    check 'closing the window exits the app' ($app.WaitForExit(5000))
    Start-Sleep 1
    $after = send '--status'
    check 'capture continues after the app closed' ($after.status.capturing -and $after.status.encoded_frames -gt $before)

    [void](send '--shutdown'); [void]$eng.WaitForExit(10000)
    $app = Start-Process $exe -PassThru
    check 'library works without the engine' (wait-for { (has '3 files') -and (has 'Latch is not running') })
    enlarge
    press 'Settings'
    press 'Notifications'
    check 'settings are disabled without the engine' ((wait-for { has 'Latch is not running. Start it to change these settings.' }) -and -not (named 'Show notifications')[0].Current.IsEnabled)
    press 'General'
    check 'the page offers to start it' ((named 'Start Latch').Count -eq 2)
    # The library of a folder that is gone; without an engine the settings file can be written here.
    $settingsFile = "$work\appdata\Latch\config.json"; $settingsText = [IO.File]::ReadAllText($settingsFile)
    $changed = $settingsText | ConvertFrom-Json; $changed.output_directory = "$out\gone"
    [IO.File]::WriteAllText($settingsFile, ($changed | ConvertTo-Json -Depth 9))
    press 'Library'; press 'Refresh'
    check 'a missing library folder is told' (wait-for { (has 'The library folder is missing') -and (named 'Storage settings').Count -eq 1 })
    shot 'folder-missing'
    [IO.File]::WriteAllText($settingsFile, $settingsText)
    press 'Try again'
    check 'it is back when the folder is' (wait-for { has '3 files' })
    press 'Settings'; [void](wait-for { (named 'Start the engine when this app opens').Count -eq 1 })
    shot 'offline'
    check 'no text has a gap without the engine' (-not (has 'Opens with .'))
    check 'turned off, the app starts no engine' (-not (Test-Path $engineLog))
    $eng = start-engine
    check 'the app reconnects to a new engine' (wait-for { (has 'Not capturing') -and (named 'Start the engine when this app opens')[0].Current.IsEnabled })
    press 'Start the engine when this app opens'
    [void](wait-for { (saved).start_engine_with_app })
    [void](send '--shutdown'); [void]$eng.WaitForExit(10000)
    [void](wait-for { has 'Latch is not running' }); Start-Sleep 3
    check 'an engine that was exited stays off' ((has 'Latch is not running') -and -not (Test-Path $engineLog))
    Start-Process $exe -Wait
    check 'opening the app again starts the engine' ((wait-for { has 'Not capturing' } 15) -and (Test-Path $engineLog))
    [void](send '--shutdown'); [void](wait-for { has 'Latch is not running' })
    [void]$app.CloseMainWindow(); [void]$app.WaitForExit(5000)
    $app = Start-Process $exe -PassThru
    check 'opening the app starts the engine' (wait-for { has 'Not capturing' } 15)

    # Last, because it replaces the shortcuts of this test. The engine registers them for real, so the
    # keys are given up at once; the check is of what is stored, as another program may own one.
    function keys { $k = (saved).hotkeys; "$($k.save_replay) $($k.toggle_recording) $($k.toggle_replay) $($k.toggle_sidebar) $($k.screenshot) $($k.push_to_talk)" }
    enlarge 700
    press 'Settings'
    open-page 'Shortcuts' 'Ctrl+Alt preset'
    $own = keys
    press 'Ctrl+Alt preset'
    check 'own shortcuts are not replaced without a question' ((wait-for { has 'Replace your own shortcuts?' }) -and (keys) -eq $own)
    press 'Cancel'
    check 'cancel keeps them' ((wait-for { -not (has 'Replace your own shortcuts?') }) -and (keys) -eq $own)
    press 'Ctrl+Alt preset'
    [void](wait-for { has 'Replace your own shortcuts?' })
    press 'Replace'
    check 'the Ctrl+Alt shortcuts are stored, push to talk stays' (wait-for { (keys) -eq 'Ctrl+Alt+S Ctrl+Alt+C Ctrl+Alt+B Ctrl+Alt+Z Ctrl+Alt+X B' }) (keys)
    check 'then they cannot be set again' (wait-for { -not (named 'Ctrl+Alt preset')[0].Current.IsEnabled })
    press 'Reset Shortcuts to defaults'
    check 'an own push to talk key is not reset without a question' ((wait-for { has 'Reset Shortcuts to defaults?' }) -and (keys) -like '* B')
    press 'Reset'
    check 'a reset brings back the default shortcuts, push to talk too' (wait-for { (keys) -eq 'Alt+F10 Alt+F9 Alt+Shift+F10 Alt+Z Alt+F1 V' }) (keys)
    check 'then there are no shortcuts to reset' (wait-for { -not (named 'Reset Shortcuts to defaults')[0].Current.IsEnabled })
    press 'Ctrl+Alt preset'
    check 'from the defaults to Ctrl+Alt without a question' (wait-for { (keys) -eq 'Ctrl+Alt+S Ctrl+Alt+C Ctrl+Alt+B Ctrl+Alt+Z Ctrl+Alt+X V' }) (keys)
    press 'Reset Shortcuts to defaults'
    check 'and back without a question' (wait-for { (keys) -eq 'Alt+F10 Alt+F9 Alt+Shift+F10 Alt+Z Alt+F1 V' }) (keys)
} finally {
    if ($app -and -not $app.HasExited) { Stop-Process -Id $app.Id -Force }
    if ($eng -and -not $eng.HasExited) { [void](send '--shutdown'); if (-not $eng.WaitForExit(10000)) { Stop-Process -Id $eng.Id -Force } }
    if ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:LATCH_PIPE) { [void](send '--shutdown') }   # started by the app
    if ($game -and -not $game.HasExited) { Stop-Process -Id $game.Id -Force }
    foreach ($item in binned) {
        # $R... holds the content, $I... the record; both belong to this script's own test file.
        $content = $item.Path; $record = Join-Path (Split-Path $content) ('$I' + (Split-Path $content -Leaf).Substring(2))
        Remove-Item -LiteralPath $content, $record -Force -ErrorAction SilentlyContinue
    }
    if ($null -eq $oldPipe) { Remove-Item Env:LATCH_PIPE -ErrorAction SilentlyContinue } else { $env:LATCH_PIPE = $oldPipe }
    $env:APPDATA = $oldAppdata
    if ($null -eq $oldNoVkRegister) { Remove-Item Env:LATCH_TEST_NO_VK_REGISTER -ErrorAction SilentlyContinue } else { $env:LATCH_TEST_NO_VK_REGISTER = $oldNoVkRegister }
    [void][AP.W]::SetThreadDpiAwarenessContext($oldThreadDpi)
}
if ($fail) { "FAILED: $fail"; exit 1 } else { 'ALL PASSED' }
