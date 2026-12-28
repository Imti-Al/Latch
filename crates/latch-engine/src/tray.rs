//! Notification-area icon: live status, a context menu and balloon notifications.
//!
//! Runs on the hotkey thread's message loop. It holds no recording state: the menu shows the last
//! status the engine published, and every action is a normal control-pipe request, exactly like a
//! hotkey or the CLI. Notifications are raised by the engine on state changes, so every control
//! method (hotkey, tray, CLI, future UI) produces the same feedback.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use latch_shared::{
    ControlCommand, ControlRequest, EngineConfig, EngineStatus, Hotkeys, NotificationGroup,
    NotificationKind, NotificationTypes, SidebarMonitor,
};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
    MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::{OpenProcess, PROCESS_TERMINATE, TerminateProcess};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetSystemMetricsForDpi, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_INFO, NIF_MESSAGE, NIF_TIP, NIIF_INFO, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW, NOTIFYICONIDENTIFIER, Shell_NotifyIconGetRect, Shell_NotifyIconW,
    ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, AppendMenuW, CreateIcon, CreatePopupMenu, CreateWindowExW,
    DefWindowProcW, DestroyIcon, DestroyMenu, DestroyWindow, FindWindowW, GetCursorPos,
    GetForegroundWindow, GetWindowThreadProcessId, HICON, KillTimer, MF_CHECKED, MF_GRAYED,
    MF_SEPARATOR, MF_STRING, PostMessageW, RegisterClassW, RegisterWindowMessageW, SM_CXSMICON,
    SW_SHOWNORMAL, SetForegroundWindow, SetTimer, TPM_BOTTOMALIGN, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_LBUTTONUP,
    WM_NULL, WM_RBUTTONUP, WM_TIMER, WNDCLASSW, WS_OVERLAPPED,
};
use windows::core::{HSTRING, PCWSTR, w};

const WM_TRAY: u32 = WM_APP + 1;
const WM_REFRESH: u32 = WM_APP + 2;
const WM_BALLOON: u32 = WM_APP + 3;
const WM_POPUP: u32 = WM_APP + 5;
const TIMER_POLL: usize = 1;
const ICON_ID: u32 = 1;
const POLL_MS: u32 = 2_000;
/// While the source can change: the change happens without a request that would publish it.
const SWITCH_POLL_MS: u32 = 1_000;

const ID_SAVE: u32 = 1;
const ID_REPLAY: u32 = 2;
const ID_RECORD: u32 = 3;
const ID_FOLDER: u32 = 4;
const ID_EXIT: u32 = 5;
const ID_AUTOSTART: u32 = 6;

#[derive(Clone)]
struct Settings {
    hotkeys: Hotkeys,
    folder: PathBuf,
    sidebar_monitor: SidebarMonitor,
}

static SETTINGS: OnceLock<Mutex<Settings>> = OnceLock::new();
static NOTIFICATIONS: AtomicBool = AtomicBool::new(true);
static TYPES: Mutex<Option<NotificationTypes>> = Mutex::new(None);
static DEMO: AtomicBool = AtomicBool::new(false);
static TICKS: AtomicU32 = AtomicU32::new(0);
static WINDOW: AtomicIsize = AtomicIsize::new(0);
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static STATUS: Mutex<Option<EngineStatus>> = Mutex::new(None);
static BALLOONS: Mutex<VecDeque<(NotificationKind, String, String)>> = Mutex::new(VecDeque::new());
/// Pixel size the icons were drawn at, and their HICON handles (as integers) for idle, replay
/// armed and recording.
static ICONS: Mutex<(i32, [isize; 3])> = Mutex::new((0, [0; 3]));

