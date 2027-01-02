# Isolated check of sharing from the Latch app: connecting through the sign-in, webhook links, the page Integrations,
# the file a webhook gets, the MP4 made of a recording, several destinations, refusals and removing. Private pipe,
# settings and output folder; a server of its own on 127.0.0.1 stands in for Discord and this script for the browser
# (needs python). It never copies, which would replace the clipboard. Opening the player plays a very quiet tone.
# Needs a build with LATCH_DISCORD_APP_ID set to any number; -Public is for one without, as others get it: nothing may
# start the sign-in there, and everything else works with webhook links.
param([string]$Bin = 'target\debug', [switch]$Public)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot; Set-Location $root
. "$root\tools\env.ps1"
Assert-NoLatchEngine
$oldPipe = $env:LATCH_PIPE; $oldAppdata = $env:APPDATA; $oldNoVkRegister = $env:LATCH_TEST_NO_VK_REGISTER; $oldShareUrl = $env:LATCH_SHARE_URL; $oldSignIn = $env:LATCH_SHARE_SIGNIN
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
                toggle_replay = 'Ctrl+Alt+Shift+F15'; toggle_monitor = 'Ctrl+Alt+Shift+F19'; toggle_sidebar = 'Ctrl+Alt+Shift+F16' } } |
    ConvertTo-Json -Depth 4 | Set-Content -Encoding ascii "$work\appdata\Latch\config.json"

