# Project-local build environment for the current PowerShell session: `. tools\env.ps1`
# Nothing is installed or changed globally.
$root = Split-Path $PSScriptRoot -Parent
$env:RUSTUP_HOME = "$root\.tooling\rustup"
$env:CARGO_HOME = "$root\.tooling\cargo"
$env:PATH = "$root\third_party\ffmpeg\bin;$root\.tooling\llvm\bin;$env:CARGO_HOME\bin;$env:PATH"
# Programs name source files in their panic messages: keep the folder of this checkout out of them. Added to the
# flags in .cargo\config.toml. shortcut: skipped for a folder with a space, which this variable cannot hold.
if ($root -notmatch '\s') { $env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS = "--remap-path-prefix=$root=latch" }
# Discord counts the ID of an application as a credential that open source projects must not contain, so it is in a
# file that Git ignores. Without it "Connect Discord" is switched off; webhook links still work.
# tools\installer.ps1 leaves it out of what is given to others.
$discord = "$root\.tooling\discord-app-id.txt"
if (-not $env:LATCH_DISCORD_APP_ID -and (Test-Path $discord)) { $env:LATCH_DISCORD_APP_ID = (Get-Content $discord -Raw).Trim() }
# bindgen (ffmpeg-sys-next) lets clang pick the newest Windows SDK; an incomplete one (no ucrt,
# e.g. 10.0.28000.0) breaks bindings. Point clang at the newest SDK with ucrt.
$ucrt = Get-ChildItem "${env:ProgramFiles(x86)}\Windows Kits\10\include\*\ucrt\errno.h" -ErrorAction SilentlyContinue |
    Sort-Object { [version]$_.Directory.Parent.Name } | Select-Object -Last 1
if ($ucrt) { $env:BINDGEN_EXTRA_CLANG_ARGS = "-isystem `"$($ucrt.Directory.FullName)`"" }

# Test scripts start their own engine on the one control pipe. If a Latch engine is already
# running, theirs cannot start and every test command would go to (and could stop or reconfigure)
# that engine, so they refuse to run instead. Nothing is stopped.
function Assert-NoLatchEngine {
    if ([IO.Directory]::GetFiles('\\.\pipe\') -contains '\\.\pipe\latch-control-v1') {
        throw 'A Latch engine is already running. Exit it (tray popup > Exit Latch, or latch-engine --shutdown) and run this test again; the test has not touched it.'
    }
}

# Tests that arm "any fullscreen game" would capture and inject into whatever the user has in fullscreen.
# Same rule as targets.rs: overlays, maximised apps and excluded programs (browsers) do not count.
function Assert-NoFullscreenWindow {
    Add-Type -Namespace LatchTest -Name Fullscreen -MemberDefinition @'
[StructLayout(LayoutKind.Sequential)] struct RECT { public int L, T, R, B; }
[StructLayout(LayoutKind.Sequential)] struct INFO { public int Size; public RECT Monitor, Work; public int Flags; }
delegate bool Each(IntPtr window, IntPtr data);
[DllImport("user32.dll")] static extern bool EnumWindows(Each each, IntPtr data);
[DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr window);
[DllImport("user32.dll")] static extern int GetWindowLongW(IntPtr window, int index);
[DllImport("user32.dll")] static extern bool IsIconic(IntPtr window);
[DllImport("user32.dll")] static extern bool GetWindowRect(IntPtr window, out RECT rect);
[DllImport("user32.dll")] static extern IntPtr MonitorFromWindow(IntPtr window, int flags);
[DllImport("user32.dll")] static extern bool GetMonitorInfoW(IntPtr monitor, ref INFO info);
[DllImport("user32.dll")] static extern int GetWindowThreadProcessId(IntPtr window, out int pid);
[DllImport("dwmapi.dll")] static extern int DwmGetWindowAttribute(IntPtr window, int name, out int value, int size);
public static int[] Pids() {
    var found = new System.Collections.Generic.List<int>();
    EnumWindows((window, data) => {
        RECT r; int cloaked = 0, pid; var info = new INFO(); info.Size = Marshal.SizeOf(typeof(INFO));
        DwmGetWindowAttribute(window, 14, out cloaked, 4);
        int style = GetWindowLongW(window, -16), extended = GetWindowLongW(window, -20);
        bool maximised = (style & 0x01000000) != 0 && (style & 0x00800000) != 0;
        if (maximised || (extended & 0x080000A0) != 0) return true;
        if (IsWindowVisible(window) && !IsIconic(window) && cloaked == 0 && GetWindowRect(window, out r) &&
            GetMonitorInfoW(MonitorFromWindow(window, 2), ref info) && r.L <= info.Monitor.L && r.T <= info.Monitor.T &&
            r.R >= info.Monitor.R && r.B >= info.Monitor.B) { GetWindowThreadProcessId(window, out pid); found.Add(pid); }
        return true;
    }, IntPtr.Zero);
    return found.ToArray();
}
'@
    $excluded = '^(explorer|firefox|librewolf|waterfox|floorp|chrome|chromium|msedge|opera|brave|vivaldi)$'
    $names = [LatchTest.Fullscreen]::Pids() | ForEach-Object { (Get-Process -Id $_ -ErrorAction SilentlyContinue).ProcessName } |
        Where-Object { $_ -and $_ -notmatch $excluded } | Select-Object -Unique
    if ($names) { throw "A fullscreen window is open ($($names -join ', ')); this test would capture it. Close or minimise it and run the test again." }
}