pub fn init(config: &EngineConfig, folder: PathBuf) {
    let _ = SETTINGS.set(Mutex::new(Settings {
        hotkeys: config.hotkeys.clone(),
        folder: folder.clone(),
        sidebar_monitor: config.sidebar_monitor.clone(),
    }));
    apply_config(config, folder);
    // Benchmark hooks: force the overlay on and raise a
    // demo notification every few seconds without touching any engine state.
    let forced = std::env::var_os("LATCH_OVERLAY_NOTIFICATIONS").is_some();
    if config.overlay_notifications || forced {
        eprintln!(
            "overlay notifications on{}",
            if forced { " (benchmark override)" } else { "" }
        );
    }
    DEMO.store(
        std::env::var_os("LATCH_OVERLAY_DEMO").is_some(),
        Ordering::Relaxed,
    );
}

/// Applies settings that are safe to change without rebuilding capture or the tray window.
pub fn apply_config(config: &EngineConfig, folder: PathBuf) {
    NOTIFICATIONS.store(config.notifications, Ordering::Relaxed);
    if let Ok(mut types) = TYPES.lock() {
        *types = Some(config.notification_types);
    }
    let forced = std::env::var_os("LATCH_OVERLAY_NOTIFICATIONS").is_some();
    crate::overlay::configure(
        config.overlay_notifications || forced,
        config.appearance.theme,
        config.notification_position,
        config.notification_seconds,
    );
    if let Some(settings) = SETTINGS.get().and_then(|settings| settings.lock().ok()) {
        let mut settings = settings;
        settings.hotkeys = config.hotkeys.clone();
        settings.folder = folder;
        settings.sidebar_monitor = config.sidebar_monitor.clone();
    }
}

/// Called by the engine whenever it answers a request; refreshes icon and tooltip.
pub fn publish(status: &EngineStatus) {
    if let Ok(mut current) = STATUS.lock() {
        *current = Some(status.clone());
    }
    post(WM_REFRESH);
}

/// The switch a notification of this kind obeys; `None` is always shown.
fn group(kind: NotificationKind) -> Option<NotificationGroup> {
    Some(match kind {
        NotificationKind::CaptureStarted | NotificationKind::CaptureEnded => {
            NotificationGroup::Capture
        }
        NotificationKind::ReplayOn | NotificationKind::ReplayOff => NotificationGroup::Replay,
        NotificationKind::ReplaySaved => NotificationGroup::ReplaySaved,
        NotificationKind::RecordingStarted | NotificationKind::RecordingSaved => {
            NotificationGroup::Recording
        }
        NotificationKind::ScreenshotSaved => NotificationGroup::Screenshot,
        NotificationKind::Error => NotificationGroup::Problems,
        NotificationKind::Info => return None,
    })
}

/// Tells the UIs, and shows it to the user as far as the settings allow.
pub fn notify(kind: NotificationKind, title: &str, text: &str) {
    notify_about(group(kind), kind, title, text);
}

/// `notify` for a message whose kind does not say which switch it belongs to.
pub fn notify_about(
    group: Option<NotificationGroup>,
    kind: NotificationKind,
    title: &str,
    text: &str,
) {
    crate::events::notify(kind, title, text);
    if !NOTIFICATIONS.load(Ordering::Relaxed) || WINDOW.load(Ordering::Relaxed) == 0 {
        return;
    }
    let types = TYPES.lock().ok().and_then(|types| *types);
    if let (Some(group), Some(types)) = (group, types)
        && !types.shows(group)
    {
        return;
    }
    if let Ok(mut queue) = BALLOONS.lock() {
        queue.push_back((kind, title.to_owned(), text.to_owned()));
        // The queue is shown one at a time; a backlog would only replay stale news.
        while queue.len() > 3 {
            queue.pop_front();
        }
    }
    post(WM_BALLOON);
}

fn post(message: u32) {
    let window = WINDOW.load(Ordering::Relaxed);
    if window != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(window as *mut _)), message, WPARAM(0), LPARAM(0));
        }
    }
}

