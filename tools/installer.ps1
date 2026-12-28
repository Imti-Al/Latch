# Builds artifacts\installer\Latch-Setup-<version>.exe: one file that installs Latch for the current user or
# updates an existing installation, with its own uninstaller (tools\installer\Setup.cs). dist\Latch is not touched.
#   powershell -NoProfile -File tools\installer.ps1
# The version is the one in Cargo.toml, with "-modified" if the tree has uncommitted changes, or -Version.
# -From uses the program files in a folder instead of building; -SkipBuild uses target\release as it is.
# An installer is for other people, so it never has the ID of the application at Discord (tools\env.ps1): the programs are
# built without it, and none that contains it is packed.
# tools\installer\Latch-tester-guide.html is included, with a Start menu shortcut, if it exists.
param([string]$Version, [string]$From, [switch]$SkipBuild, [string]$OutDir, [string]$Guide)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root
$source = "$PSScriptRoot\installer"
if (-not $OutDir) { $OutDir = "$root\artifacts\installer" }
if (-not $Guide) { $Guide = "$source\Latch-tester-guide.html" }
if (-not $Version) {
    $Version = [regex]::Match([IO.File]::ReadAllText("$root\Cargo.toml"), '(?ms)^\[workspace\.package\][^\[]*?^version\s*=\s*"([^"]+)"').Groups[1].Value
    if (-not $Version) { throw 'Cargo.toml has no version in [workspace.package].' }
    if (git status --porcelain --untracked-files=no) { $Version += '-modified' }
}

# Names of their own: env.ps1 sets variables here too.
$idFile = "$root\.tooling\discord-app-id.txt"
$secretIds = @($env:LATCH_DISCORD_APP_ID; if (Test-Path $idFile) { Get-Content $idFile -Raw }) | ForEach-Object { "$_".Trim() } | Where-Object { $_ } | Select-Object -Unique
if (-not $From -and -not $SkipBuild) {
    . "$root\tools\env.ps1"
    $private = $env:LATCH_DISCORD_APP_ID
    Remove-Item Env:LATCH_DISCORD_APP_ID -ErrorAction SilentlyContinue
    $ErrorActionPreference = 'Continue'   # cargo writes progress to stderr
    try { cargo build --workspace --release 2>&1 | Select-String '^(error|warning)' -Context 0, 8 }
    finally { if ($private) { $env:LATCH_DISCORD_APP_ID = $private } }   # the shell may go on with private builds
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    $ErrorActionPreference = 'Stop'
}

$stage = "$OutDir\stage"
if (Test-Path $stage) { Remove-Item $stage -Recurse -Force }
New-Item -ItemType Directory -Force $stage | Out-Null
# Not latch-ui.exe: a frozen prototype that nothing starts.
$own = 'latch-engine.exe', 'latch.exe', 'latch-popup.exe', 'latch-overlay.exe', 'latch_hook.dll', 'latch_vk_layer.dll'
if ($From) { Copy-Item "$From\*.exe", "$From\*.dll", "$From\latch_vk_layer.json" $stage -Exclude 'latch-uninstall.exe' }
else {
    $own | ForEach-Object { Copy-Item "$root\target\release\$_" $stage }
    Copy-Item "$root\third_party\ffmpeg\bin\*.dll", "$root\crates\latch-vk-layer\latch_vk_layer.json" $stage
}
& "$source\notices.ps1" -Out "$stage\THIRD-PARTY-NOTICES.txt"
if (-not (Test-Path "$stage\THIRD-PARTY-NOTICES.txt")) { throw 'notices.ps1 wrote no THIRD-PARTY-NOTICES.txt' }
Copy-Item "$root\LICENSE" "$stage\LICENSE.txt"
if (Test-Path $Guide) { Copy-Item $Guide "$stage\Latch-tester-guide.html" }
# A clean PC has no Visual C++ runtime, so the programs must not need it (.cargo\config.toml links it statically).
foreach ($name in (Get-ChildItem $stage\* -Include 'latch*.exe', 'latch*.dll').Name) {
    $text = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes("$stage\$name"))
    if ($text -match '(?i)(vcruntime|msvcp)140\w*\.dll') { throw "$name needs $($Matches[0]), which a clean PC does not have." }
}
foreach ($file in Get-ChildItem $stage -Recurse -File) {
    # Without the zero bytes UTF-16 text reads like the rest.
    $text = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($file.FullName)).Replace("`0", '')
    foreach ($id in $secretIds) { if ($text.Contains($id)) { throw "$($file.Name) contains the Discord application ID. Build without -SkipBuild and -From." } }
}

$numbers = [regex]::Match($Version, '^(\d+)\.(\d+)\.(\d+)')
$fileVersion = if ($numbers.Success) { ($numbers.Groups[1..3] | ForEach-Object { [int]$_.Value }) -join '.' } else { '0.0.0' }
$info = "$OutDir\version.cs"
@"
[assembly: System.Reflection.AssemblyVersion("$fileVersion.0")]
[assembly: System.Reflection.AssemblyInformationalVersion("$Version")]
"@ | Set-Content -Encoding utf8 $info
$icon = "$root\crates\latch-shared\assets\latch.ico"
function Build-Setup([string]$out, [string[]]$extra) {
    $csc = "$env:windir\Microsoft.NET\Framework64\v4.0.30319\csc.exe"
    $references = 'System.IO.Compression.dll', 'System.IO.Compression.FileSystem.dll' | ForEach-Object { "/reference:$_" }
    $output = & $csc /nologo /target:winexe /platform:x64 /optimize+ /codepage:65001 "/out:$out" "/win32icon:$icon" `
        "/win32manifest:$source\app.manifest" "/resource:$icon,latch.ico" @references @extra "$source\Setup.cs" $info
    if ($LASTEXITCODE -ne 0) { throw ($output -join "`n") }
    $output
}
Build-Setup "$stage\latch-uninstall.exe" @()

$files = Get-ChildItem $stage -Recurse -File
$list = @("version=$Version", "built=$([DateTime]::UtcNow.ToString('yyyy-MM-ddTHH:mm:ssZ'))")
$list += $files | ForEach-Object { "file=$((Get-FileHash $_.FullName -Algorithm SHA256).Hash) $($_.FullName.Substring($stage.Length + 1))" }
$list | Set-Content -Encoding utf8 "$stage\installed.txt"
Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
$zip = "$OutDir\payload.zip"
Remove-Item $zip -ErrorAction SilentlyContinue
$archive = [IO.Compression.ZipFile]::Open($zip, 'Create')
try {
    foreach ($file in Get-ChildItem $stage -Recurse -File) {
        $entry = $file.FullName.Substring($stage.Length + 1).Replace('\', '/')
        [IO.Compression.ZipFileExtensions]::CreateEntryFromFile($archive, $file.FullName, $entry, 'Optimal') | Out-Null
    }
} finally { $archive.Dispose() }
$setup = "$OutDir\Latch-Setup-$Version.exe"
Build-Setup $setup @("/resource:$zip,payload.zip")
Remove-Item $zip, $info
"built: $setup ({0:N1} MB)" -f ((Get-Item $setup).Length / 1MB)
