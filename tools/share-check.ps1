# Isolated check of sharing from the Latch app: contacts, the file a webhook gets, the MP4 made of a recording,
# warnings and the button of the export panel. Private pipe, settings and output folder; a server of its own on
# 127.0.0.1 stands in for Discord (needs python). It never presses "Copy for sharing", which would replace the
# clipboard, and adds webhooks only, as a chat link would open Discord. Opening the player plays a very quiet tone.
param([string]$Bin = 'target\debug')
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
Assert-NoLatchEngine
$oldPipe = $env:LATCH_PIPE; $oldAppdata = $env:APPDATA; $oldNoVkRegister = $env:LATCH_TEST_NO_VK_REGISTER; $oldShareUrl = $env:LATCH_SHARE_URL
$env:LATCH_PIPE = '\\.\pipe\latch-test-share'
$env:LATCH_TEST_NO_VK_REGISTER = '1'
if ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:LATCH_PIPE) { throw 'a share-check engine is already running' }
$work = "$root\artifacts\share"; Remove-Item $work -Recurse -Force -ErrorAction SilentlyContinue
$out = "$work\out"
New-Item -ItemType Directory -Force "$work\appdata\Latch", "$out\beta", "$work\requests" | Out-Null
$env:APPDATA = "$work\appdata"
@{ output_directory = $out; auto_capture = $false; notifications = $false; overlay_notifications = $false
   audio = @{ system = $true; microphone = $false }
   hotkeys = @{ save_replay = 'Ctrl+Alt+Shift+F13'; toggle_recording = 'Ctrl+Alt+Shift+F14'
                toggle_replay = 'Ctrl+Alt+Shift+F15'; toggle_sidebar = 'Ctrl+Alt+Shift+F16' } } |
    ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"

