//! Capture-target resolution: which window or monitor a capture arms on.

use latch_shared::{
    CaptureSources, CaptureTarget, MonitorInfo, SecondSource, WindowInfo, program_key,
};
use windows::Win32::Foundation::{HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    DEVMODEW, ENUM_CURRENT_SETTINGS, EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW,
    HDC, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetForegroundWindow, GetWindow, GetWindowLongW,
    GetWindowRect, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, WS_BORDER,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_MAXIMIZE,
};
use windows::core::{BOOL, PCWSTR};

use crate::profiles::process_name;
use crate::session::SecondView;

/// Raw handles as integers: HWND/HMONITOR are plain ids, but raw pointers are not `Send`.
#[derive(Clone, Copy)]
pub enum Source {
    Window(isize),
    Monitor(isize),
}

/// The process (0 for a display) and the thing to capture. An explicit `pid` beats the setting.
pub fn resolve(pid: Option<u32>, target: &CaptureTarget) -> Result<(u32, Source), String> {
    let of_process = |pid: u32| {
        largest_window(pid)
            .map(|window| (pid, Source::Window(window.0 as isize)))
            .ok_or_else(|| format!("process {pid} has no visible top-level window"))
    };
    match (pid, target) {
        (Some(pid), _) => of_process(pid),
        (None, CaptureTarget::Foreground) => {
            // The app in front; when that is Latch or the shell (arming from the tray popup), the
            // application the user was working in just before.
            let (window, pid) = match crate::profiles::application(unsafe { GetForegroundWindow() }) {
                Some((window, pid, _)) => (window, pid),
                None => crate::profiles::last_application()?,
            };
            Ok((pid, Source::Window(window.0 as isize)))
        }
        (None, CaptureTarget::AnyGame) => fullscreen_window()
            .map(|(pid, window)| (pid, Source::Window(window.0 as isize)))
            .ok_or_else(|| {
                "no fullscreen or borderless window found; for a windowed game choose the Window or Foreground target".into()
            }),
        (None, CaptureTarget::Window { exe }) => {
            let wanted = exe.trim_end_matches(".exe").to_ascii_lowercase();
            let pid = windows_of_interest()
                .into_iter()
                .find(|(_, pid)| {
                    process_name(*pid).is_ok_and(|name| name.eq_ignore_ascii_case(&wanted))
                })
                .map(|(_, pid)| pid)
                .ok_or_else(|| format!("no window of {exe} is open"))?;
            of_process(pid)
        }
        (None, CaptureTarget::Display { index }) => monitors()
            .into_iter()
            .nth(*index as usize)
            .map(|(handle, _)| (0, Source::Monitor(handle.0 as isize)))
            .ok_or_else(|| format!("display {index} does not exist")),
    }
}

/// What `second` names right now, for a capture of the game `game_pid` armed on `game_source`.
pub fn second_view(
    game_pid: u32,
    game_source: Source,
    second: &SecondSource,
) -> Result<SecondView, String> {
    let display = |wanted: &dyn Fn(HMONITOR, &MonitorInfo) -> bool| {
        monitors()
            .into_iter()
            .find(|(monitor, info)| wanted(*monitor, info))
            .map(|(monitor, info)| SecondView {
                source: Source::Monitor(monitor.0 as isize),
                window: None,
                label: format!("Display {}", info.index + 1),
            })
    };
    match second {
        SecondSource::GameDisplay => {
            let game = match game_source {
                Source::Window(known) => {
                    display_of(shown_window(game_pid, Some(known)).unwrap_or(known))
                }
                monitor => monitor,
            };
            let Source::Monitor(game) = game else {
                return Err("the game's display is unknown".into());
            };
            display(&|monitor, _| monitor.0 as isize == game)
                .ok_or_else(|| "the game's display is not connected".into())
        }
        SecondSource::Display { name } => display(&|_, info| info.name == *name)
            .ok_or_else(|| "the display chosen as second source is not connected".into()),
        SecondSource::Window { exe } => {
            let wanted = program_key(exe);
            let mut game = false;
            // `windows_of_interest` never lists Latch's own windows.
            for (_, pid) in windows_of_interest() {
                let Ok(name) = process_name(pid) else {
                    continue;
                };
                if program_key(&name) != wanted {
                    continue;
                }
                if pid == game_pid {
                    game = true;
                    continue;
                }
                let window = largest_window(pid)
                    .ok_or_else(|| format!("no window of {exe} is open"))?
                    .0 as isize;
                return Ok(SecondView {
                    source: Source::Window(window),
                    window: Some(window),
                    label: name,
                });
            }
            Err(if game {
                format!("{exe} is the game being captured")
            } else {
                format!("no window of {exe} is open")
            })
        }
    }
}