/// Creates the hidden window and the icon on the calling thread, which must pump messages.
pub fn create() -> Option<HWND> {
    match build() {
        Ok(window) => Some(window),
        Err(error) => {
            eprintln!("tray icon unavailable: {error}");
            None
        }
    }
}

fn build() -> Result<HWND, String> {
    unsafe {
        let instance = GetModuleHandleW(None).map_err(|error| format!("module handle: {error}"))?;
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance.into(),
            lpszClassName: w!("LatchTray"),
            ..Default::default()
        };
        if RegisterClassW(&class) == 0 {
            return Err(format!(
                "RegisterClassW: {}",
                windows::core::Error::from_thread()
            ));
        }
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            w!("LatchTray"),
            w!("Latch"),
            WS_OVERLAPPED,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )
        .map_err(|error| format!("CreateWindowExW: {error}"))?;
        TASKBAR_CREATED.store(
            RegisterWindowMessageW(w!("TaskbarCreated")),
            Ordering::Relaxed,
        );
        WINDOW.store(window.0 as isize, Ordering::Relaxed);
        crate::overlay::create(instance.into());
        if add_icon(window) {
            eprintln!("tray icon added (window {:?})", window.0);
        } else {
            eprintln!(
                "could not add the notification-area icon: {}",
                windows::core::Error::from_thread()
            );
        }
        SetTimer(Some(window), TIMER_POLL, POLL_MS, None);
        Ok(window)
    }
}

pub fn destroy(window: Option<HWND>) {
    let Some(window) = window else {
        return;
    };
    WINDOW.store(0, Ordering::Relaxed);
    crate::overlay::destroy();
    unsafe {
        let _ = KillTimer(Some(window), TIMER_POLL);
        let mut data = icon_data(window);
        let _ = Shell_NotifyIconW(NIM_DELETE, &mut data);
        let _ = DestroyWindow(window);
        if let Ok(mut icons) = ICONS.lock() {
            destroy_icons(&icons.1);
            *icons = (0, [0; 3]);
        }
    }
}

fn icon_data(window: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: window,
        uID: ICON_ID,
        ..Default::default()
    }
}

fn copy_wide(target: &mut [u16], text: &str) {
    let units: Vec<u16> = text.encode_utf16().take(target.len() - 1).collect();
    target[..units.len()].copy_from_slice(&units);
    target[units.len()] = 0;
}

/// Only on a change: setting a timer again restarts its interval.
unsafe fn pace_poll(window: HWND) {
    static CURRENT: AtomicU32 = AtomicU32::new(POLL_MS);
    let wanted = if current_status().can_switch_source {
        SWITCH_POLL_MS
    } else {
        POLL_MS
    };
    if CURRENT.swap(wanted, Ordering::Relaxed) != wanted {
        unsafe { SetTimer(Some(window), TIMER_POLL, wanted, None) };
    }
}

fn current_status() -> EngineStatus {
    STATUS
        .lock()
        .ok()
        .and_then(|status| status.clone())
        .unwrap_or_default()
}

#[derive(Clone, Copy, PartialEq)]
enum IconState {
    Idle,
    Armed,
    Recording,
}

/// The icon size of the monitor that has the taskbar, which follows its scaling.
fn small_icon_size() -> i32 {
    unsafe {
        let taskbar = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()).unwrap_or_default();
        let monitor = MonitorFromWindow(taskbar, MONITOR_DEFAULTTOPRIMARY);
        let (mut dpi, mut dpi_y) = (96, 96);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
        GetSystemMetricsForDpi(SM_CXSMICON, dpi).max(16)
    }
}

fn destroy_icons(icons: &[isize; 3]) {
    for icon in icons.iter().filter(|icon| **icon != 0) {
        let _ = unsafe { DestroyIcon(HICON(*icon as *mut _)) };
    }
}

