// Installer and uninstaller for Latch: one source, compiled by tools\installer.ps1 with the C# 5
// compiler that is part of Windows. With the resource "payload.zip" it installs or updates, without it it
// uninstalls. Per user, no administrator rights.
//
// /UPDATE is how Latch itself starts Setup: it closes Latch, updates it and opens it again, with a small progress
// window and no questions except when a file is still being saved. With /S it shows nothing and does not close
// Latch in that case. It does not go back to an older version.
// Other switches (scripts and tests): /S silent, /UNINSTALL, /D=folder, /DESKTOP, /LAUNCH, /DELETESETTINGS, /LOG=file,
// /REGROOT=key puts every registry access below HKCU\key, /SHORTCUTS=folder replaces the Start menu and the desktop,
// /FAILAT=n fails at the n-th step of the swap. LATCH_PIPE and APPDATA are respected as in Latch itself.

using System;
using System.Collections.Generic;
using System.ComponentModel;
using System.Diagnostics;
using System.Drawing;
using System.IO;
using System.IO.Compression;
using System.IO.Pipes;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Runtime.InteropServices.ComTypes;
using System.Security.Cryptography;
using System.Text;
using System.Text.RegularExpressions;
using System.Threading;
using System.Windows.Forms;
using Microsoft.Win32;
using Microsoft.Win32.SafeHandles;

[assembly: AssemblyTitle("Latch Setup")]
[assembly: AssemblyProduct("Latch")]

static class Program
{
    [STAThread]
    static int Main(string[] args)
    {
        // The folder Setup was started in must not stay in use: it may be the one to remove.
        Environment.CurrentDirectory = Environment.SystemDirectory;
        Options options = new Options(args);
        Log.File = options.LogFile;
        Setup setup = new Setup(options);
        bool first;
        using (new Mutex(true, @"Local\LatchSetup-" + setup.Dir.ToLowerInvariant().Replace('\\', '/'), out first))
        {
            if (!first)
            {
                if (!options.Silent) MessageBox.Show("Latch Setup is already open.", "Latch Setup");
                return 2;
            }
            if (!options.Silent)
            {
                Application.EnableVisualStyles();
                Application.SetCompatibleTextRenderingDefault(false);
                SetupForm form = new SetupForm(setup, options);
                Application.Run(form);
                return form.Succeeded ? 0 : 1;
            }
            try
            {
                if (setup.Uninstalling) setup.Uninstall(options.DeleteSettings);
                else if (options.Update) setup.Update();
                else setup.Install(options.Desktop || setup.HasDesktopShortcut);
                if (options.Launch && !options.Update && !setup.Uninstalling) setup.Launch();
                return 0;
            }
            catch (Exception error)
            {
                Log.Write("FAILED: " + error);
                return 1;
            }
        }
    }
}

class Options
{
    public bool Silent, Update, Uninstall, Desktop, Launch, DeleteSettings;
    public string Dir, RegRoot = "", Shortcuts, LogFile = Path.Combine(Path.GetTempPath(), "Latch-Setup.log");
    public int FailAt;

    public Options(string[] args)
    {
        foreach (string arg in args)
        {
            int split = arg.IndexOf('=');
            string name = (split < 0 ? arg : arg.Substring(0, split)).ToUpperInvariant();
            string value = split < 0 ? "" : arg.Substring(split + 1);
            if (name == "/S") Silent = true;
            else if (name == "/UPDATE") Update = true;
            else if (name == "/UNINSTALL") Uninstall = true;
            else if (name == "/DESKTOP") Desktop = true;
            else if (name == "/LAUNCH") Launch = true;
            else if (name == "/DELETESETTINGS") DeleteSettings = true;
            else if (name == "/D") Dir = value;
            else if (name == "/REGROOT") RegRoot = value.TrimEnd('\\') + "\\";
            else if (name == "/SHORTCUTS") Shortcuts = value;
            else if (name == "/LOG") LogFile = value;
            else if (name == "/FAILAT") FailAt = int.Parse(value);
        }
    }
}

static class Log
{
    public static string File;

    public static void Write(string text)
    {
        try { System.IO.File.AppendAllText(File, DateTime.Now.ToString("yyyy-MM-dd HH:mm:ss ") + text + "\r\n"); }
        catch (Exception) { }
    }
}

/// What a build consists of. Installed beside its files, so an update and the uninstaller know what is theirs.
class Manifest
{
    public const string Name = "installed.txt";
    public string Version = "", Built = "";
    public readonly Dictionary<string, string> Files = new Dictionary<string, string>(StringComparer.OrdinalIgnoreCase);

    public static Manifest Parse(string text)
    {
        Manifest manifest = new Manifest();
        foreach (string line in text.Split('\n'))
        {
            string[] pair = line.Trim().Split(new[] { '=' }, 2);
            if (pair.Length < 2) continue;
            if (pair[0] == "version") manifest.Version = pair[1];
            else if (pair[0] == "built") manifest.Built = pair[1];
            else if (pair[0] == "file")
            {
                string[] file = pair[1].Split(new[] { ' ' }, 2);
                string path = file.Length == 2 ? file[1].Replace('/', '\\') : "";
                // Nothing outside the install folder, whatever the file says.
                if (path.Length == 0 || path.Contains("..") || path.Contains(":") || path.StartsWith("\\"))
                    throw new InvalidDataException("Unexpected path in " + Name + ": " + path);
                manifest.Files[path] = file[0];
            }
        }
        return manifest;
    }

    public static Manifest Of(string dir)
    {
        string path = Path.Combine(dir, Name);
        return File.Exists(path) ? Parse(File.ReadAllText(path)) : null;
    }
}