/// The display Windows calls `name` (`MonitorInfo::name`), while it is connected.
pub fn display_named(name: &str) -> Option<HMONITOR> {
    monitors()
        .into_iter()
        .find(|(_, info)| info.name == name)
        .map(|(monitor, _)| monitor)
}

/// The display a window is on.
pub fn display_of(window: isize) -> Source {
    let monitor = unsafe { MonitorFromWindow(HWND(window as *mut _), MONITOR_DEFAULTTONEAREST) };
    Source::Monitor(monitor.0 as isize)
}

pub fn sources() -> CaptureSources {
    let mut windows: Vec<WindowInfo> = Vec::new();
    for (window, pid) in windows_of_interest() {
        let mut title = [0u16; 256];
        let length = unsafe { GetWindowTextW(window, &mut title) } as usize;
        let (Ok(exe), true) = (process_name(pid), length > 0) else {
            continue;
        };
        if !windows.iter().any(|known| known.exe == exe) {
            windows.push(WindowInfo {
                exe,
                title: String::from_utf16_lossy(&title[..length]),
            });
        }
    }
    CaptureSources {
        monitors: monitors().into_iter().map(|(_, info)| info).collect(),
        windows,
    }
}

fn pid_of(window: HWND) -> Option<u32> {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
    (pid != 0).then_some(pid)
}

/// Visible, un-owned, un-minimised, un-cloaked top-level windows, top of the z-order first,
/// excluding Latch itself and the shell (which "covers" the monitor with the desktop).
fn windows_of_interest() -> Vec<(HWND, u32)> {
    unsafe extern "system" fn collect(window: HWND, state: LPARAM) -> BOOL {
        let found = unsafe { &mut *(state.0 as *mut Vec<(HWND, u32)>) };
        let owned = unsafe { GetWindow(window, GW_OWNER) }.is_ok_and(|owner| !owner.is_invalid());
        let mut cloaked = 0u32;
        let _ = unsafe {
            DwmGetWindowAttribute(
                window,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast(),
                size_of::<u32>() as u32,
            )
        };
        // Overlays (NVIDIA, Steam, Game Bar) cover the monitor but are tool / click-through windows.
        let overlay = WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0 | WS_EX_TRANSPARENT.0;
        let styles = unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32;
        if unsafe { IsWindowVisible(window) }.as_bool()
            && styles & overlay == 0
            && !unsafe { IsIconic(window) }.as_bool()
            && !owned
            && cloaked == 0
        {
            if let Some(pid) = pid_of(window) {
                if let Ok(name) = process_name(pid) {
                    let name = name.to_ascii_lowercase();
                    if pid != std::process::id() && !name.starts_with("latch") && name != "explorer"
                    {
                        found.push((window, pid));
                    }
                }
            }
        }
        true.into()
    }
    let mut found = Vec::new();
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&mut found as *mut _ as isize));
    }
    found
}

fn fullscreen_window() -> Option<(u32, HWND)> {
    let foreground = unsafe { GetForegroundWindow() };
    // A fullscreen browser or video player is not a game (OBS skips the same applications).
    let all: Vec<_> = windows_of_interest()
        .into_iter()
        .filter(|(_, pid)| {
            !process_name(*pid).is_ok_and(|name| crate::hook_policy::excluded(&name))
        })
        .collect();
    all.iter()
        .find(|(window, _)| *window == foreground && covers_monitor(*window))
        .or_else(|| all.iter().find(|(window, _)| covers_monitor(*window)))
        .map(|(window, pid)| (*pid, *window))
}

/// The window of the process that Windows can capture now: `known` while it is shown, otherwise the largest.
pub fn shown_window(pid: u32, known: Option<isize>) -> Option<isize> {
    known
        .map(|window| HWND(window as *mut _))
        .filter(|window| {
            pid_of(*window) == Some(pid) && unsafe { IsWindowVisible(*window) }.as_bool()
        })
        .or_else(|| largest_window(pid))
        .filter(|window| !unsafe { IsIconic(*window) }.as_bool())
        .map(|window| window.0 as isize)
}