/// The icon of the engine's state, drawn again when the size Windows wants has changed.
fn icon_for(status: &EngineStatus) -> HICON {
    let index = if status.recording {
        2
    } else if status.capturing && status.replay_enabled {
        1
    } else {
        0
    };
    let size = small_icon_size();
    let Ok(mut icons) = ICONS.lock() else {
        return HICON::default();
    };
    if icons.0 != size {
        // The shell keeps its own copy of an icon it was given.
        destroy_icons(&icons.1);
        *icons = (
            size,
            [IconState::Idle, IconState::Armed, IconState::Recording]
                .map(|state| make_icon(size, state)),
        );
    }
    HICON(icons.1[index] as *mut _)
}

fn clock(seconds: f64) -> String {
    let seconds = seconds as u64;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn headline(status: &EngineStatus) -> String {
    if !status.capturing {
        return format!("Latch: not capturing ({})", status.capture_target.label());
    }
    let game = status.captured().unwrap_or("game");
    let replay = if status.replay_enabled {
        format!("replay {} buffered", clock(status.retained_seconds))
    } else {
        "replay paused".into()
    };
    let recording = if status.recording {
        " · recording"
    } else {
        ""
    };
    format!("{game} · {replay}{recording}")
}

unsafe fn add_icon(window: HWND) -> bool {
    let status = current_status();
    let mut data = icon_data(window);
    data.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    data.uCallbackMessage = WM_TRAY;
    data.hIcon = icon_for(&status);
    copy_wide(&mut data.szTip, &headline(&status));
    unsafe { Shell_NotifyIconW(NIM_ADD, &mut data) }.as_bool()
}

unsafe fn refresh(window: HWND) {
    let status = current_status();
    let mut data = icon_data(window);
    data.uFlags = NIF_ICON | NIF_TIP;
    data.hIcon = icon_for(&status);
    copy_wide(&mut data.szTip, &headline(&status));
    let _ = unsafe { Shell_NotifyIconW(NIM_MODIFY, &mut data) };
}

unsafe fn balloon(window: HWND) {
    let next = BALLOONS.lock().ok().and_then(|mut queue| queue.pop_front());
    let Some((kind, title, text)) = next else {
        return;
    };
    if crate::overlay::active() {
        return crate::overlay::show(kind, &title, &text);
    }
    let mut data = icon_data(window);
    data.uFlags = NIF_INFO;
    data.dwInfoFlags = NIIF_INFO;
    copy_wide(&mut data.szInfoTitle, &title);
    copy_wide(&mut data.szInfo, &text);
    if !unsafe { Shell_NotifyIconW(NIM_MODIFY, &mut data) }.as_bool() {
        eprintln!("notification rejected by Windows: {title}: {text}");
    }
}

static POPUP_PID: AtomicU32 = AtomicU32::new(0);
static POPUP_CLOSED: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// Opens the Latch popup next to the icon. It is its own process, so it costs nothing while
/// closed and cannot affect capture. Falls back to the plain menu if the popup is not installed.
unsafe fn show_popup(window: HWND) {
    let exe = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("latch-popup.exe")))
        .filter(|exe| exe.exists());
    let Some(exe) = exe else {
        eprintln!("latch-popup.exe not found next to the engine; showing the menu");
        return unsafe { show_menu(window) };
    };
    // The click that closes the popup (focus loss) also arrives here as an icon click: ignore it.
    let just_closed = POPUP_CLOSED
        .lock()
        .ok()
        .and_then(|closed| *closed)
        .is_some_and(|closed| closed.elapsed() < std::time::Duration::from_millis(400));
    if POPUP_PID.load(Ordering::Relaxed) != 0 || just_closed {
        return;
    }
    let id = NOTIFYICONIDENTIFIER {
        cbSize: std::mem::size_of::<NOTIFYICONIDENTIFIER>() as u32,
        hWnd: window,
        uID: ICON_ID,
        ..Default::default()
    };
    // The icon's own rectangle is right even when it was opened with the keyboard.
    // In the overflow flyout this is the icon's place in the flyout, not on the taskbar.
    let rect = unsafe { Shell_NotifyIconGetRect(&id) }.unwrap_or_else(|_| {
        let mut point = POINT::default();
        let _ = unsafe { GetCursorPos(&mut point) };
        windows::Win32::Foundation::RECT {
            left: point.x,
            top: point.y,
            right: point.x,
            bottom: point.y,
        }
    });
    let Ok(mut child) = std::process::Command::new(&exe)
        .arg("--popup")
        .args([rect.left, rect.top, rect.right, rect.bottom].map(|v| v.to_string()))
        .spawn()
    else {
        eprintln!("popup could not start; showing the menu");
        return unsafe { show_menu(window) };
    };
    let _ = unsafe { AllowSetForegroundWindow(child.id()) };
    POPUP_PID.store(child.id(), Ordering::Relaxed);
    std::thread::spawn(move || {
        match child.wait() {
            Ok(status) if !status.success() => eprintln!("popup exited abnormally: {status}"),
            Err(error) => eprintln!("popup wait failed: {error}"),
            _ => {}
        }
        POPUP_PID.store(0, Ordering::Relaxed);
        if let Ok(mut closed) = POPUP_CLOSED.lock() {
            *closed = Some(std::time::Instant::now());
        }
    });
}