$stem = 'beta_2026-01-04_03-04-05_Replay'
$clip = "$out\beta\$stem.mkv"; $mp4 = "$out\beta\$stem.mp4"
& "$root\third_party\ffmpeg\bin\ffmpeg.exe" -v error -f lavfi -i 'testsrc2=s=640x360:r=60:d=6' -f lavfi -i 'sine=440:d=6' `
    -filter_complex '[1]volume=0.02[a]' -map 0:v -map '[a]' -c:v h264_nvenc -preset p4 -tune ll -profile:v high -bf 0 -pix_fmt yuv420p -g 120 -c:a aac $clip
if ($LASTEXITCODE -ne 0) { throw 'the test clip was not made' }
# Only its size matters: over what Discord takes.
$largeStem = 'beta_2026-01-01_03-04-05_Clip'
$stream = [IO.File]::Create("$out\beta\$largeStem.mp4"); $stream.SetLength(21MB); $stream.Dispose()

# Answers every POST with 200, or with 413 while the file "refuse" exists, and keeps what was sent.
@'
import http.server, os, sys

work = sys.argv[1]
count = 0


class Hook(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        global count
        body = self.rfile.read(int(self.headers["Content-Length"]))
        count += 1
        with open(os.path.join(work, "requests", "%d.path" % count), "w") as file:
            file.write(self.path)
        with open(os.path.join(work, "requests", "%d.body" % count), "wb") as file:
            file.write(body)
        self.send_response(413 if os.path.exists(os.path.join(work, "refuse")) else 200)
        self.send_header("Content-Length", "2")
        self.end_headers()
        self.wfile.write(b"{}")


server = http.server.HTTPServer(("127.0.0.1", 0), Hook)
with open(os.path.join(work, "port.new"), "w") as file:
    file.write(str(server.server_port))
os.replace(os.path.join(work, "port.new"), os.path.join(work, "port"))
server.serve_forever()
'@ | Set-Content -Encoding ascii "$work\server.py"

Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes
Add-Type -Namespace SH -Name W -MemberDefinition @"
[DllImport("user32.dll")] public static extern IntPtr SetThreadDpiAwarenessContext(IntPtr value);
[DllImport("user32.dll")] public static extern bool PostMessageW(IntPtr h, uint m, IntPtr w, IntPtr l);
[DllImport("user32.dll")] public static extern bool ScreenToClient(IntPtr h, ref POINT p);
public struct POINT { public int X,Y; }
"@
$oldThreadDpi = [SH.W]::SetThreadDpiAwarenessContext([IntPtr](-4))
$engine = "$root\$Bin\latch-engine.exe"; $exe = "$root\$Bin\latch.exe"
$script:fail = 0; $eng = $null; $app = $null; $server = $null
function check($name, $ok, $detail = '') { if ($ok) { "ok    $name" } else { $script:fail++; "FAIL  $name $detail" } }
# An engine that is still starting answers with an error on stderr, which must not end the script.
function send([string[]]$arguments) { $ErrorActionPreference = 'Continue'; & $engine @arguments 2>$null | Out-String | ConvertFrom-Json }
function wait-for([scriptblock]$condition, [int]$seconds = 10) {
    for ($i = 0; $i -lt $seconds * 5; $i++) { if (& $condition) { return $true }; Start-Sleep -Milliseconds 200 }
    return [bool](& $condition)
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
function press([string]$name) {
    $script:pattern = $null
    # The row of a list can be replaced between finding and pressing it.
    $ready = wait-for {
        $found = named $name
        if (-not $found.Count -or -not $found[0].Current.IsEnabled) { return $false }
        $found[0].TryGetCurrentPattern([Windows.Automation.InvokePattern]::Pattern, [ref]$script:pattern)
    }
    if (-not $ready) { throw "control '$name' is not available" }
    $script:pattern.Invoke()
}
function fill([string]$name, [string]$value) {
    [void](wait-for { $found = named $name; $found.Count -gt 0 -and $found[0].Current.IsEnabled })
    (named $name)[0].GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern).SetValue($value)
}
# A right click in the middle of a file, inside the window only, until its menu is open: the list is made anew
# after a refresh, and a click on a row that goes away is lost.
function context([string]$name, [int]$index = 0) {
    foreach ($try in 1..5) {
        $script:area = $null
        [void](wait-for { $found = named $name; if ($found.Count -gt $index) { try { $script:area = $found[$index].Current.BoundingRectangle } catch {} }; $null -ne $script:area })
        if ($null -eq $script:area) { break }
        right-click $script:area
        if (wait-for { (named 'Export...').Count -gt 0 } 2) { return }
    }
    throw "no menu for $name"
}
function right-click($area) {
    $point = New-Object SH.W+POINT; $point.X = $area.X + $area.Width / 2; $point.Y = $area.Y + $area.Height / 2
    [void][SH.W]::ScreenToClient($app.MainWindowHandle, [ref]$point)
    foreach ($step in @(0x200, 0), @(0x204, 2), @(0x205, 0)) {
        [void][SH.W]::PostMessageW($app.MainWindowHandle, $step[0], [IntPtr]$step[1], [IntPtr](($point.Y -shl 16) -bor $point.X))
        Start-Sleep -Milliseconds 100
    }
}
# A recording and its MP4 have the same name in the list: the title of the dialog tells which one it is.
function open-share([string]$file) {
    $name = [IO.Path]::GetFileNameWithoutExtension($file); $title = "Share $(Split-Path $file -Leaf)"
    [void](wait-for { (named $name).Count -gt 0 })
    foreach ($index in 0..((named $name).Count - 1)) {
        context $name $index; press 'Share...'
        if (wait-for { has $title } 3) { return }
        press 'Cancel'; [void](wait-for { (named 'Cancel').Count -eq 0 })
    }
    throw "no share dialog for $file"
}
function add-contact([string]$name, [string]$link) {
    if (-not (named 'Discord link').Count) { press 'Add friend or channel' }
    fill 'Name' $name; fill 'Discord link' $link; press 'Add contact'
}
function book { "$(Get-Content "$work\appdata\Latch\share.json" -Raw -ErrorAction SilentlyContinue)" }
function requests { @(Get-ChildItem "$work\requests" -Filter '*.body').Count }
# The request of this number went to the webhook and has the whole file.
function posted([int]$number, [string]$file) {
    if ((requests) -lt $number) { return $false }
    $latin = [Text.Encoding]::GetEncoding(28591)
    $body = $latin.GetString([IO.File]::ReadAllBytes("$work\requests\$number.body"))
    (Get-Content "$work\requests\$number.path" -Raw) -eq '/api/webhooks/123/test-token?wait=true' -and
        $body.Contains("filename=`"$(Split-Path $file -Leaf)`"") -and
        $body.IndexOf($latin.GetString([IO.File]::ReadAllBytes($file)), [StringComparison]::Ordinal) -ge 0
}
function videos { @(Get-ChildItem "$out\beta" -Filter '*.mp4' | Where-Object BaseName -ne $largeStem) }