/// The order of versions as semantic versioning defines it: alpha.2, alpha.10, beta.1, then the plain version.
static class Versions
{
    /// Whether going from `installed` to `version` is a step back. Not if one of them cannot be read.
    public static bool Older(string version, string installed)
    {
        Match a = Read(version), b = Read(installed);
        if (!a.Success || !b.Success || IsTestBuild(b)) return false;
        if (IsTestBuild(a)) return true;
        for (int i = 1; i <= 3; i++)
        {
            int order = Compare(a.Groups[i].Value, b.Groups[i].Value);
            if (order != 0) return order < 0;
        }
        string[] left = a.Groups[4].Value.Split('.'), right = b.Groups[4].Value.Split('.');
        if (!a.Groups[4].Success || !b.Groups[4].Success) return a.Groups[4].Success && !b.Groups[4].Success;
        for (int i = 0; i < left.Length && i < right.Length; i++)
        {
            int order = Compare(left[i], right[i]);
            if (order != 0) return order < 0;
        }
        return left.Length < right.Length;
    }

    static Match Read(string version)
    {
        // Setup adds "-modified" to the version of a build with local changes, which says nothing about its age.
        version = Regex.Replace(version, "-modified$", "");
        return Regex.Match(version, @"^([0-9]+)\.([0-9]+)\.([0-9]+)(?:-([0-9A-Za-z.-]+))?(?:\+[0-9A-Za-z.-]+)?$");
    }

    /// Builds from before the first release were named by date, such as 2026.12.26-64b122c.
    static bool IsTestBuild(Match version) { return Compare(version.Groups[1].Value, "2000") >= 0; }

    /// Numbers by value and before words, words by character.
    static int Compare(string a, string b)
    {
        bool number = Regex.IsMatch(a, "^[0-9]+$"), other = Regex.IsMatch(b, "^[0-9]+$");
        if (number != other) return number ? -1 : 1;
        if (number && a.Length != b.Length) return a.Length - b.Length;
        return string.CompareOrdinal(a, b);
    }
}