/// The shortcut's way to the popup: opens it as a click on the icon does, or closes the open one.
/// The tray's thread does it, since that one received the keys and may hand out the focus.
pub fn toggle_popup() {
    post(WM_POPUP);
}

/// Asks the window with this title to close, if it belongs to our child `pid`.
fn close_child(title: PCWSTR, pid: u32) -> bool {
    unsafe {
        let Ok(window) = FindWindowW(None, title) else {
            return false;
        };
        let mut window_pid = 0;
        GetWindowThreadProcessId(window, Some(&mut window_pid));
        window_pid == pid && PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)).is_ok()
    }
}

static SIDEBAR_PID: AtomicU32 = AtomicU32::new(0);
static SIDEBAR_TOGGLE: Mutex<()> = Mutex::new(());

/// Opens/closes the whole in-game overlay. Its monitor is determined before the child can take
/// focus; once closed there is no overlay process, renderer or IPC subscription left running.
pub fn toggle_sidebar() {
    let Ok(_guard) = SIDEBAR_TOGGLE.lock() else {
        return;
    };
    let pid = SIDEBAR_PID.load(Ordering::Relaxed);
    if pid != 0 {
        if close_child(w!("Latch Sidebar"), pid) {
            return;
        }
        unsafe {
            if let Ok(process) = OpenProcess(PROCESS_TERMINATE, false, pid) {
                // A very fast second press can precede Slint's native window. Only our child is
                // terminated; it has no state to save and cannot own capture.
                let _ = TerminateProcess(process, 0);
                let _ = CloseHandle(process);
            }
        }
        return;
    }
    let exe = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|dir| dir.join("latch-overlay.exe")))
        .filter(|exe| exe.exists());
    let Some(exe) = exe else {
        eprintln!("latch-overlay.exe not found next to the engine; sidebar hotkey ignored");
        return;
    };
    let Some(monitor) = sidebar_monitor() else {
        eprintln!("sidebar could not determine its monitor");
        return;
    };
    let Ok(mut child) = std::process::Command::new(&exe)
        .arg("--sidebar")
        .args(monitor.map(|value| value.to_string()))
        .spawn()
    else {
        eprintln!("sidebar could not start");
        return;
    };
    let _ = unsafe { AllowSetForegroundWindow(child.id()) };
    SIDEBAR_PID.store(child.id(), Ordering::Relaxed);
    std::thread::spawn(move || {
        match child.wait() {
            Ok(status) if !status.success() => eprintln!("sidebar exited abnormally: {status}"),
            Err(error) => eprintln!("sidebar wait failed: {error}"),
            _ => {}
        }
        SIDEBAR_PID.store(0, Ordering::Relaxed);
    });
}