try {
    $server = Start-Process python -ArgumentList '-I', "`"$work\server.py`"", "`"$work`"" -WindowStyle Hidden -PassThru -RedirectStandardError "$work\server.log" -RedirectStandardOutput "$work\server.out"
    if (-not (wait-for { Test-Path "$work\port" })) { throw 'the server did not start' }
    $env:LATCH_SHARE_URL = "http://127.0.0.1:$(Get-Content "$work\port" -Raw)/"
    $eng = Start-Process $engine -ArgumentList '--serve' -WindowStyle Hidden -PassThru -RedirectStandardError "$work\engine.err" -RedirectStandardOutput "$work\engine.out"
    if (-not (wait-for { (send '--status').ok })) { throw 'the engine did not start' }
    $app = Start-Process $exe -PassThru -RedirectStandardError "$work\app.err"
    check 'app opens and shows the library' (wait-for { has '2 files' })
    $original = (Get-FileHash $clip).Hash

    open-share "$out\beta\$largeStem.mp4"
    check 'an MP4 over the limit of Discord is warned about' (wait-for { has 'Discord takes at most' })
    check 'an MP4 has no size to choose' ((named 'Largest size for sharing (MB)').Count -eq 0)
    press 'Cancel'; [void](wait-for { (named 'Cancel').Count -eq 0 })

    open-share $clip
    check 'a recording is offered with a size, 20 MB at first' ((named 'Largest size for sharing (MB)')[0].GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern).Current.Value -eq '20')
    check 'a recording is not warned about' (-not (has 'Discord takes at most'))
    add-contact 'Test channel' 'https://example.com/hook'
    check 'a wrong link is refused' (wait-for { has 'not a link to a Discord' })
    add-contact 'Test channel' 'https://discord.com/api/webhooks/123/test-token'
    check 'a contact is added' (wait-for { (named 'Test channel').Count -eq 1 -and (named 'Remove Test channel').Count -eq 1 })
    check 'the list does not have the token in clear text' ((book) -like '*Test channel*' -and (book) -notlike '*test-token*') (book)

    press 'Test channel'
    check 'sharing a recording sends it' (wait-for { has 'Sent the file to Test channel.' } 30)
    check 'one request went to the webhook, with the whole MP4' ((requests) -eq 1 -and (videos).Count -eq 1 -and (posted 1 $mp4)) "$(requests) $(videos)"
    check 'the recording is unchanged' ((Get-FileHash $clip).Hash -eq $original)
    $made = (Get-Item $mp4 -ErrorAction SilentlyContinue).LastWriteTimeUtc
    press 'Refresh'; [void](wait-for { has '3 files' })

    open-share $clip
    press 'Test channel'
    check 'sharing it again uses the same MP4' ((wait-for { (requests) -eq 2 } 30) -and (videos).Count -eq 1 -and (Get-Item $mp4).LastWriteTimeUtc -eq $made -and (posted 2 $mp4)) "$(requests) $(videos)"
    [void](wait-for { has 'Sent the file to Test channel.' })

    $sent = (Get-FileHash $mp4).Hash
    open-share $mp4
    press 'Test channel'
    check 'an MP4 is sent byte for byte' ((wait-for { (requests) -eq 3 } 30) -and (posted 3 $mp4) -and (videos).Count -eq 1 -and (Get-FileHash $mp4).Hash -eq $sent) "$(requests) $(videos)"
    [void](wait-for { has 'Sent the file to Test channel.' })

    New-Item -ItemType File "$work\refuse" | Out-Null
    open-share $mp4
    press 'Test channel'
    check 'a file Discord refuses as too large is explained' (wait-for { has 'too large for this channel' } 30)
    Remove-Item "$work\refuse"

    open-share $mp4
    press 'Remove Test channel'
    check 'removing a contact empties the list' (wait-for { (named 'Test channel').Count -eq 0 -and (book) -notlike '*Test channel*' }) (book)
    press 'Cancel'; [void](wait-for { (named 'Cancel').Count -eq 0 })

    Remove-Item $mp4
    press 'Refresh'; [void](wait-for { has '2 files' })
    context $stem; press 'Export...'
    press 'Export now'
    [void](wait-for { (named 'Export again').Count -eq 1 } 30)
    press 'Share the exported file'
    $exported = @(videos)
    check 'the export panel shares the new file' ($exported.Count -eq 1 -and (wait-for { has "Share $($exported[0].Name)" })) "$exported"
    press 'Cancel'
    check 'nothing more was sent' ((requests) -eq 4) (requests)
} finally {
    if ($app -and -not $app.HasExited) { Stop-Process -Id $app.Id -Force }
    if ($eng -and -not $eng.HasExited) { [void](send '--shutdown'); if (-not $eng.WaitForExit(10000)) { Stop-Process -Id $eng.Id -Force } }
    if ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:LATCH_PIPE) { [void](send '--shutdown') }   # started by the app
    if ($server -and -not $server.HasExited) { Stop-Process -Id $server.Id -Force }
    if ($null -eq $oldPipe) { Remove-Item Env:LATCH_PIPE -ErrorAction SilentlyContinue } else { $env:LATCH_PIPE = $oldPipe }
    $env:APPDATA = $oldAppdata
    if ($null -eq $oldNoVkRegister) { Remove-Item Env:LATCH_TEST_NO_VK_REGISTER -ErrorAction SilentlyContinue } else { $env:LATCH_TEST_NO_VK_REGISTER = $oldNoVkRegister }
    if ($null -eq $oldShareUrl) { Remove-Item Env:LATCH_SHARE_URL -ErrorAction SilentlyContinue } else { $env:LATCH_SHARE_URL = $oldShareUrl }
    [void][SH.W]::SetThreadDpiAwarenessContext($oldThreadDpi)
}
if ($fail) { "FAILED: $fail"; exit 1 } else { 'ALL PASSED' }