$stem = 'beta_2026-01-04_03-04-05_Replay'
$clip = "$out\beta\$stem.mkv"; $mp4 = "$out\beta\$stem.mp4"
& "$root\third_party\ffmpeg\bin\ffmpeg.exe" -v error -f lavfi -i 'testsrc2=s=640x360:r=60:d=6' -f lavfi -i 'sine=440:d=6' `
    -filter_complex '[1]volume=0.02[a]' -map 0:v -map '[a]' -c:v h264_nvenc -preset p4 -tune ll -profile:v high -bf 0 -pix_fmt yuv420p -g 120 -c:a aac $clip
if ($LASTEXITCODE -ne 0) { throw 'the test clip was not made' }
# Only its size matters: over what Discord takes.
$largeStem = 'beta_2026-01-01_03-04-05_Clip'
$stream = [IO.File]::Create("$out\beta\$largeStem.mp4"); $stream.SetLength(21MB); $stream.Dispose()

# Webhooks answer with 200, or with 413 while the file "refuse" exists and 404 while "gone" does. Files that arrive are
# kept and all other requests are written to a list. The sign-in gives a webhook if the verifier fits the challenge.
@'
import base64, hashlib, http.server, json, os, sys, urllib.parse

work = sys.argv[1]
count = 0


class Hook(http.server.BaseHTTPRequestHandler):
    def there(self, name):
        return os.path.exists(os.path.join(work, name))

    def answer(self, status, value):
        body = b"" if value is None else json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def note(self):
        with open(os.path.join(work, "log"), "a") as file:
            file.write("%s %s\n" % (self.command, self.path))

    def do_GET(self):
        self.note()
        self.answer(404 if self.there("gone") else 200, {})

    def do_DELETE(self):
        self.note()
        self.answer(204, None)

    def sign_in(self, body):
        self.note()
        form = dict(urllib.parse.parse_qsl(body.decode()))
        with open(os.path.join(work, "challenge")) as file:
            challenge = file.read().strip()
        digest = hashlib.sha256(form["code_verifier"].encode()).digest()
        good = base64.urlsafe_b64encode(digest).rstrip(b"=").decode() == challenge
        if not good or form["code"] != "test-code" or "client_secret" in form:
            return self.answer(400, {"error": "invalid_grant"})
        hook = {"id": "123", "token": "test-token", "channel_id": "77", "name": "Latch"}
        self.answer(200, {"access_token": "test-access", "refresh_token": "test-refresh", "webhook": hook})

    def do_POST(self):
        global count
        body = self.rfile.read(int(self.headers["Content-Length"]))
        if "/webhooks/" not in self.path:
            return self.sign_in(body)
        count += 1
        with open(os.path.join(work, "requests", "%d.path" % count), "w") as file:
            file.write(self.path)
        with open(os.path.join(work, "requests", "%d.body" % count), "wb") as file:
            file.write(body)
        self.answer(413, {"code": 40005}) if self.there("refuse") else self.answer(200, {})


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
        $found[0].TryGetCurrentPattern([Windows.Automation.InvokePattern]::Pattern, [ref]$script:pattern) -or
            $found[0].TryGetCurrentPattern([Windows.Automation.TogglePattern]::Pattern, [ref]$script:pattern)
    }
    if (-not $ready) { throw "control '$name' is not available" }
    if ($script:pattern -is [Windows.Automation.TogglePattern]) { $script:pattern.Toggle() } else { $script:pattern.Invoke() }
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
# Clicks in the sidebar until the page is there.
function open-page([string]$name, [string]$there) {
    foreach ($try in 1..3) { press $name; if (wait-for { (named $there).Count -gt 0 } 3) { return } }
    throw "no page $name"
}
function rename([string]$name) { fill 'Destination name' $name; press 'Save'; [void](wait-for { (named "Rename $name").Count -eq 1 }) }
function get-status([string]$url) {
    try { [int](Invoke-WebRequest $url -UseBasicParsing -TimeoutSec 10).StatusCode } catch { [int]$_.Exception.Response.StatusCode }
}
# Presses the button that is off in every way there is: as a screen reader, with the mouse and with the keyboard.
function try-disabled {
    $button = (named 'Connect Discord')[0]
    foreach ($kind in [Windows.Automation.InvokePattern], [Windows.Automation.TogglePattern]) {
        $pattern = $null
        try { if ($button.TryGetCurrentPattern($kind::Pattern, [ref]$pattern)) { if ($pattern -is [Windows.Automation.InvokePattern]) { $pattern.Invoke() } else { $pattern.Toggle() } } } catch {}
    }
    $area = $button.Current.BoundingRectangle
    $point = New-Object SH.W+POINT; $point.X = $area.X + $area.Width / 2; $point.Y = $area.Y + $area.Height / 2
    [void][SH.W]::ScreenToClient($app.MainWindowHandle, [ref]$point)
    $place = [IntPtr](($point.Y -shl 16) -bor $point.X)
    foreach ($step in @(0x200, 0), @(0x201, 1), @(0x202, 0)) { [void][SH.W]::PostMessageW($app.MainWindowHandle, $step[0], [IntPtr]$step[1], $place); Start-Sleep -Milliseconds 100 }
    try { $button.SetFocus() } catch {}
    foreach ($key in 0x0D, 0x20) { foreach ($message in 0x100, 0x101) { [void][SH.W]::PostMessageW($app.MainWindowHandle, $message, [IntPtr]$key, [IntPtr]0) }; Start-Sleep -Milliseconds 200 }
    Start-Sleep -Seconds 1
}
# No address for the browser, no request and no port that waits for an answer.
function no-sign-in {
    $ports = [Net.NetworkInformation.IPGlobalProperties]::GetIPGlobalProperties().GetActiveTcpListeners() | Where-Object Port -in 47811, 47812, 47813
    -not (Test-Path "$work\signin") -and -not @((log) -like '*oauth2*').Count -and -not $ports -and -not (named 'Cancel').Count
}
function log { @(Get-Content "$work\log" -ErrorAction SilentlyContinue) }
function book { "$(Get-Content "$work\appdata\Latch\share.json" -Raw -ErrorAction SilentlyContinue)" }
function requests { @(Get-ChildItem "$work\requests" -Filter '*.body').Count }
# The request of this number went to the webhook and has the whole file.
function posted([int]$number, [string]$file, [string]$hook = '123/test-token') {
    if ((requests) -lt $number) { return $false }
    $latin = [Text.Encoding]::GetEncoding(28591)
    $body = $latin.GetString([IO.File]::ReadAllBytes("$work\requests\$number.body"))
    (Get-Content "$work\requests\$number.path" -Raw) -like "/api/*webhooks/$hook`?wait=true" -and
        $body.Contains("filename=`"$(Split-Path $file -Leaf)`"") -and $body.Contains('"allowed_mentions"') -and
        $body.IndexOf($latin.GetString([IO.File]::ReadAllBytes($file)), [StringComparison]::Ordinal) -ge 0
}
function videos { @(Get-ChildItem "$out\beta" -Filter '*.mp4' | Where-Object BaseName -ne $largeStem) }

try {
    $server = Start-Process python -ArgumentList '-I', "`"$work\server.py`"", "`"$work`"" -WindowStyle Hidden -PassThru -RedirectStandardError "$work\server.log" -RedirectStandardOutput "$work\server.out"
    if (-not (wait-for { Test-Path "$work\port" })) { throw 'the server did not start' }
    $env:LATCH_SHARE_URL = "http://127.0.0.1:$(Get-Content "$work\port" -Raw)/"
    $env:LATCH_SHARE_SIGNIN = "$work\signin"
    $eng = Start-Process $engine -ArgumentList '--serve' -WindowStyle Hidden -PassThru -RedirectStandardError "$work\engine.err" -RedirectStandardOutput "$work\engine.out"
    if (-not (wait-for { (send '--status').ok })) { throw 'the engine did not start' }
    $app = Start-Process $exe -PassThru -RedirectStandardError "$work\app.err"
    check 'app opens and shows the library' (wait-for { has '2 files' })
    $original = (Get-FileHash $clip).Hash

    open-share "$out\beta\$largeStem.mp4"
    check 'an MP4 over the usual limit is warned about' (wait-for { has 'takes at most 20 MB' })
    check 'an MP4 has no size to choose' ((named 'Largest size for sharing (MB)').Count -eq 0)
    press 'Set up Discord'
    check 'without a destination the dialog leads to Integrations' (wait-for { (named 'Connect Discord').Count -eq 1 })

    if ($Public) {
        check 'Connect Discord is there and switched off' (-not (named 'Connect Discord')[0].Current.IsEnabled)
        check 'with the reason' (has "waiting for Discord's approval")
        try-disabled
        check 'nothing starts the sign-in' (no-sign-in) (log)
        press 'Add webhook link'; fill 'Webhook link' 'https://discord.com/api/webhooks/123/test-token'; press 'Add'
        [void](wait-for { (named 'Destination name').Count -eq 1 })
        rename 'Test channel'
    } else {
        press 'Connect Discord'
        check 'the sign-in begins' (wait-for { Test-Path "$work\signin" })
        Start-Sleep -Milliseconds 300
        $signIn = [Uri](Get-Content "$work\signin" -Raw).Trim()
        $query = @{}; foreach ($pair in $signIn.Query.TrimStart('?').Split('&')) { $key, $value = $pair.Split('=', 2); $query[$key] = [Uri]::UnescapeDataString($value) }
        check 'it asks for a webhook only, with a challenge' ($query.scope -eq 'webhook.incoming' -and $query.code_challenge_method -eq 'S256' -and $query.redirect_uri -match '^http://127\.0\.0\.1:4781[123]/callback$') ("$signIn" -replace 'client_id=\d+', 'client_id=...')
        Set-Content -Encoding ascii "$work\challenge" $query.code_challenge
        check 'a forged answer is refused' ((get-status "$($query.redirect_uri)?code=wrong&state=wrong") -eq 404)
        check 'the answer of the browser is taken' ((get-status "$($query.redirect_uri)?code=test-code&state=$([Uri]::EscapeDataString($query.state))") -eq 200)
        check 'the new destination asks for a name' (wait-for { (named 'Destination name').Count -eq 1 })
        rename 'Test channel'
        check 'it is in the list with the name' ((named 'Remove Test channel').Count -eq 1)
    }
    check 'nothing secret is in the file in clear text' ((book) -like '*Test channel*' -and (book) -notmatch 'test-token|test-access|test-refresh|test-code') (book)

    press 'Add webhook link'
    fill 'Webhook link' 'https://example.com/hook'; press 'Add'
    check 'a wrong link is refused' (wait-for { has 'not a link to a Discord webhook' })
    fill 'Webhook link' 'https://discord.com/api/webhooks/124/other-token'; press 'Add'
    [void](wait-for { (named 'Destination name').Count -eq 1 })
    rename 'Second'
    check 'a webhook link is a destination too' ((named 'Remove Second').Count -eq 1 -and (book) -notlike '*other-token*') (book)
    press 'Favourite Second'
    check 'a favourite is kept' (wait-for { (book) -match '"favourite":\s*true' }) (book)
    press 'Test Second'
    check 'a test asks and posts nothing' ((wait-for { has 'Second works.' }) -and (log) -like 'GET *124/other-token' -and (requests) -eq 0) (log)
    New-Item -ItemType File "$work\gone" | Out-Null
    press 'Test Second'
    check 'a webhook that is gone is noticed' (wait-for { has 'Second no longer works' })
    Remove-Item "$work\gone"
    press 'Test Second'; [void](wait-for { has 'Second works.' })

    open-page 'Library' $stem
    open-share $clip
    check 'a recording is offered with a size, 20 MB at first' ((named 'Largest size for sharing (MB)')[0].GetCurrentPattern([Windows.Automation.ValuePattern]::Pattern).Current.Value -eq '20')
    check 'a recording is not warned about' (-not (has 'takes at most'))
    press 'Test channel'
    check 'a click on a destination sends the recording' (wait-for { has "Sent $stem.mp4 to Test channel." } 30)
    check 'one request went to the webhook, with the whole MP4' ((requests) -eq 1 -and (videos).Count -eq 1 -and (posted 1 $mp4)) "$(requests) $(videos)"
    check 'the recording is unchanged' ((Get-FileHash $clip).Hash -eq $original)
    $made = (Get-Item $mp4 -ErrorAction SilentlyContinue).LastWriteTimeUtc
    press 'Dismiss'
    press 'Refresh'; [void](wait-for { has '3 files' })

    open-share $clip
    press 'Select Test channel'; press 'Select Second'; press 'Send to selected'
    check 'several destinations get it at once' (wait-for { has "Sent $stem.mp4 to 2 destinations." } 30)
    check 'the same MP4 is used again' ((requests) -eq 3 -and (videos).Count -eq 1 -and (Get-Item $mp4).LastWriteTimeUtc -eq $made -and
        (((posted 2 $mp4) -and (posted 3 $mp4 '124/other-token')) -or ((posted 3 $mp4) -and (posted 2 $mp4 '124/other-token')))) "$(requests) $(videos)"
    press 'Dismiss'

    New-Item -ItemType File "$work\refuse" | Out-Null
    open-share $mp4
    press 'Test channel'
    check 'a file that is refused as too large is explained' (wait-for { has 'too large for this destination' } 30)
    check 'the limit is learned' (wait-for { (book) -match '"limit":\s*\d' }) (book)
    Remove-Item "$work\refuse"
    press 'Send a smaller copy'
    check 'a smaller copy is made and sent' ((wait-for { (requests) -eq 5 } 30) -and (videos).Count -eq 2) "$(requests) $(videos)"
    [void](wait-for { has 'Sent ' }); press 'Dismiss'

    Remove-Item (videos).FullName
    press 'Refresh'; [void](wait-for { has '2 files' })
    context $stem
    check 'the menu can copy' ((named 'Copy').Count -eq 1)
    press 'Export...'
    press 'Details'
    check 'the player can share and copy' (wait-for { (named 'Share').Count -ge 1 -and (named 'Copy').Count -ge 1 })
    press 'Export'
    press 'Export now'
    [void](wait-for { (named 'Export again').Count -eq 1 } 30)
    press 'Share the exported file'
    $exported = @(videos)
    check 'the export panel shares the new file' ($exported.Count -eq 1 -and (wait-for { has "Share $($exported[0].Name)" })) "$exported"
    press 'Manage...'
    check 'the dialog leads to the destinations' (wait-for { (named 'Remove Second').Count -eq 1 })

    press 'Remove Test channel'
    [void](wait-for { (named 'Only from Latch').Count -eq 1 }); press 'Cancel'
    check 'removing asks first' ((wait-for { (named 'Only from Latch').Count -eq 0 }) -and (book) -like '*Test channel*' -and -not ((log) -like 'DELETE *')) (log)
    press 'Remove Test channel'; press 'Only from Latch'
    check 'a destination can go and keep its webhook' ((wait-for { (book) -notlike '*Test channel*' }) -and -not ((log) -like 'DELETE *')) (log)
    press 'Remove Second'; press 'Also delete the webhook'
    check 'or its webhook is deleted too' ((wait-for { (book) -notlike '*Second*' }) -and @((log) -like 'DELETE *124/other-token').Count -eq 1) (log)
    check 'nothing more was sent' ((requests) -eq 5) (requests)
    if ($Public) { check 'and no sign-in was ever started' (no-sign-in) (log) }
} finally {
    if ($app -and -not $app.HasExited) { Stop-Process -Id $app.Id -Force }
    if ($eng -and -not $eng.HasExited) { [void](send '--shutdown'); if (-not $eng.WaitForExit(10000)) { Stop-Process -Id $eng.Id -Force } }
    if ([IO.Directory]::GetFiles('\\.\pipe\') -contains $env:LATCH_PIPE) { [void](send '--shutdown') }   # started by the app
    if ($server -and -not $server.HasExited) { Stop-Process -Id $server.Id -Force }
    if ($null -eq $oldPipe) { Remove-Item Env:LATCH_PIPE -ErrorAction SilentlyContinue } else { $env:LATCH_PIPE = $oldPipe }
    $env:APPDATA = $oldAppdata
    if ($null -eq $oldNoVkRegister) { Remove-Item Env:LATCH_TEST_NO_VK_REGISTER -ErrorAction SilentlyContinue } else { $env:LATCH_TEST_NO_VK_REGISTER = $oldNoVkRegister }
    if ($null -eq $oldShareUrl) { Remove-Item Env:LATCH_SHARE_URL -ErrorAction SilentlyContinue } else { $env:LATCH_SHARE_URL = $oldShareUrl }
    if ($null -eq $oldSignIn) { Remove-Item Env:LATCH_SHARE_SIGNIN -ErrorAction SilentlyContinue } else { $env:LATCH_SHARE_SIGNIN = $oldSignIn }
    [void][SH.W]::SetThreadDpiAwarenessContext($oldThreadDpi)
}
if ($fail) { "FAILED: $fail"; exit 1 } else { 'ALL PASSED' }