fn sidebar_monitor() -> Option<[i32; 4]> {
    let choice = SETTINGS
        .get()
        .and_then(|settings| settings.lock().ok())
        .map(|settings| settings.sidebar_monitor.clone())
        .unwrap_or_default();
    unsafe {
        let chosen = match choice {
            SidebarMonitor::Focused => None,
            SidebarMonitor::Mouse => {
                let mut pointer = POINT::default();
                GetCursorPos(&mut pointer)
                    .ok()
                    .map(|()| MonitorFromPoint(pointer, MONITOR_DEFAULTTONEAREST))
            }
            // Without a window Windows answers with the main display.
            SidebarMonitor::Primary => {
                Some(MonitorFromWindow(HWND::default(), MONITOR_DEFAULTTOPRIMARY))
            }
            SidebarMonitor::Display { name } => crate::targets::display_named(&name),
        };
        let monitor = chosen
            .unwrap_or_else(|| MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTONEAREST));
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(monitor, &mut info).as_bool().then_some([
            info.rcMonitor.left,
            info.rcMonitor.top,
            info.rcMonitor.right,
            info.rcMonitor.bottom,
        ])
    }
}

unsafe fn show_menu(window: HWND) {
    let status = current_status();
    let settings = SETTINGS
        .get()
        .and_then(|settings| settings.lock().ok().map(|settings| settings.clone()));
    let key = |pick: fn(&Hotkeys) -> &String| {
        settings
            .as_ref()
            .map(|settings| format!("\t{}", pick(&settings.hotkeys)))
            .unwrap_or_default()
    };
    let Ok(menu) = (unsafe { CreatePopupMenu() }) else {
        return;
    };
    let item = |flags, id: u32, text: String| unsafe {
        let _ = AppendMenuW(menu, flags, id as usize, &HSTRING::from(text));
    };
    item(MF_STRING | MF_GRAYED, 0, headline(&status));
    unsafe {
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    }
    let armed = status.capturing;
    let gray = |enabled: bool| {
        if enabled {
            Default::default()
        } else {
            MF_GRAYED
        }
    };
    item(
        MF_STRING | gray(armed && status.retained_seconds > 0.0),
        ID_SAVE,
        format!("Save replay{}", key(|hotkeys| &hotkeys.save_replay)),
    );
    let replay_label = if armed {
        "Instant Replay".to_owned()
    } else {
        format!(
            "Instant Replay (arm in a game: {})",
            settings
                .as_ref()
                .map_or("", |settings| settings.hotkeys.toggle_replay.as_str())
        )
    };
    item(
        MF_STRING
            | gray(armed)
            | if armed && status.replay_enabled {
                MF_CHECKED
            } else {
                Default::default()
            },
        ID_REPLAY,
        replay_label,
    );
    item(
        MF_STRING | gray(armed),
        ID_RECORD,
        format!(
            "{}{}",
            if status.recording {
                "Stop recording"
            } else {
                "Start recording"
            },
            key(|hotkeys| &hotkeys.toggle_recording)
        ),
    );
    unsafe {
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    }
    item(MF_STRING, ID_FOLDER, "Open recordings folder".into());
    item(
        MF_STRING
            | if status.autostart {
                MF_CHECKED
            } else {
                Default::default()
            },
        ID_AUTOSTART,
        "Start with Windows".into(),
    );
    item(MF_STRING, ID_EXIT, "Exit Latch".into());

    let mut point = POINT::default();
    let _ = unsafe { GetCursorPos(&mut point) };
    // The menu only dismisses on an outside click if the owner window is foreground.
    let _ = unsafe { SetForegroundWindow(window) };
    let choice = unsafe {
        TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN,
            point.x,
            point.y,
            Some(0),
            window,
            None,
        )
    };
    unsafe {
        let _ = PostMessageW(Some(window), WM_NULL, WPARAM(0), LPARAM(0));
        let _ = DestroyMenu(menu);
    }
    run(choice.0 as u32, &status);
}