/// Whether the process shows a window, minimised or not.
pub fn has_window(pid: u32) -> bool {
    largest_window(pid).is_some()
}

fn largest_window(pid: u32) -> Option<HWND> {
    let area = |window: HWND| {
        let mut rect = RECT::default();
        unsafe { GetWindowRect(window, &mut rect) }.map_or(0, |()| {
            i64::from(rect.right - rect.left) * i64::from(rect.bottom - rect.top)
        })
    };
    // Not `windows_of_interest`: an explicit pid may be a test target or anything else.
    unsafe extern "system" fn collect(window: HWND, state: LPARAM) -> BOOL {
        let (pid, found) = unsafe { &mut *(state.0 as *mut (u32, Vec<HWND>)) };
        let owned = unsafe { GetWindow(window, GW_OWNER) }.is_ok_and(|owner| !owner.is_invalid());
        if pid_of(window) == Some(*pid) && unsafe { IsWindowVisible(window) }.as_bool() && !owned {
            found.push(window);
        }
        true.into()
    }
    let mut state = (pid, Vec::new());
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(&mut state as *mut _ as isize));
    }
    state.1.into_iter().max_by_key(|window| area(*window))
}

fn monitors() -> Vec<(HMONITOR, MonitorInfo)> {
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        state: LPARAM,
    ) -> BOOL {
        let found = unsafe { &mut *(state.0 as *mut Vec<(HMONITOR, MonitorInfo)>) };
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(monitor, (&mut info as *mut MONITORINFOEXW).cast()) }.as_bool()
        {
            let screen = info.monitorInfo.rcMonitor;
            // The engine is not DPI-aware, so rcMonitor is scaled; the display mode has real pixels.
            let mut mode = DEVMODEW {
                dmSize: size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            let real = unsafe {
                EnumDisplaySettingsW(
                    PCWSTR(info.szDevice.as_ptr()),
                    ENUM_CURRENT_SETTINGS,
                    &mut mode,
                )
            }
            .as_bool();
            let name = String::from_utf16_lossy(&info.szDevice)
                .trim_end_matches('\0')
                .to_owned();
            found.push((
                monitor,
                MonitorInfo {
                    index: found.len() as u32,
                    name,
                    width: if real {
                        mode.dmPelsWidth
                    } else {
                        (screen.right - screen.left) as u32
                    },
                    height: if real {
                        mode.dmPelsHeight
                    } else {
                        (screen.bottom - screen.top) as u32
                    },
                    primary: info.monitorInfo.dwFlags & 1 != 0,
                },
            ));
        }
        true.into()
    }
    let mut found = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut found as *mut _ as isize),
        );
    }
    found
}

/// Fullscreen or borderless-fullscreen: the window covers its whole monitor.
pub fn covers_monitor(window: HWND) -> bool {
    // A maximised ordinary window (title bar, border) is an app, not a game; with an auto-hide
    // taskbar it would otherwise cover the monitor. Same rule as OBS's game capture.
    let style = unsafe { GetWindowLongW(window, GWL_STYLE) } as u32;
    if style & WS_MAXIMIZE.0 != 0 && style & WS_BORDER.0 != 0 {
        return false;
    }
    let mut rect = RECT::default();
    if unsafe { GetWindowRect(window, &mut rect) }.is_err() {
        return false;
    }
    let monitor = unsafe { MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if !unsafe { GetMonitorInfoW(monitor, &mut info) }.as_bool() {
        return false;
    }
    let screen = info.rcMonitor;
    rect.left <= screen.left
        && rect.top <= screen.top
        && rect.right >= screen.right
        && rect.bottom >= screen.bottom
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_second_source_that_is_not_there_is_an_error() {
        let view = |second| second_view(1, Source::Window(0), &second);
        let display = SecondSource::Display {
            name: "no such display".into(),
        };
        assert!(view(display).is_err_and(|error| error.contains("not connected")));
        for exe in ["no-such-program.exe", "latch-engine.exe"] {
            let window = SecondSource::Window { exe: exe.into() };
            assert!(view(window).is_err_and(|error| error.contains("is open")));
        }
    }
}
