use std::path::Path;
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND};
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_NATIVE, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook, UnhookWinEvent};
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_SYSTEM_FOREGROUND, GA_ROOTOWNER, GWL_EXSTYLE, GetAncestor, GetClassNameW,
    GetForegroundWindow, GetWindowLongW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WS_EX_TOOLWINDOW,
};
use windows::core::PWSTR;

use crate::output::sanitize_game_name;

static FOREGROUND: OnceLock<Mutex<String>> = OnceLock::new();
/// The application window the user was last working in, with its process id. Updated by the
/// existing foreground WinEvent hook (event-driven, no polling), read by the `foreground` capture
/// target when Latch or the shell is in front (arming from the tray popup). Validated when used.
static LAST_APP: Mutex<Option<(isize, u32)>> = Mutex::new(None);

/// Shell surfaces passed through on the way to the tray: taskbar, overflow flyout, Start, search,
/// notification centre, desktop. File Explorer folder windows are applications, not shell.
fn is_shell(process: &str, window: HWND) -> bool {
    match process.to_ascii_lowercase().as_str() {
        "shellexperiencehost"
        | "startmenuexperiencehost"
        | "searchhost"
        | "searchapp"
        | "lockapp" => true,
        "explorer" => {
            let mut class = [0u16; 32];
            let length = unsafe { GetClassNameW(window, &mut class) } as usize;
            String::from_utf16_lossy(&class[..length]) != "CabinetWClass"
        }
        _ => false,
    }
}

/// `window`'s top-level owner and process, if it is an application window a user works in:
/// not Latch, not the shell, not a tool window (overlays such as the NVIDIA or Steam overlay).
pub fn application(window: HWND) -> Option<(HWND, u32, String)> {
    let root = unsafe { GetAncestor(window, GA_ROOTOWNER) };
    let root = if root.is_invalid() { window } else { root };
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(root, Some(&mut pid)) };
    let tool = unsafe { GetWindowLongW(root, GWL_EXSTYLE) } as u32 & WS_EX_TOOLWINDOW.0 != 0;
    if pid == 0 || tool {
        return None;
    }
    let name = process_name(pid).ok()?;
    if name.to_ascii_lowercase().starts_with("latch") || is_shell(&name, root) {
        return None;
    }
    Some((root, pid, name))
}

/// The last application window, if it is still the same window of the same process.
pub fn last_application() -> Result<(HWND, u32), String> {
    let (window, pid) = LAST_APP
        .lock()
        .ok()
        .and_then(|last| *last)
        .ok_or("no application to capture: click into the game or app first, then arm")?;
    let window = HWND(window as *mut _);
    let mut owner = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut owner)) };
    // A closed window's handle can be reused by another window; the process id tells them apart.
    if !unsafe { IsWindow(Some(window)) }.as_bool() || owner != pid {
        return Err(
            "the app you were last using has closed; switch to the one to capture, then arm".into(),
        );
    }
    if unsafe { IsIconic(window) }.as_bool() || !unsafe { IsWindowVisible(window) }.as_bool() {
        let name = process_name(pid).unwrap_or_else(|_| "the last app".into());
        return Err(format!(
            "{name} is minimised or hidden; restore it, then arm"
        ));
    }
    Ok((window, pid))
}

fn note_foreground(window: HWND) {
    if let Some((root, pid, _)) = application(window) {
        if let Ok(mut last) = LAST_APP.lock() {
            *last = Some((root.0 as isize, pid));
        }
    }
}

pub fn initialize() {
    note_foreground(unsafe { GetForegroundWindow() });
    let name = foreground_game_name().unwrap_or_else(|_| "Other".into());
    *foreground().lock().expect("foreground lock poisoned") = name;
}

pub fn current_game_name() -> String {
    foreground()
        .lock()
        .map(|name| name.clone())
        .unwrap_or_else(|_| "Other".into())
}

pub fn foreground_game_name() -> Result<String, String> {
    game_name_for_window(unsafe { GetForegroundWindow() })
}

pub fn start_hook() -> Result<HWINEVENTHOOK, String> {
    let hook = unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(foreground_event),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        )
    };
    if hook.is_invalid() {
        Err(windows::core::Error::from_thread().to_string())
    } else {
        Ok(hook)
    }
}

pub fn stop_hook(hook: HWINEVENTHOOK) {
    unsafe {
        let _ = UnhookWinEvent(hook);
    }
}

fn foreground() -> &'static Mutex<String> {
    FOREGROUND.get_or_init(|| Mutex::new("Other".into()))
}

fn game_name_for_window(window: HWND) -> Result<String, String> {
    let mut process_id = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut process_id)) };
    if process_id == 0 {
        return Err("foreground window has no process".into());
    }
    process_name(process_id)
}

/// Sanitized executable stem used as the per-game folder name.
pub fn process_name(process_id: u32) -> Result<String, String> {
    let process = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) }
        .map_err(|error| error.to_string())?;
    let result = query_process_name(process);
    unsafe { CloseHandle(process) }.map_err(|error| error.to_string())?;
    result
}

fn query_process_name(process: HANDLE) -> Result<String, String> {
    let mut buffer = [0u16; 512];
    let mut length = buffer.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            process,
            PROCESS_NAME_NATIVE,
            PWSTR(buffer.as_mut_ptr()),
            &mut length,
        )
    }
    .map_err(|error| error.to_string())?;
    let path = String::from_utf16_lossy(&buffer[..length as usize]);
    let stem = Path::new(&path)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| "process image name has no executable stem".to_owned())?;
    Ok(sanitize_game_name(stem))
}

unsafe extern "system" fn foreground_event(
    _hook: HWINEVENTHOOK,
    _event: u32,
    window: HWND,
    _object_id: i32,
    _child_id: i32,
    _event_thread: u32,
    _event_time: u32,
) {
    note_foreground(window);
    crate::auto_capture::foreground_changed();
    crate::monitor::foreground_changed();
    if let Ok(name) = game_name_for_window(window) {
        *foreground().lock().expect("foreground lock poisoned") = name;
    }
}