/// Every action is an ordinary control request, issued off the message thread.
fn run(command: u32, status: &EngineStatus) {
    let request = match command {
        ID_SAVE => Some(ControlCommand::SaveReplay),
        ID_REPLAY => Some(ControlCommand::SetReplayEnabled {
            enabled: !status.replay_enabled,
        }),
        ID_RECORD => Some(if status.recording {
            ControlCommand::StopRecording
        } else {
            ControlCommand::StartRecording {
                include_replay: true,
            }
        }),
        ID_EXIT => Some(ControlCommand::Shutdown),
        ID_AUTOSTART => Some(ControlCommand::SetAutostart {
            enabled: !status.autostart,
        }),
        ID_FOLDER => {
            let folder = SETTINGS
                .get()
                .and_then(|settings| settings.lock().ok().map(|settings| settings.folder.clone()));
            if let Some(folder) = folder {
                let _ = std::fs::create_dir_all(&folder);
                unsafe {
                    ShellExecuteW(
                        None,
                        w!("open"),
                        &HSTRING::from(folder.as_os_str()),
                        PCWSTR::null(),
                        PCWSTR::null(),
                        SW_SHOWNORMAL,
                    );
                }
            }
            None
        }
        _ => None,
    };
    if let Some(command) = request {
        std::thread::spawn(move || {
            // Failures are reported by the engine as notifications.
            let _ = crate::control::request(&ControlRequest::new(200, command));
        });
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_TRAY => {
            let event = lparam.0 as u32 & 0xffff;
            if event == WM_RBUTTONUP || event == WM_LBUTTONUP {
                unsafe { show_popup(window) };
            }
            LRESULT(0)
        }
        WM_POPUP => {
            match POPUP_PID.load(Ordering::Relaxed) {
                0 => unsafe { show_popup(window) },
                // Pressed before its window exists: it stays open.
                pid => _ = close_child(w!("Latch Popup"), pid),
            }
            LRESULT(0)
        }
        WM_REFRESH => {
            unsafe { refresh(window) };
            unsafe { pace_poll(window) };
            LRESULT(0)
        }
        WM_BALLOON => {
            unsafe { balloon(window) };
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_POLL => {
            if DEMO.load(Ordering::Relaxed) && TICKS.fetch_add(1, Ordering::Relaxed) % 3 == 0 {
                notify(
                    NotificationKind::Info,
                    "Latch overlay test",
                    "benchmark notification",
                );
            }
            // Asking the engine also lets it notice a closed game and tell the user.
            std::thread::spawn(|| {
                let _ =
                    crate::control::request(&ControlRequest::new(201, ControlCommand::QueryStatus));
            });
            LRESULT(0)
        }
        WM_COMMAND => LRESULT(0),
        WM_DESTROY => LRESULT(0),
        _ if message == TASKBAR_CREATED.load(Ordering::Relaxed) && message != 0 => {
            // Explorer restarted: its notification area is empty again.
            unsafe { add_icon(window) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

/// The app's mark (`latch-shared/assets/latch.png`) without its tile: an open ring with an arrow
/// head, as top-down BGRA. The colour says what the engine is doing, and so does the dot inside:
/// none when idle, small while replay is armed, large while recording.
fn icon_pixels(size: i32, state: IconState) -> Vec<u8> {
    let (rgb, dot): ([u8; 3], f32) = match state {
        IconState::Idle => ([0x80, 0x8a, 0x96], 0.0),
        IconState::Armed => ([0x2e, 0xa8, 0x5a], 0.12),
        IconState::Recording => ([0xe8, 0x48, 0x3e], 0.22),
    };
    // Fractions of the size. The ring sits low to leave room for the arrow head at its top.
    const MIDDLE: (f32, f32) = (0.5, 0.53);
    const RADIUS: f32 = 0.38;
    const WIDTH: f32 = 0.135;
    const HEAD: f32 = 0.15;
    let inside = |x: f32, y: f32| {
        let (dx, dy) = (x - MIDDLE.0, y - MIDDLE.1);
        let distance = dx.hypot(dy);
        // Clockwise from three o'clock; open from twelve to about two.
        let angle = dy.atan2(dx).to_degrees().rem_euclid(360.0);
        let ring = (distance - RADIUS).abs() <= WIDTH / 2.0 && !(270.0..340.0).contains(&angle);
        let from_top = y - (MIDDLE.1 - RADIUS);
        let head = dx >= 0.0 && dx / (HEAD * 1.25) + from_top.abs() / HEAD <= 1.0;
        ring || head || distance <= dot
    };
    const SAMPLES: i32 = 8;
    let mut pixels = Vec::with_capacity((size * size * 4) as usize);
    for y in 0..size {
        for x in 0..size {
            let covered = (0..SAMPLES * SAMPLES)
                .filter(|sample| {
                    let at = |pixel: i32, part: i32| {
                        (pixel as f32 + (part as f32 + 0.5) / SAMPLES as f32) / size as f32
                    };
                    inside(at(x, sample % SAMPLES), at(y, sample / SAMPLES))
                })
                .count() as i32;
            let alpha = (covered * 255 / (SAMPLES * SAMPLES)) as u8;
            pixels.extend_from_slice(&[rgb[2], rgb[1], rgb[0], alpha]);
        }
    }
    pixels
}

fn make_icon(size: i32, state: IconState) -> isize {
    let pixels = icon_pixels(size, state);
    // One bit per pixel in rows of whole words; the alpha channel decides what shows.
    let mask = vec![0u8; ((size + 15) / 16 * 2 * size) as usize];
    unsafe {
        CreateIcon(None, size, size, 1, 32, mask.as_ptr(), pixels.as_ptr())
            .map(|icon| icon.0 as isize)
            .unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::tests::{look_dir, write_bmp};

    const STATES: [IconState; 3] = [IconState::Idle, IconState::Armed, IconState::Recording];

    #[test]
    fn states_differ_in_shape_and_not_only_in_colour() {
        for size in [16, 20, 24, 32, 48] {
            let shapes = STATES.map(|state| {
                let pixels = icon_pixels(size, state);
                pixels.chunks_exact(4).map(|p| u32::from(p[3])).sum::<u32>()
            });
            assert!(
                shapes[0] < shapes[1] && shapes[1] < shapes[2],
                "{size}: {shapes:?}"
            );
        }
    }

    /// One picture per size: the three states on a dark and on a light taskbar.
    #[test]
    fn icons_can_be_looked_at() {
        let Some(dir) = look_dir() else {
            return;
        };
        for size in [16, 20, 24, 32, 48] {
            let (cell, width) = (size * 3 / 2, size * 9 / 2);
            let mut sheet = Vec::new();
            for background in [0x20u8, 0xf3] {
                let icons = STATES.map(|state| icon_pixels(size, state));
                for y in 0..cell {
                    for x in 0..width {
                        let (icon, x, y) = ((x / cell) as usize, x % cell - size / 4, y - size / 4);
                        let mut pixel = [background, background, background, 255];
                        if (0..size).contains(&x) && (0..size).contains(&y) {
                            let at = ((y * size + x) * 4) as usize;
                            let source = &icons[icon][at..at + 4];
                            let alpha = u32::from(source[3]);
                            for c in 0..3 {
                                pixel[c] = ((u32::from(source[c]) * alpha
                                    + u32::from(background) * (255 - alpha))
                                    / 255) as u8;
                            }
                        }
                        sheet.extend_from_slice(&pixel);
                    }
                }
            }
            write_bmp(
                &dir.join(format!("tray-{size}.bmp")),
                width,
                cell * 2,
                &sheet,
            );
        }
    }
}
