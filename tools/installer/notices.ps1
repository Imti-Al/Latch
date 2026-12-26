# Writes the notices of everything in the test build to one text file: FFmpeg, adapted code, then every crate with
# its licence files (one folder deep: MinHook's own licence is inside its crate).
param([Parameter(Mandatory)][string]$Out)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
. "$root\tools\env.ps1"
$json = cargo metadata --format-version 1 --offline --filter-platform x86_64-pc-windows-msvc --manifest-path "$root\Cargo.toml" | Out-String
if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed' }
Add-Type -AssemblyName System.Web.Extensions
$reader = New-Object System.Web.Script.Serialization.JavaScriptSerializer
$reader.MaxJsonLength = [int]::MaxValue
$packages = $reader.DeserializeObject($json)['packages'] | Where-Object { $_['source'] } | Sort-Object { $_['name'] }
$text = New-Object System.Text.StringBuilder
$rule = '=' * 78
[void]$text.AppendLine("Third-party software in Latch`r`n`r`n$rule`r`nFFmpeg (GPL-3.0), build by www.gyan.dev`r`n$rule")
[void]$text.AppendLine([IO.File]::ReadAllText("$root\third_party\ffmpeg\README.txt"))
[void]$text.AppendLine([IO.File]::ReadAllText("$root\third_party\ffmpeg\LICENSE"))
$adapted = Get-Content "$root\crates\latch-hook\src\d3d12_hook.rs" | Where-Object { $_ -like '//!*' } | ForEach-Object { $_.Substring(3).Trim() }
if (-not ($adapted -match 'hudhook')) { throw 'the hudhook notice is no longer in d3d12_hook.rs' }
[void]$text.AppendLine("$rule`r`nCode adapted in latch_hook.dll`r`n$rule`r`n$($adapted -join "`r`n")`r`n")
foreach ($package in $packages) {
    [void]$text.AppendLine("$rule`r`n$($package['name']) $($package['version'])  ($($package['license']))  $($package['repository'])`r`n$rule")
    Get-ChildItem -File -Recurse -Depth 1 (Split-Path -Parent $package['manifest_path']) |
        Where-Object { $_.Name -match '^(licen[cs]e|copying|copyright|notice|unlicense)' } |
        ForEach-Object { [void]$text.AppendLine([IO.File]::ReadAllText($_.FullName)) }
}
[IO.File]::WriteAllText($Out, $text.ToString(), (New-Object System.Text.UTF8Encoding $true))
"notices: $($packages.Count) crates"
