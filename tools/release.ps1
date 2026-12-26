# Prepares a release in artifacts\release: the installer, built from a clean tree, and a template for the notes.
# Publishes nothing; the steps left are printed.
#   powershell -NoProfile -File tools\release.ps1
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root
function Assert-Clean($when) {
    $changes = git status --porcelain
    if ($LASTEXITCODE -ne 0) { throw 'git status failed.' }
    if ($changes) { throw "The tree has uncommitted changes ${when}:`n$($changes -join "`n")" }
}
Assert-Clean 'before the build'
& "$PSScriptRoot\installer.ps1"
if ($LASTEXITCODE -ne 0) { throw 'The build failed.' }
Assert-Clean 'after the build (Cargo.lock out of date?)'

$version = [regex]::Match([IO.File]::ReadAllText("$root\Cargo.toml"), '(?ms)^\[workspace\.package\][^\[]*?^version\s*=\s*"([^"]+)"').Groups[1].Value
$name = "Latch-Setup-$version.exe"
$built = "$root\artifacts\installer\$name"; $stage = "$root\artifacts\installer\stage"
if (-not (Test-Path $built)) { throw "The build made no $name." }
$listed = (Get-Content "$stage\installed.txt" -TotalCount 1) -replace '^.*version='
if ($listed -ne $version) { throw "installed.txt says version $listed instead of $version." }
# The folders of the PC it was built on do not belong in a published program. Without the zero bytes UTF-16 text
# reads like the rest.
$local = '(?i)(' + ([regex]::Escape($root) -replace '\\\\', '[\\/]+') + '|[a-z]:[\\/]+users[\\/])[ -~]{0,80}'
foreach ($program in Get-ChildItem $stage\* -Include 'latch*.exe', 'latch*.dll') {
    $text = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($program.FullName)).Replace("`0", '')
    if ($text -match $local) { throw "$($program.Name) contains a local path: $($Matches[0])" }
}

$out = "$root\artifacts\release"; $notes = "$out\notes.md"
New-Item -ItemType Directory -Force $out | Out-Null
Remove-Item "$out\Latch-Setup-*.exe"
Copy-Item $built $out
if (Test-Path $notes) { Move-Item $notes "$out\notes-previous.md" -Force }
$hash = (Get-FileHash "$out\$name" -Algorithm SHA256).Hash.ToLowerInvariant()
$early = $version -match '^[^+]*-'
$tick = 'Tick "Set as a pre-release" on GitHub.'
@"
$(if ($early) { "<!-- $tick -->`n" })## What's new

- TODO

## Install

Download ``$name`` below and run it. It installs Latch for you only and needs no administrator rights. An existing
installation is updated; your settings and recordings are kept.

The installer is not signed, so Windows SmartScreen warns about it. Choose **More info**, then **Run anyway**.

SHA-256: ``$hash``
"@ | Set-Content -Encoding ascii $notes

"$out\$name"
'size:    {0:N0} bytes ({1:N1} MB)' -f (Get-Item "$out\$name").Length, ((Get-Item "$out\$name").Length / 1MB)
"SHA-256: $hash"
''
'Left to do:'
"1. Write what is new in $notes."
"2. Tag this commit and push the tag: git tag v$version; git push origin v$version"
"3. Create a release for the tag on GitHub with $name and the text of notes.md."
if ($early) { "4. $tick" }