static class Native
{
    public const uint QueryLimited = 0x1000, Terminate = 1, Synchronize = 0x100000;

    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern IntPtr OpenProcess(uint access, bool inherit, int pid);
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    public static extern bool QueryFullProcessImageNameW(IntPtr process, int flags, StringBuilder path, ref int size);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool TerminateProcess(IntPtr process, uint code);
    [DllImport("kernel32.dll")]
    public static extern uint WaitForSingleObject(IntPtr handle, uint milliseconds);
    [DllImport("kernel32.dll")]
    public static extern bool CloseHandle(IntPtr handle);
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    public static extern bool MoveFileExW(string from, string to, int flags);
    [DllImport("kernel32.dll", SetLastError = true)]
    public static extern bool GetNamedPipeServerProcessId(SafePipeHandle pipe, out uint pid);
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern bool WaitNamedPipeW(string name, int milliseconds);
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern SafeFileHandle CreateFileW(string path, uint access, uint share, IntPtr security, uint mode, uint flags, IntPtr template);
    [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
    static extern int GetFinalPathNameByHandleW(SafeFileHandle file, StringBuilder path, int size, int flags);

    public delegate bool EachWindow(IntPtr window, IntPtr data);
    [DllImport("user32.dll")]
    public static extern bool EnumWindows(EachWindow each, IntPtr data);
    [DllImport("user32.dll")]
    public static extern bool IsWindowVisible(IntPtr window);
    [DllImport("user32.dll")]
    public static extern int GetWindowLongW(IntPtr window, int index);
    [DllImport("user32.dll")]
    public static extern int GetWindowThreadProcessId(IntPtr window, out int pid);
    [DllImport("user32.dll")]
    public static extern bool PostMessageW(IntPtr window, int message, IntPtr w, IntPtr l);

    /// Also true while the pipe serves another client.
    public static bool PipeExists(string name)
    {
        const int notFound = 2;
        return WaitNamedPipeW(name, 1) || Marshal.GetLastWin32Error() != notFound;
    }

    /// The real path: junctions, substituted drives and short names resolved. The path itself if it cannot be opened.
    public static string FinalPath(string path)
    {
        const uint shareAll = 7, openExisting = 3, backupSemantics = 0x02000000;
        using (SafeFileHandle file = CreateFileW(path, 0, shareAll, IntPtr.Zero, openExisting, backupSemantics, IntPtr.Zero))
        {
            if (file.IsInvalid) return path;
            StringBuilder text = new StringBuilder(1024);
            int length = GetFinalPathNameByHandleW(file, text, text.Capacity, 0);
            if (length == 0 || length >= text.Capacity) return path;
            string final = text.ToString();
            if (final.StartsWith(@"\\?\UNC\")) return @"\\" + final.Substring(8);
            return final.StartsWith(@"\\?\") ? final.Substring(4) : final;
        }
    }

    /// Renames within the volume, which also works for programs and DLLs in use. Virus scanners hold new files
    /// for a moment, hence the attempts.
    public static void Move(string from, string to)
    {
        Directory.CreateDirectory(Path.GetDirectoryName(to));
        for (int attempt = 0; !MoveFileExW(from, to, 0); attempt++)
        {
            int error = Marshal.GetLastWin32Error();
            bool passing = error == 5 || error == 32 || error == 33;
            if (!passing || attempt == 20)
                throw new IOException("Could not replace " + Path.GetFileName(from) + ": " + new Win32Exception(error).Message);
            Thread.Sleep(150);
        }
    }
}

[ComImport, Guid("00021401-0000-0000-C000-000000000046")]
class ShellLink { }

[ComImport, InterfaceType(ComInterfaceType.InterfaceIsIUnknown), Guid("000214F9-0000-0000-C000-000000000046")]
interface IShellLinkW
{
    void GetPath([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder file, int size, IntPtr data, int flags);
    void GetIDList(out IntPtr list);
    void SetIDList(IntPtr list);
    void GetDescription([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder name, int size);
    void SetDescription([MarshalAs(UnmanagedType.LPWStr)] string name);
    void GetWorkingDirectory([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder dir, int size);
    void SetWorkingDirectory([MarshalAs(UnmanagedType.LPWStr)] string dir);
    void GetArguments([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder args, int size);
    void SetArguments([MarshalAs(UnmanagedType.LPWStr)] string args);
    void GetHotkey(out short key);
    void SetHotkey(short key);
    void GetShowCmd(out int show);
    void SetShowCmd(int show);
    void GetIconLocation([Out, MarshalAs(UnmanagedType.LPWStr)] StringBuilder path, int size, out int index);
    void SetIconLocation([MarshalAs(UnmanagedType.LPWStr)] string path, int index);
    void SetRelativePath([MarshalAs(UnmanagedType.LPWStr)] string path, int reserved);
    void Resolve(IntPtr window, int flags);
    void SetPath([MarshalAs(UnmanagedType.LPWStr)] string file);
}

static class Shortcut
{
    public static void Create(string link, string target, string description)
    {
        Directory.CreateDirectory(Path.GetDirectoryName(link));
        IShellLinkW shell = (IShellLinkW)new ShellLink();
        shell.SetPath(target);
        shell.SetDescription(description);
        ((IPersistFile)shell).Save(link, true);
        Marshal.FinalReleaseComObject(shell);
    }

    public static string Target(string link)
    {
        if (!File.Exists(link)) return "";
        IShellLinkW shell = (IShellLinkW)new ShellLink();
        try
        {
            ((IPersistFile)shell).Load(link, 0);
            StringBuilder path = new StringBuilder(1024);
            shell.GetPath(path, path.Capacity, IntPtr.Zero, 0);
            return path.ToString();
        }
        catch (Exception) { return ""; }
        finally { Marshal.FinalReleaseComObject(shell); }
    }
}

/// What the engine of the install folder is doing.
class EngineState
{
    public bool Recording, Capturing;
}

/// The Latch programs that run from one folder. Others, such as a build of a developer, are never touched.
class Running : IDisposable
{
    class Item
    {
        public int Pid;
        public string Name;
        public IntPtr Handle;
        public bool Alive { get { return Native.WaitForSingleObject(Handle, 0) != 0; } }
    }

    readonly List<Item> items = new List<Item>();

    public Running(string dir)
    {
        string root = Native.FinalPath(dir).TrimEnd('\\') + "\\";
        int own = Process.GetCurrentProcess().Id;
        foreach (Process process in Process.GetProcesses())
        {
            int pid = process.Id;
            process.Dispose();
            if (pid == own || pid == 0) continue;
            // The handle keeps the id from being given to another process.
            uint all = Native.QueryLimited | Native.Synchronize | Native.Terminate;
            IntPtr handle = Native.OpenProcess(all, false, pid);
            if (handle == IntPtr.Zero) handle = Native.OpenProcess(Native.QueryLimited | Native.Synchronize, false, pid);
            if (handle == IntPtr.Zero) continue;
            StringBuilder path = new StringBuilder(1024);
            int size = path.Capacity;
            if (Native.QueryFullProcessImageNameW(handle, 0, path, ref size)
                && Native.FinalPath(path.ToString()).StartsWith(root, StringComparison.OrdinalIgnoreCase))
                items.Add(new Item { Pid = pid, Name = Path.GetFileName(path.ToString()).ToLowerInvariant(), Handle = handle });
            else Native.CloseHandle(handle);
        }
    }

    public bool Any { get { return items.Exists(delegate(Item item) { return item.Alive; }); } }

    static bool IsEngine(Item item) { return item.Name == "latch-engine.exe"; }

    public bool HasEngine { get { return items.Exists(delegate(Item item) { return IsEngine(item) && item.Alive; }); } }

    public static string PipeName
    {
        get { return Environment.GetEnvironmentVariable("LATCH_PIPE") ?? @"\\.\pipe\latch-control-v1"; }
    }

    /// Sends one command to the engine of this folder: the owner of the pipe is checked before anything is written.
    /// Null if there is none or it does not answer.
    string Request(string command, int timeout)
    {
        if (!HasEngine) return null;
        Stopwatch clock = Stopwatch.StartNew();
        try
        {
            using (NamedPipeClientStream pipe = new NamedPipeClientStream(".", PipeName.Substring(9), PipeDirection.InOut, PipeOptions.Asynchronous))
            {
                // Arming a capture can hold the engine for up to 20 s.
                pipe.Connect(Math.Min(timeout, 30000));
                uint owner;
                if (!Native.GetNamedPipeServerProcessId(pipe.SafePipeHandle, out owner)
                    || !items.Exists(delegate(Item item) { return IsEngine(item) && item.Pid == owner; }))
                {
                    Log.Write("the control pipe belongs to another engine; not used");
                    return null;
                }
                byte[] line = Encoding.UTF8.GetBytes("{\"version\":1,\"id\":1,\"command\":\"" + command + "\"}\n");
                pipe.Write(line, 0, line.Length);
                StringBuilder answer = new StringBuilder();
                byte[] buffer = new byte[4096];
                while (clock.ElapsedMilliseconds < timeout)
                {
                    System.Threading.Tasks.Task<int> read = pipe.ReadAsync(buffer, 0, buffer.Length);
                    if (!read.Wait((int)Math.Max(1, timeout - clock.ElapsedMilliseconds)) || read.Result == 0) break;
                    answer.Append(Encoding.UTF8.GetString(buffer, 0, read.Result));
                    if (buffer[read.Result - 1] == '\n') return answer.ToString();
                }
            }
        }
        catch (Exception error) { Log.Write("engine request " + command + ": " + error.Message); }
        return null;
    }

    public EngineState State()
    {
        string answer = Request("query_status", 30000);
        if (answer == null) return new EngineState();
        return new EngineState
        {
            Recording = Regex.IsMatch(answer, "\"recording\":true"),
            Capturing = Regex.IsMatch(answer, "\"capturing\":true"),
        };
    }

    bool Wait(Predicate<Item> which, int milliseconds)
    {
        Stopwatch clock = Stopwatch.StartNew();
        while (items.Exists(delegate(Item item) { return which(item) && item.Alive; }))
        {
            if (clock.ElapsedMilliseconds > milliseconds) return false;
            Thread.Sleep(50);
        }
        return true;
    }

    /// Closes the windows as their close button would. The app stays open while it saves a file.
    public bool CloseWindows(int milliseconds)
    {
        const int extendedStyle = -20, toolWindow = 0x80;
        Native.EnumWindows(delegate(IntPtr window, IntPtr data)
        {
            int pid;
            Native.GetWindowThreadProcessId(window, out pid);
            // Not the helper window of the UI library (winit): it counts as visible, and without it the app hangs.
            bool shown = Native.IsWindowVisible(window) && (Native.GetWindowLongW(window, extendedStyle) & toolWindow) == 0;
            if (shown && items.Exists(delegate(Item item) { return item.Pid == pid && !IsEngine(item); }))
                Native.PostMessageW(window, 0x10, IntPtr.Zero, IntPtr.Zero);
            return true;
        }, IntPtr.Zero);
        return Wait(delegate(Item item) { return item.Name == "latch.exe"; }, milliseconds);
    }

    /// Asks the engine to exit, which finishes a recording first, then ends whatever is left.
    public void Stop()
    {
        if (HasEngine)
        {
            // The answer comes when the recording and any replay being saved are complete.
            string answer = Request("shutdown", 90000);
            bool exited = Wait(IsEngine, answer == null ? 0 : 10000);
            Log.Write(exited ? "engine exited cleanly" : "engine did not exit by itself");
        }
        Wait(delegate(Item item) { return !IsEngine(item); }, 3000);
        foreach (Item item in items)
        {
            if (!item.Alive) continue;
            Log.Write("terminating " + item.Name + " " + item.Pid);
            Native.TerminateProcess(item.Handle, 1);
        }
        if (!Wait(delegate(Item item) { return true; }, 5000))
            throw new IOException("Latch is still running and could not be closed. Exit it from its tray icon, then try again.");
    }

    public void Dispose()
    {
        foreach (Item item in items) Native.CloseHandle(item.Handle);
        items.Clear();
    }
}

class Setup
{
    const string UninstallKey = @"Software\Microsoft\Windows\CurrentVersion\Uninstall\Latch";
    const string RunKey = @"Software\Microsoft\Windows\CurrentVersion\Run";
    const string RunOnceKey = @"Software\Microsoft\Windows\CurrentVersion\RunOnce";
    const string StartupApprovedKey = @"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
    const string VulkanKey = @"Software\Khronos\Vulkan\ImplicitLayers";
    const string Uninstaller = "latch-uninstall.exe", Guide = "Latch-tester-guide.html";

    public readonly string Dir;
    public readonly bool Uninstalling;
    /// The build in this file (null in the uninstaller) and the one in the folder (null if there is none).
    public readonly Manifest Payload, Installed;
    /// A question with yes and no. Unattended runs answer yes, unattended updates no.
    public Func<string, bool> Confirm;
    /// Shows why an update failed.
    public Action<string> Tell = delegate { };
    public Action<int, string> Progress = delegate { };
    /// Old files are still loaded in a running game.
    public bool GameHoldsFiles;

    readonly Options options;
    readonly string startMenu, desktop;
    readonly Stack<Action> undo = new Stack<Action>();
    int step;
    bool engineRan;

    public Setup(Options options)
    {
        this.options = options;
        Confirm = delegate { return !options.Update; };
        using (Stream payload = OpenPayload())
        {
            Uninstalling = options.Uninstall || payload == null;
            if (payload != null)
                using (ZipArchive zip = new ZipArchive(payload))
                using (StreamReader reader = new StreamReader(zip.GetEntry(Manifest.Name).Open()))
                    Payload = Manifest.Parse(reader.ReadToEnd());
        }
        string own = Path.GetDirectoryName(Application.ExecutablePath);
        string dir = options.Dir;
        if (dir == null && Payload == null) dir = own;
        if (dir == null)
        {
            using (RegistryKey key = Open(UninstallKey, false))
                dir = key == null ? null : key.GetValue("InstallLocation") as string;
            if (dir == null || !File.Exists(Path.Combine(dir, Manifest.Name)))
                dir = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), @"Programs\Latch");
        }
        Dir = Path.GetFullPath(dir).TrimEnd('\\');
        Installed = Manifest.Of(Dir);
        startMenu = options.Shortcuts != null ? Path.Combine(options.Shortcuts, "Programs") : Environment.GetFolderPath(Environment.SpecialFolder.Programs);
        startMenu = Path.Combine(startMenu, "Latch");
        desktop = options.Shortcuts != null ? Path.Combine(options.Shortcuts, "Desktop") : Environment.GetFolderPath(Environment.SpecialFolder.DesktopDirectory);
    }

    static Stream OpenPayload() { return Assembly.GetExecutingAssembly().GetManifestResourceStream("payload.zip"); }

    string DesktopLink { get { return Path.Combine(desktop, "Latch.lnk"); } }
    public bool HasDesktopShortcut { get { return Inside(Shortcut.Target(DesktopLink)); } }

    /// Whether a path lies in the install folder.
    bool Inside(string path)
    {
        return path.StartsWith(Dir + "\\", StringComparison.OrdinalIgnoreCase);
    }

    RegistryKey Open(string path, bool writable) { return Registry.CurrentUser.OpenSubKey(options.RegRoot + path, writable); }

    /// Marks a step of the swap, which a test can make fail.
    void Step()
    {
        if (++step == options.FailAt) throw new IOException("Simulated failure at step " + step + ".");
    }

    void MoveUndoable(string from, string to)
    {
        Native.Move(from, to);
        undo.Push(delegate { Native.Move(to, from); });
    }

    void RollBack()
    {
        Log.Write("rolling back " + undo.Count + " changes");
        while (undo.Count > 0)
        {
            try { undo.Pop()(); }
            catch (Exception error) { Log.Write("rollback: " + error.Message); }
        }
    }

    /// Closes the Latch programs of the folder, after asking if something would be lost.
    void CloseLatch()
    {
        using (Running running = new Running(Dir))
        {
            if (!running.Any) return;
            Progress(-1, "Closing Latch...");
            engineRan = running.HasEngine;
            EngineState state = running.State();
            Log.Write("Latch is running; recording: " + state.Recording + ", capturing: " + state.Capturing);
            string question = state.Recording ? "Latch is recording. The recording will be stopped and saved."
                : state.Capturing ? "Instant Replay is on. Whatever it holds that you have not saved will be lost." : null;
            // Latch asks this itself before it starts an update.
            if (question != null && !options.Update && !Confirm(question + "\n\nClose Latch and continue?")) throw new OperationCanceledException();
            if (!running.CloseWindows(options.Silent && !options.Update ? 60000 : 8000)
                && !Confirm("The Latch window is still open. It may be saving a file, which would be lost.\n\nClose it anyway?"))
                throw new OperationCanceledException();
            running.Stop();
        }
        // Whatever was started in the meantime.
        using (Running late = new Running(Dir))
        {
            engineRan |= late.HasEngine;
            if (late.Any) late.Stop();
        }
    }

    /// Installs over a running Latch and opens it again, whatever comes of it.
    public void Update()
    {
        if (Installed != null && Versions.Older(Payload.Version, Installed.Version))
        {
            Log.Write("not updated: " + Payload.Version + " is older than " + Installed.Version);
            Attempt(Launch);
            return;
        }
        try { Install(HasDesktopShortcut); }
        catch (OperationCanceledException)
        {
            Attempt(Launch);
            throw;
        }
        catch (Exception error)
        {
            Attempt(StartEngine);
            Tell("Latch was not updated. " + error.Message + "\n\nThe version you had is opened again. Details: " + Log.File);
            Attempt(Launch);
            throw;
        }
        Attempt(StartEngine);
        Attempt(Launch);
        if (GameHoldsFiles) Tell("Latch was updated, but a running game still uses the previous version. Restart the game before you record it.");
    }

    static void Attempt(Action start)
    {
        try { start(); }
        catch (Exception error) { Log.Write("could not start Latch: " + error.Message); }
    }

    public void Install(bool desktopShortcut)
    {
        Log.Write("install " + Payload.Version + " over " + (Installed == null ? "nothing" : Installed.Version) + " in " + Dir);
        bool newFolder = !Directory.Exists(Dir);
        Directory.CreateDirectory(Dir);
        string id = Guid.NewGuid().ToString("N").Substring(0, 8);
        string staging = Path.Combine(Dir, ".new-" + id), old = Path.Combine(Dir, ".old-" + id);
        try
        {
            foreach (string left in Leftovers()) TryDelete(left);
            Extract(staging);
            CloseLatch();
            Progress(80, "Installing...");
            Swap(staging, old);
            Step();
            Register();
            undo.Clear();
        }
        catch (Exception)
        {
            RollBack();
            TryDelete(staging);
            TryDelete(old);
            foreach (string file in Payload.Files.Keys) RemoveEmptyParents(file);
            if (newFolder) TryRemoveEmpty(Dir);
            throw;
        }
        Progress(95, "Finishing...");
        TryDelete(staging);
        GameHoldsFiles = !TryDelete(old);
        try { CreateShortcuts(desktopShortcut); }
        catch (Exception error) { Log.Write("shortcuts: " + error.Message); }
        Log.Write("installed" + (GameHoldsFiles ? "; old files are still in use" : ""));
        Progress(100, "");
    }

    /// Writes the new files beside the old ones and checks them, before anything is changed.
    void Extract(string staging)
    {
        using (Stream stream = OpenPayload())
        using (ZipArchive zip = new ZipArchive(stream))
        using (SHA256 sha = SHA256.Create())
        {
            Directory.CreateDirectory(staging);
            File.SetAttributes(staging, FileAttributes.Directory | FileAttributes.Hidden);
            zip.GetEntry(Manifest.Name).ExtractToFile(Path.Combine(staging, Manifest.Name));
            int done = 0;
            foreach (KeyValuePair<string, string> file in Payload.Files)
            {
                Progress(5 + 75 * done++ / Payload.Files.Count, "Unpacking " + file.Key + "...");
                string path = Path.Combine(staging, file.Key);
                Directory.CreateDirectory(Path.GetDirectoryName(path));
                zip.GetEntry(file.Key.Replace('\\', '/')).ExtractToFile(path);
                using (FileStream written = File.OpenRead(path))
                    if (BitConverter.ToString(sha.ComputeHash(written)).Replace("-", "") != file.Value)
                        throw new InvalidDataException(file.Key + " is damaged. Download Latch Setup again.");
            }
        }
    }

    void Swap(string staging, string old)
    {
        // The list goes last: until then an interrupted update is still known as the old build and can be repeated.
        List<string> files = new List<string>(Payload.Files.Keys);
        files.Add(Manifest.Name);
        if (Installed != null)
            foreach (string gone in Installed.Files.Keys)
                if (!Payload.Files.ContainsKey(gone) && File.Exists(Path.Combine(Dir, gone)))
                {
                    Step();
                    MoveUndoable(Path.Combine(Dir, gone), Path.Combine(old, gone));
                }
        foreach (string file in files)
        {
            Step();
            string target = Path.Combine(Dir, file);
            if (File.Exists(target)) MoveUndoable(target, Path.Combine(old, file));
            MoveUndoable(Path.Combine(staging, file), target);
        }
        if (Directory.Exists(old)) File.SetAttributes(old, FileAttributes.Directory | FileAttributes.Hidden);
        if (Installed != null) foreach (string gone in Installed.Files.Keys) RemoveEmptyParents(gone);
    }

    void Register()
    {
        string path = options.RegRoot + UninstallKey;
        Dictionary<string, object> before = null;
        using (RegistryKey key = Open(UninstallKey, false))
            if (key != null)
            {
                before = new Dictionary<string, object>();
                foreach (string name in key.GetValueNames()) before[name] = key.GetValue(name);
            }
        undo.Push(delegate
        {
            Registry.CurrentUser.DeleteSubKeyTree(path, false);
            if (before == null) return;
            using (RegistryKey key = Registry.CurrentUser.CreateSubKey(path))
                foreach (KeyValuePair<string, object> value in before) key.SetValue(value.Key, value.Value);
        });
        long size = 0;
        foreach (string file in Payload.Files.Keys) size += new FileInfo(Path.Combine(Dir, file)).Length;
        string uninstall = "\"" + Path.Combine(Dir, Uninstaller) + "\"";
        using (RegistryKey key = Registry.CurrentUser.CreateSubKey(path))
        {
            key.SetValue("DisplayName", "Latch");
            key.SetValue("DisplayVersion", Payload.Version);
            key.SetValue("Publisher", "Latch");
            key.SetValue("DisplayIcon", Path.Combine(Dir, "latch.exe"));
            key.SetValue("InstallLocation", Dir);
            key.SetValue("InstallDate", DateTime.Now.ToString("yyyyMMdd"));
            key.SetValue("UninstallString", uninstall);
            key.SetValue("QuietUninstallString", uninstall + " /S");
            key.SetValue("EstimatedSize", (int)(size / 1024), RegistryValueKind.DWord);
            key.SetValue("NoModify", 1, RegistryValueKind.DWord);
            key.SetValue("NoRepair", 1, RegistryValueKind.DWord);
        }
    }

    void CreateShortcuts(bool desktopShortcut)
    {
        string app = Path.Combine(Dir, "latch.exe"), guide = Path.Combine(Dir, Guide);
        Shortcut.Create(Path.Combine(startMenu, "Latch.lnk"), app, "Game recorder with Instant Replay");
        string guideLink = Path.Combine(startMenu, "Latch quick guide.lnk");
        if (File.Exists(guide)) Shortcut.Create(guideLink, guide, "What to try and how Latch works");
        else File.Delete(guideLink);
        if (desktopShortcut) Shortcut.Create(DesktopLink, app, "Game recorder with Instant Replay");
        else if (HasDesktopShortcut) File.Delete(DesktopLink);
    }

    /// A second start of the app only brings the first to the front.
    public void Launch() { Start("latch.exe", ""); }

    /// Starts the engine again if an update closed it. Before the app and complete when this returns: the app may
    /// start an engine too, but not when it finds one.
    void StartEngine()
    {
        if (!engineRan || Native.PipeExists(Running.PipeName)) return;
        Start("latch-engine.exe", "--background");
        for (int i = 0; i < 100 && !Native.PipeExists(Running.PipeName); i++) Thread.Sleep(100);
    }

    void Start(string program, string arguments)
    {
        // Not in the install folder: programs that Latch opens would inherit it and keep it in use.
        ProcessStartInfo start = new ProcessStartInfo(Path.Combine(Dir, program), arguments);
        start.UseShellExecute = false;
        start.CreateNoWindow = true;
        start.WorkingDirectory = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);
        Process.Start(start).Dispose();
    }

    public void Uninstall(bool deleteSettings)
    {
        if (Installed == null) throw new IOException("Latch is not installed in " + Dir + ".");
        Log.Write("uninstall " + Installed.Version + " from " + Dir);
        // Beside the folder, so that files in use, this program included, can be renamed out of it.
        string trash = Dir + ".removed-" + Guid.NewGuid().ToString("N").Substring(0, 8);
        try
        {
            CloseLatch();
            Progress(50, "Removing...");
            List<string> files = new List<string>(Installed.Files.Keys);
            files.Add(Manifest.Name);
            foreach (string file in files)
            {
                Step();
                if (File.Exists(Path.Combine(Dir, file))) MoveUndoable(Path.Combine(Dir, file), Path.Combine(trash, file));
            }
            undo.Clear();
        }
        catch (Exception)
        {
            RollBack();
            TryDelete(trash);
            throw;
        }
        foreach (string left in Leftovers())
        {
            if (TryDelete(left)) continue;
            foreach (string file in Directory.GetFiles(left, "*", SearchOption.AllDirectories))
                try { Native.Move(file, Path.Combine(trash, Path.GetFileName(left), file.Substring(left.Length + 1))); }
                catch (IOException error) { Log.Write(error.Message); }
            TryDelete(left);
        }
        foreach (string file in Installed.Files.Keys) RemoveEmptyParents(file);
        try { Unregister(); }
        catch (Exception error) { Log.Write("registry: " + error.Message); }
        RemoveShortcuts();
        if (deleteSettings) DeleteSettings();
        TryRemoveEmpty(Dir);
        if (!TryDelete(trash)) DeleteLater(trash);
        Log.Write("uninstalled");
        Progress(100, "");
    }

    /// The uninstall entry, and what the engine registers: start with Windows and the Vulkan layer. Entries that
    /// point elsewhere belong to another copy of Latch and stay.
    void Unregister()
    {
        using (RegistryKey key = Open(RunKey, true))
        {
            string run = key == null ? null : key.GetValue("Latch") as string;
            if (run != null && Inside(run.TrimStart('"')))
            {
                key.DeleteValue("Latch");
                using (RegistryKey approved = Open(StartupApprovedKey, true))
                    if (approved != null) approved.DeleteValue("Latch", false);
            }
        }
        using (RegistryKey key = Open(VulkanKey, true))
            if (key != null)
                foreach (string name in key.GetValueNames())
                    if (Inside(name)) key.DeleteValue(name);
        bool ours;
        using (RegistryKey key = Open(UninstallKey, false))
            ours = key != null && string.Equals(key.GetValue("InstallLocation") as string, Dir, StringComparison.OrdinalIgnoreCase);
        if (ours) Registry.CurrentUser.DeleteSubKeyTree(options.RegRoot + UninstallKey, false);
    }

    void RemoveShortcuts()
    {
        foreach (string link in new[] { Path.Combine(startMenu, "Latch.lnk"), Path.Combine(startMenu, "Latch quick guide.lnk"), DesktopLink })
            try { if (Inside(Shortcut.Target(link))) File.Delete(link); }
            catch (Exception error) { Log.Write(link + ": " + error.Message); }
        TryRemoveEmpty(startMenu);
    }

    static string SettingsFolder
    {
        get
        {
            string appdata = Environment.GetEnvironmentVariable("APPDATA");
            return Path.Combine(appdata ?? Environment.GetFolderPath(Environment.SpecialFolder.ApplicationData), "Latch");
        }
    }

    /// Only the files Latch writes: recordings can be in this folder too (engine settings.rs, `videos_folder`).
    static void DeleteSettings()
    {
        foreach (string file in new[] { "config.json", "app.json", "engine.log" })
            TryDelete(Path.Combine(SettingsFolder, file));
        TryRemoveEmpty(SettingsFolder);
    }

    /// Folders of earlier updates whose files a game still had loaded, or of one that was interrupted.
    IEnumerable<string> Leftovers()
    {
        List<string> found = new List<string>();
        if (!Directory.Exists(Dir)) return found;
        foreach (string folder in Directory.GetDirectories(Dir, ".*"))
            if (Regex.IsMatch(Path.GetFileName(folder), "^\\.(new|old)-[0-9a-f]{8}$")) found.Add(folder);
        return found;
    }

    /// Deletes a file or folder as far as possible; false if something is left.
    static bool TryDelete(string path)
    {
        try
        {
            if (File.Exists(path)) File.Delete(path);
            if (!Directory.Exists(path)) return true;
        }
        catch (Exception) { return false; }
        bool all = true;
        foreach (string entry in Directory.GetFileSystemEntries(path)) all &= TryDelete(entry);
        return all && TryRemoveEmpty(path);
    }

    static bool TryRemoveEmpty(string folder)
    {
        for (int attempt = 0; attempt < 5; attempt++)
        {
            try
            {
                if (!Directory.Exists(folder)) return true;
                if (Directory.GetFileSystemEntries(folder).Length > 0) return false;
                Directory.Delete(folder);
                return true;
            }
            catch (Exception) { Thread.Sleep(50); }
        }
        return false;
    }

    void RemoveEmptyParents(string file)
    {
        for (string parent = Path.GetDirectoryName(file); !string.IsNullOrEmpty(parent); parent = Path.GetDirectoryName(parent))
            if (!TryRemoveEmpty(Path.Combine(Dir, parent))) return;
    }

    /// This program cannot delete itself while it runs, nor a DLL that a game has loaded.
    void DeleteLater(string trash)
    {
        string own = Path.GetFileName(Application.ExecutablePath);
        foreach (string file in Directory.GetFiles(trash, "*", SearchOption.AllDirectories))
            if (Path.GetFileName(file) != own) GameHoldsFiles = true;
        if (GameHoldsFiles)
            using (RegistryKey key = Registry.CurrentUser.CreateSubKey(options.RegRoot + RunOnceKey))
                key.SetValue("LatchCleanup", "cmd.exe /d /c rd /s /q \"" + trash + "\"");
        ProcessStartInfo start = new ProcessStartInfo(Path.Combine(Environment.SystemDirectory, "cmd.exe"));
        start.Arguments = "/d /c for /l %i in (1,1,60) do @if exist \"%LATCH_TRASH%\" (ping -n 2 127.0.0.1 >nul & rd /s /q \"%LATCH_TRASH%\" 2>nul)";
        start.EnvironmentVariables["LATCH_TRASH"] = trash;
        start.UseShellExecute = false;
        start.CreateNoWindow = true;
        Process.Start(start).Dispose();
    }
}

class SetupForm : Form
{
    readonly Setup setup;
    readonly Label heading = new Label(), text = new Label(), status = new Label();
    readonly CheckBox first = new CheckBox(), second = new CheckBox();
    readonly ProgressBar bar = new ProgressBar();
    readonly Button go = new Button(), cancel = new Button();
    readonly bool updating;
    bool working;
    public bool Succeeded;

    public SetupForm(Setup setup, Options options)
    {
        this.setup = setup;
        updating = options.Update && !setup.Uninstalling;
        SuspendLayout();
        AutoScaleDimensions = new SizeF(96, 96);
        AutoScaleMode = AutoScaleMode.Dpi;
        Font = new Font("Segoe UI", 9f);
        BackColor = Color.White;
        ClientSize = new Size(480, 306);
        FormBorderStyle = FormBorderStyle.FixedSingle;
        MaximizeBox = false;
        StartPosition = FormStartPosition.CenterScreen;
        Text = setup.Uninstalling ? "Uninstall Latch" : "Latch Setup";
        Icon = Icon.ExtractAssociatedIcon(Application.ExecutablePath);

        PictureBox picture = new PictureBox();
        picture.SetBounds(24, 22, 40, 40);
        picture.SizeMode = PictureBoxSizeMode.Zoom;
        picture.Image = LargestIcon();
        heading.SetBounds(76, 22, 384, 40);
        heading.Font = new Font("Segoe UI", 15f);
        heading.TextAlign = ContentAlignment.MiddleLeft;
        text.SetBounds(24, 76, 432, 94);
        first.SetBounds(26, 172, 430, 22);
        second.SetBounds(26, 196, 430, 22);
        status.SetBounds(24, 172, 432, 20);
        status.AutoEllipsis = true;
        bar.SetBounds(24, 196, 432, 14);
        status.Visible = bar.Visible = false;

        Panel footer = new Panel();
        footer.BackColor = SystemColors.Control;
        footer.SetBounds(0, 250, 480, 56);
        go.SetBounds(264, 13, 96, 30);
        cancel.SetBounds(368, 13, 88, 30);
        go.UseVisualStyleBackColor = cancel.UseVisualStyleBackColor = true;
        cancel.Text = "Cancel";
        go.Click += delegate { Start(); };
        cancel.Click += delegate { Close(); };
        footer.Controls.AddRange(new Control[] { go, cancel });
        Controls.AddRange(new Control[] { picture, heading, text, first, second, status, bar, footer });
        AcceptButton = go;
        CancelButton = cancel;
        FormClosing += delegate(object sender, FormClosingEventArgs e) { e.Cancel = working; };

        if (setup.Uninstalling) ShowUninstall();
        else if (updating)
        {
            heading.Text = "Updating Latch";
            text.Visible = first.Visible = second.Visible = footer.Visible = false;
            status.Top = 78;
            bar.Top = 102;
            ClientSize = new Size(480, 140);
            Shown += delegate { Start(); };
        }
        else ShowInstall(options);
        ResumeLayout(false);
        PerformAutoScale();
    }

    /// The icon file holds PNG pictures, which the Icon class cannot draw; the last one is the largest.
    static Image LargestIcon()
    {
        using (Stream icon = Assembly.GetExecutingAssembly().GetManifestResourceStream("latch.ico"))
        using (BinaryReader reader = new BinaryReader(icon))
        {
            byte[] file = reader.ReadBytes((int)icon.Length);
            int entry = 6 + 16 * (BitConverter.ToUInt16(file, 4) - 1);
            int size = BitConverter.ToInt32(file, entry + 8), start = BitConverter.ToInt32(file, entry + 12);
            return Image.FromStream(new MemoryStream(file, start, size));
        }
    }

    void ShowInstall(Options options)
    {
        string build = setup.Payload.Version, before = setup.Installed == null ? null : setup.Installed.Version;
        string about;
        if (before == null)
        {
            heading.Text = "Install Latch";
            go.Text = "Install";
            about = "Latch records your games and keeps the last moments ready to save.\n\nVersion " + build
                + ". It is installed for you only and needs no administrator rights:\n" + setup.Dir;
        }
        else
        {
            bool older = string.CompareOrdinal(setup.Payload.Built, setup.Installed.Built) < 0;
            heading.Text = before == build ? "Reinstall Latch" : older ? "Go back to an older Latch" : "Update Latch";
            go.Text = before == build ? "Reinstall" : older ? "Replace" : "Update";
            about = "Installed:  " + before + "\nThis file:  " + build + (older ? "  (older)" : "")
                + "\n\nYour settings and recordings are kept. If Latch is running, it is closed first, and a running recording is saved.";
        }
        text.Text = about;
        first.Text = "Create a desktop shortcut";
        first.Checked = options.Desktop || setup.HasDesktopShortcut;
        second.Text = "Start Latch when finished";
        second.Checked = true;
    }

    void ShowUninstall()
    {
        heading.Text = "Uninstall Latch";
        go.Text = "Uninstall";
        text.Text = setup.Installed == null ? "Latch is not installed in\n" + setup.Dir
            : "This removes Latch " + setup.Installed.Version + " from this PC.\n\nYour recordings are kept. If Latch is running, it is closed first, and a running recording is saved.";
        go.Enabled = first.Visible = setup.Installed != null;
        first.Text = "Also delete my Latch settings";
        second.Visible = false;
    }

    void Start()
    {
        if (Succeeded)
        {
            if (second.Visible && second.Checked)
                try { setup.Launch(); }
                catch (Exception error) { MessageBox.Show(this, "Latch could not be started: " + error.Message, Text); }
            Close();
            return;
        }
        working = true;
        go.Enabled = cancel.Enabled = first.Visible = false;
        bool startAfter = second.Visible;
        second.Visible = false;
        status.Visible = bar.Visible = true;
        bool choice = first.Checked;
        setup.Progress = delegate(int percent, string what) { BeginInvoke((Action)delegate { ShowProgress(percent, what); }); };
        setup.Confirm = delegate(string question)
        {
            return (bool)Invoke((Func<bool>)delegate
            {
                return MessageBox.Show(this, question, Text, MessageBoxButtons.YesNo, MessageBoxIcon.Warning) == DialogResult.Yes;
            });
        };
        setup.Tell = delegate(string what)
        {
            Invoke((Action)delegate { MessageBox.Show(this, what, Text, MessageBoxButtons.OK, MessageBoxIcon.Warning); });
        };
        Thread worker = new Thread((ThreadStart)delegate
        {
            Exception failure = null;
            try
            {
                if (setup.Uninstalling) setup.Uninstall(choice);
                else if (updating) setup.Update();
                else setup.Install(choice);
            }
            catch (Exception error)
            {
                failure = error;
                Log.Write("FAILED: " + error);
            }
            BeginInvoke((Action)delegate { Finish(failure, startAfter); });
        });
        worker.SetApartmentState(ApartmentState.STA);
        worker.Start();
    }

    void ShowProgress(int percent, string what)
    {
        bar.Style = percent < 0 ? ProgressBarStyle.Marquee : ProgressBarStyle.Continuous;
        if (percent >= 0) bar.Value = percent;
        status.Text = what;
    }

    void Finish(Exception failure, bool startAfter)
    {
        working = false;
        if (updating)
        {
            Succeeded = failure == null;
            Close();
            return;
        }
        status.Visible = bar.Visible = false;
        go.Enabled = cancel.Enabled = true;
        if (failure != null)
        {
            // A second attempt needs a fresh start, so that it sees what is installed now.
            bool cancelled = failure is OperationCanceledException;
            heading.Text = cancelled ? "Cancelled" : setup.Uninstalling ? "Latch was not removed" : "Latch was not installed";
            text.Text = (cancelled ? "" : failure.Message + "\n\n") + "Nothing was changed. Open " + (setup.Uninstalling ? "the uninstaller" : "Latch Setup")
                + " again to retry." + (cancelled ? "" : "\n\nDetails: " + Log.File);
            go.Visible = false;
            cancel.Text = "Close";
            return;
        }
        Succeeded = true;
        cancel.Visible = false;
        go.Location = new Point(cancel.Right - go.Width, go.Top);
        go.Text = "Finish";
        go.Focus();
        heading.Text = setup.Uninstalling ? "Latch is removed" : setup.Installed == null ? "Latch is installed" : "Latch is up to date";
        text.Text = setup.Uninstalling ? "Your recordings are where they were."
            : "Version " + setup.Payload.Version + ".\n\nLatch is in the Start menu. Its engine shows a tray icon while it runs.";
        if (setup.GameHoldsFiles)
            text.Text += setup.Uninstalling ? "\n\nA running game still uses a Latch file, which goes when Windows starts next."
                : "\n\nA running game still uses the previous version. Restart the game before you record it.";
        second.Visible = startAfter;
    }
}
