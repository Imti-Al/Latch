//! Tray popup: opened by the engine when the tray icon is clicked, closed on Esc or when it loses
//! focus. A client of the control pipe like any other; it owns no capture state and does nothing
//! (no polling, no rendering) once closed, because the process is gone.

#![windows_subsystem = "windows"]

use std::cell::RefCell;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use latch_shared::{
    CaptureSources, CaptureTarget, ControlCommand, ControlRequest, EngineConfig, EngineEvent,
    EngineStatus, Topic, fetch_config, overrides_note, request, stored_config, subscribe,
    switch_view,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::Graphics::Dwm::{
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, HMONITOR, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{INPUT, INPUT_MOUSE, SendInput};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::{
    EVENT_SYSTEM_FOREGROUND, FindWindowW, GA_ROOT, GWL_EXSTYLE, GetAncestor, GetForegroundWindow,
    GetWindowLongPtrW, GetWindowRect, HWND_TOPMOST, SW_HIDE, SW_SHOWNA, SW_SHOWNORMAL, SWP_NOSIZE,
    SetForegroundWindow, SetWindowLongPtrW, SetWindowPos, ShowWindow, WINEVENT_OUTOFCONTEXT,
    WS_EX_APPWINDOW, WS_EX_TOOLWINDOW, WindowFromPoint,
};
use windows::core::{HSTRING, PCWSTR, w};

slint::include_modules!();

#[cfg(test)]
mod look;

static POPUP: AtomicIsize = AtomicIsize::new(0);
/// Set once the popup has actually been the foreground window; only then does losing it mean
/// "clicked elsewhere" (before that, unrelated activations are just the system settling).
static WAS_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn clock(seconds: f64) -> String {
    let seconds = seconds as u64;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// The state card: what is captured, what is going on and how.
fn state_labels(s: &EngineStatus) -> (String, String, String) {
    if !s.capturing {
        return (
            "Not capturing".into(),
            "Waiting to start".into(),
            format!("Target: {}", s.capture_target.label()),
        );
    }
    let program = s.executable.as_deref().unwrap_or("Display");
    let program = program.strip_suffix(".exe").unwrap_or(program);
    let replay = format!("Replay on, last {}", clock(s.retained_seconds));
    let backend = s.capture_backend.clone().unwrap_or_default();
    let (detail, extra) = if s.recording {
        let extra = if s.replay_enabled { replay } else { backend };
        (format!("Recording, {}", clock(s.recording_seconds)), extra)
    } else if s.replay_enabled {
        (replay, backend)
    } else {
        ("Capturing, replay off".into(), backend)
    };
    (program.into(), detail, extra)
}

/// What the engine said that the window does not hold itself. `windows` is what the picker offers,
/// rebuilt from the engine's answer: index = position in the picker.
#[derive(Default)]
struct Choices {
    windows: Vec<String>,
    /// None until the engine has listed them.
    sources: Option<CaptureSources>,
    /// For the note about the captured program's own settings. None until fetched.
    config: Option<EngineConfig>,
    /// Full path of the last file saved.
    last_saved: Option<String>,
}

/// What Explorer is asked for, to show a saved file: the file selected, or its folder when the file
/// is gone.
fn explorer_target(path: &Path) -> Result<(String, Option<String>), &'static str> {
    // explorer.exe does not take forward slashes, and Windows file names cannot contain quotes.
    let text = |path: &Path| path.display().to_string().replace('/', "\\");
    if path.exists() {
        let select = format!("/select,\"{}\"", text(path));
        return Ok(("explorer.exe".into(), Some(select)));
    }
    let folder = path.parent().filter(|folder| folder.is_dir());
    Ok((text(folder.ok_or("The file is no longer there.")?), None))
}

fn show_in_folder(path: &Path) -> Result<(), &'static str> {
    let (target, arguments) = explorer_target(path)?;
    let arguments = arguments.map(HSTRING::from);
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(target),
            arguments
                .as_ref()
                .map_or(PCWSTR::null(), |text| PCWSTR(text.as_ptr())),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecute reports failures as values up to 32.
    if result.0 as usize <= 32 {
        return Err("Windows could not open the folder.");
    }
    Ok(())
}

/// The target a chip stands for. None for the chip that is already selected, which keeps the window
/// or display that was picked.
fn mode_target(
    current: i32,
    mode: i32,
    first_window: Option<String>,
) -> Result<Option<CaptureTarget>, &'static str> {
    if mode == current {
        return Ok(None);
    }
    Ok(Some(match mode {
        0 => CaptureTarget::AnyGame,
        1 => CaptureTarget::Window {
            exe: first_window.ok_or("No window is open to pick.")?,
        },
        2 => CaptureTarget::Foreground,
        _ => CaptureTarget::Display { index: 0 },
    }))
}

/// The last status with its clocks moved on: counters are deliberately not pushed continuously.
fn current(latest: &Mutex<Option<(EngineStatus, Instant)>>) -> Option<EngineStatus> {
    let (mut status, received) = latest.lock().ok()?.clone()?;
    let elapsed = received.elapsed().as_secs_f64();
    if status.capturing && status.replay_enabled {
        status.retained_seconds += elapsed;
    }
    if status.recording {
        status.recording_seconds += elapsed;
    }
    Some(status)
}

fn window_label(exe: &str, title: &str) -> String {
    let title: String = title.chars().take(30).collect();
    format!("{exe} - {title}")
}

fn show(
    ui: &Popup,
    status: Option<EngineStatus>,
    sources: Option<CaptureSources>,
    choices: &Mutex<Choices>,
) {
    ui.set_connecting(false);
    let Some(s) = status else {
        ui.set_online(false);
        ui.set_capturing(false);
        ui.set_recording(false);
        ui.set_problem("".into());
        ui.set_headline("Latch is not running".into());
        ui.set_detail("Nothing is captured".into());
        ui.set_extra("Start the engine to record or save replays.".into());
        ui.set_last_saved("".into());
        ui.set_override_note("".into());
        ui.set_switch_action("".into());
        ui.set_switch_note("".into());
        if let Ok(mut choices) = choices.lock() {
            choices.config = None;
            choices.last_saved = None;
        }
        return;
    };
    // What was said while there was no engine, such as that it did not answer, is over.
    if !ui.get_online() {
        ui.set_notice("".into());
    }
    ui.set_online(true);
    ui.set_starting(false);
    ui.set_capturing(s.capturing);
    ui.set_replay_on(s.capturing && s.replay_enabled);
    ui.set_can_save(s.capturing && s.retained_seconds > 0.0 && !s.save_in_progress);
    ui.set_recording(s.recording);
    ui.set_autostart(s.autostart);
    let (headline, detail, extra) = state_labels(&s);
    ui.set_headline(headline.into());
    ui.set_detail(detail.into());
    ui.set_extra(extra.into());
    ui.set_problem(s.last_error.clone().unwrap_or_default().into());
    let switch = switch_view(&s);
    ui.set_switch_action(switch.as_ref().map_or("", |v| v.action).into());
    ui.set_switch_second(switch.as_ref().is_some_and(|v| v.second));
    ui.set_switch_note(switch.map(|v| v.note).unwrap_or_default().into());

    let Ok(mut choices) = choices.lock() else {
        return;
    };
    if let Some(sources) = sources {
        choices.sources = Some(sources);
    }
    let note = choices
        .config
        .as_ref()
        .map(|config| overrides_note(config, &s))
        .unwrap_or_default();
    ui.set_override_note(note.into());
    let name = s.last_saved.as_deref().map(Path::new);
    let name = name.and_then(Path::file_name).unwrap_or_default();
    ui.set_last_saved(name.to_string_lossy().as_ref().into());
    choices.last_saved = s.last_saved.clone();
    let listed = choices.sources.is_some();
    let sources = choices.sources.clone().unwrap_or_default();
    let (mode, labels, index, note, warn) = match &s.capture_target {
        CaptureTarget::AnyGame => (
            0,
            vec![],
            0,
            "Arms on a fullscreen or borderless game. Windowed games: use Window.".to_owned(),
            false,
        ),
        CaptureTarget::Foreground => (
            2,
            vec![],
            0,
            "Arms on the app you were last using (the hotkey: the one in front).".to_owned(),
            false,
        ),
        CaptureTarget::Window { exe } => {
            let wanted = exe.trim_end_matches(".exe");
            let mut labels: Vec<String> = sources
                .windows
                .iter()
                .map(|w| window_label(&w.exe, &w.title))
                .collect();
            let found = sources
                .windows
                .iter()
                .position(|w| w.exe.eq_ignore_ascii_case(wanted));
            let missing = listed && found.is_none();
            if missing {
                labels.push(format!("{wanted} (not open)"));
            } else if !listed {
                labels.push(wanted.to_owned());
            }
            let index = found.unwrap_or(labels.len() - 1);
            let note = if missing {
                format!("{wanted} is not open; it will be captured once it is.")
            } else {
                "Arms on that window wherever focus is.".into()
            };
            (1, labels, index, note, missing)
        }
        CaptureTarget::Display { index } => {
            let mut labels: Vec<String> = sources
                .monitors
                .iter()
                .map(|m| {
                    format!(
                        "Display {}: {}x{}{}",
                        m.index + 1,
                        m.width,
                        m.height,
                        if m.primary { " (primary)" } else { "" }
                    )
                })
                .collect();
            let missing = listed && *index as usize >= labels.len();
            if missing {
                labels.push(format!("Display {} (not connected)", index + 1));
            } else if !listed {
                labels.push(format!("Display {}", index + 1));
            }
            let note = if missing {
                format!("Display {} is not connected.", index + 1)
            } else {
                "Captures the whole display; no game hook.".into()
            };
            let selected = if missing || !listed {
                labels.len() - 1
            } else {
                *index as usize
            };
            (3, labels, selected, note, missing)
        }
    };
    choices.windows = sources.windows.iter().map(|w| w.exe.clone()).collect();
    ui.set_mode(mode);
    // The target is read when capture is armed; a running capture keeps its source.
    let note = if s.capturing && !warn {
        format!(
            "Applies the next time capture is armed. Now capturing {}.",
            s.captured().unwrap_or("?")
        )
    } else {
        note
    };
    ui.set_target_note(note.into());
    ui.set_target_warn(warn);
    let current: Vec<SharedString> = ui.get_picker_model().iter().collect();
    if current
        .iter()
        .map(|s| s.as_str())
        .ne(labels.iter().map(String::as_str))
    {
        ui.set_picker_model(ModelRc::new(VecModel::from(
            labels
                .iter()
                .map(|l| l.as_str().into())
                .collect::<Vec<SharedString>>(),
        )));
    }
    ui.set_picker_index(index as i32);
}

/// Runs off the UI thread (arming can take seconds) and reports a refusal in the popup.
fn send(weak: &Weak<Popup>, command: ControlCommand) {
    let weak = weak.clone();
    if let Some(ui) = weak.upgrade() {
        if ui.get_busy() {
            return;
        }
        ui.set_busy(true);
        ui.set_notice("".into());
    }
    std::thread::spawn(move || {
        let outcome = request(&ControlRequest::new(310, command)).and_then(|r| {
            if r.ok {
                Ok(())
            } else {
                Err(r.error.unwrap_or_else(|| "command failed".into()))
            }
        });
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.set_busy(false);
            ui.set_notice(outcome.err().unwrap_or_default().into())
        });
    });
}

fn sibling(name: &str) -> Option<std::path::PathBuf> {
    std::env::current_exe()
        .ok()?
        .parent()
        .map(|dir| dir.join(name))
}

unsafe extern "system" fn on_foreground(
    _: HWINEVENTHOOK,
    _: u32,
    window: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    if window.0 as isize == POPUP.load(Ordering::Relaxed) {
        WAS_ACTIVE.store(true, Ordering::Relaxed);
    } else if WAS_ACTIVE.load(Ordering::Relaxed) {
        let _ = slint::quit_event_loop();
    }
}

/// Brings the popup to the front; `take_focus` of the sidebar says why no input queue is attached.
fn take_focus(window: HWND) -> bool {
    unsafe {
        let mut focused = SetForegroundWindow(window).as_bool() && GetForegroundWindow() == window;
        if !focused {
            // Windows lets the sender of the last input take the front; this one moves nothing.
            let nothing = INPUT {
                r#type: INPUT_MOUSE,
                ..Default::default()
            };
            SendInput(&[nothing], size_of::<INPUT>() as i32);
            let _ = SetForegroundWindow(window);
            focused = GetForegroundWindow() == window;
        }
        if focused {
            WAS_ACTIVE.store(true, Ordering::Relaxed);
        }
        focused
    }
}

type Rect = (i32, i32, i32, i32);

/// Between the popup and the edges of the work area, in physical pixels.
const MARGIN: i32 = 10;

/// Where the popup goes for an icon at `anchor` (left, top, right, bottom). On the taskbar it sits
/// against the taskbar edge next to the icon, like Windows' own flyouts. In the overflow flyout
/// (the icon is then inside the work area) it sits beside that flyout, never on top of it.
fn position(anchor: Option<Rect>, width: i32, height: i32) -> (i32, i32, (RECT, RECT)) {
    unsafe {
        let (left, top, right, bottom) = anchor.unwrap_or_default();
        let centre = POINT {
            x: (left + right) / 2,
            y: (top + bottom) / 2,
        };
        let monitor: HMONITOR = MonitorFromPoint(centre, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(monitor, &mut info);
        let (work, full) = (info.rcWork, info.rcMonitor);
        let margin = MARGIN;
        let clamp = |v: i32, lo: i32, hi: i32| v.max(lo).min(hi.max(lo));
        let fit_x = |x: i32| clamp(x, work.left + margin, work.right - width - margin);
        let fit_y = |y: i32| clamp(y, work.top + margin, work.bottom - height - margin);
        let inside_work = anchor.is_some()
            && centre.x >= work.left
            && centre.x < work.right
            && centre.y >= work.top
            && centre.y < work.bottom;
        let on_taskbar = anchor.is_some() && !inside_work;
        if !on_taskbar && anchor.is_some() && full != work {
            // Overflow flyout (or any host window around the icon): avoid the whole host.
            let host = GetAncestor(WindowFromPoint(centre), GA_ROOT);
            let mut avoid = RECT {
                left,
                top,
                right,
                bottom,
            };
            let mut host_rect = RECT::default();
            if !host.is_invalid()
                && GetWindowRect(host, &mut host_rect).is_ok()
                && (host_rect.right - host_rect.left) < (work.right - work.left) / 2
                && (host_rect.bottom - host_rect.top) < (work.bottom - work.top) / 2
            {
                avoid = host_rect;
            }
            let gap = 8;
            let x = if avoid.left - gap - width >= work.left + margin {
                avoid.left - gap - width
            } else {
                fit_x(avoid.right + gap)
            };
            return (x, fit_y(avoid.bottom - height), (work, full));
        }
        let (ax, ay) = if anchor.is_some() {
            (centre.x, centre.y)
        } else {
            (work.right, work.bottom)
        };
        // The taskbar is the strip between the monitor and its work area; sit against it.
        let x = if full.right > work.right {
            work.right - width - margin
        } else if full.left < work.left {
            work.left + margin
        } else {
            fit_x(ax - width / 2)
        };
        let y = if full.bottom > work.bottom {
            work.bottom - height - margin
        } else if full.top < work.top {
            work.top + margin
        } else if ay > (work.top + work.bottom) / 2 {
            // Auto-hidden taskbar: open away from the nearer screen edge.
            fit_y(ay - height - margin)
        } else {
            fit_y(ay + margin)
        };
        (x, y, (work, full))
    }
}

/// The popup's size in physical pixels on the monitor of `anchor`, after telling it how much
/// height that monitor has room for.
fn fit(ui: &Popup, anchor: Option<Rect>) -> (i32, i32) {
    let (left, top, right, bottom) = anchor.unwrap_or_default();
    let centre = POINT {
        x: (left + right) / 2,
        y: (top + bottom) / 2,
    };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let (mut dpi, mut dpi_y) = (96, 96);
    unsafe {
        let monitor = MonitorFromPoint(centre, MONITOR_DEFAULTTONEAREST);
        let _ = GetMonitorInfoW(monitor, &mut info);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
    }
    let scale = dpi as f32 / 96.0;
    let work = info.rcWork.bottom - info.rcWork.top;
    ui.set_room(((work - 2 * MARGIN) as f32 / scale).floor());
    let height = ui.get_full_height().min(ui.get_room());
    (
        (ui.get_full_width() * scale).round() as i32,
        (height * scale).round() as i32,
    )
}

/// Puts the window next to the taskbar edge nearest the anchor, hides it from the taskbar and
/// Alt-Tab, rounds its corners and takes focus. Returns false until the native window exists.
fn place(anchor: Option<Rect>, (width, height): (i32, i32)) -> bool {
    unsafe {
        let Ok(window) = FindWindowW(None, w!("Latch Popup")) else {
            return false;
        };
        let _ = ShowWindow(window, SW_HIDE);
        let style = GetWindowLongPtrW(window, GWL_EXSTYLE);
        // winit sets APPWINDOW, which forces a taskbar button even on a tool window.
        let style = style & !(WS_EX_APPWINDOW.0 as isize) | WS_EX_TOOLWINDOW.0 as isize;
        SetWindowLongPtrW(window, GWL_EXSTYLE, style);
        let _ = DwmSetWindowAttribute(
            window,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &DWMWCP_ROUND as *const _ as *const std::ffi::c_void,
            4,
        );

        let (x, y, monitor_work) = position(anchor, width, height);
        let (work, full) = monitor_work;
        let _ = SetWindowPos(window, Some(HWND_TOPMOST), x, y, 0, 0, SWP_NOSIZE);
        eprintln!(
            "popup: anchor {anchor:?} work {:?} full {:?} -> {x},{y} {width}x{height}",
            (work.left, work.top, work.right, work.bottom),
            (full.left, full.top, full.right, full.bottom)
        );
        let _ = ShowWindow(window, SW_SHOWNA);
        POPUP.store(window.0 as isize, Ordering::Relaxed);
        take_focus(window);
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(on_foreground),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );
    }
    true
}

fn main() -> Result<(), slint::PlatformError> {
    let args: Vec<String> = std::env::args().collect();
    // --popup left top right bottom: the tray icon's rectangle in physical pixels.
    let anchor = args.iter().position(|arg| arg == "--popup").and_then(|at| {
        let value = |i: usize| args.get(at + i)?.parse::<i32>().ok();
        Some((value(1)?, value(2)?, value(3)?, value(4)?))
    });
    // Shown without focus: it would come and go while the window is placed.
    slint::BackendSelector::new()
        .with_winit_window_attributes_hook(|attributes| attributes.with_active(false))
        .select()?;
    let ui = Popup::new()?;
    let oled = stored_config().appearance.theme == latch_shared::Theme::Oled;
    ui.global::<Theme>().set_oled(oled);
    ui.set_app_available(sibling("latch.exe").is_some_and(|app| app.exists()));
    let choices = Arc::new(Mutex::new(Choices::default()));

    let weak = ui.as_weak();
    ui.on_dismiss(|| {
        let _ = slint::quit_event_loop();
    });
    ui.on_toggle_replay({
        let weak = weak.clone();
        move || {
            let on = weak.upgrade().is_some_and(|ui| ui.get_replay_on());
            send(&weak, ControlCommand::SetReplayEnabled { enabled: !on });
        }
    });
    ui.on_save_replay({
        let weak = weak.clone();
        move || send(&weak, ControlCommand::SaveReplay)
    });
    ui.on_toggle_recording({
        let weak = weak.clone();
        move || {
            let recording = weak.upgrade().is_some_and(|ui| ui.get_recording());
            send(
                &weak,
                if recording {
                    ControlCommand::StopRecording
                } else {
                    ControlCommand::StartRecording {
                        include_replay: true,
                    }
                },
            );
        }
    });
    ui.on_toggle_capture({
        let weak = weak.clone();
        move || {
            let capturing = weak.upgrade().is_some_and(|ui| ui.get_capturing());
            send(
                &weak,
                if capturing {
                    ControlCommand::StopCapture
                } else {
                    ControlCommand::StartCapture {
                        pid: None,
                        backend: None,
                    }
                },
            );
        }
    });
    ui.on_switch_source({
        let weak = weak.clone();
        move || {
            let second = weak.upgrade().is_some_and(|ui| ui.get_switch_second());
            send(&weak, ControlCommand::SwitchSource { second });
        }
    });
    ui.on_toggle_autostart({
        let weak = weak.clone();
        move || {
            let on = weak.upgrade().is_some_and(|ui| ui.get_autostart());
            send(&weak, ControlCommand::SetAutostart { enabled: !on });
        }
    });
    ui.on_set_mode({
        let weak = weak.clone();
        let choices = choices.clone();
        move |mode| {
            let first_window = choices.lock().ok().and_then(|c| c.windows.first().cloned());
            let Some(ui) = weak.upgrade() else {
                return;
            };
            match mode_target(ui.get_mode(), mode, first_window) {
                Ok(Some(target)) => send(&weak, ControlCommand::SetCaptureTarget { target }),
                Ok(None) => {}
                Err(reason) => ui.set_notice(reason.into()),
            }
        }
    });
    ui.on_pick({
        let weak = weak.clone();
        let choices = choices.clone();
        move |index| {
            let Some(mode) = weak.upgrade().map(|ui| ui.get_mode()) else {
                return;
            };
            let index = index.max(0) as usize;
            let target = if mode == 1 {
                choices
                    .lock()
                    .ok()
                    .and_then(|c| c.windows.get(index).cloned())
                    .map(|exe| CaptureTarget::Window { exe })
            } else {
                // The "not connected" placeholder is past the real monitors and not selectable.
                choices
                    .lock()
                    .ok()
                    .filter(|c| c.sources.as_ref().is_some_and(|s| index < s.monitors.len()))
                    .map(|_| CaptureTarget::Display {
                        index: index as u32,
                    })
            };
            if let Some(target) = target {
                send(&weak, ControlCommand::SetCaptureTarget { target });
            }
        }
    });
    ui.on_show_saved({
        let weak = weak.clone();
        let choices = choices.clone();
        move || {
            let path = choices.lock().ok().and_then(|c| c.last_saved.clone());
            let (Some(ui), Some(path)) = (weak.upgrade(), path) else {
                return;
            };
            ui.set_notice(
                show_in_folder(Path::new(&path))
                    .err()
                    .unwrap_or_default()
                    .into(),
            );
        }
    });
    ui.on_open_app(|| {
        if let Some(app) = sibling("latch.exe") {
            let _ = std::process::Command::new(app).spawn();
        }
        let _ = slint::quit_event_loop();
    });
    // One timer: starting again restarts its wait.
    let start_wait = slint::Timer::default();
    ui.on_start_engine({
        let weak = weak.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let started = sibling("latch-engine.exe").is_some_and(|engine| {
                std::process::Command::new(engine)
                    .arg("--background")
                    .creation_flags(0x0800_0000) // CREATE_NO_WINDOW: the engine is a console program
                    .spawn()
                    .is_ok()
            });
            if !started {
                ui.set_notice("The engine could not be started.".into());
                return;
            }
            ui.set_notice("".into());
            ui.set_starting(true);
            let weak = weak.clone();
            start_wait.start(
                slint::TimerMode::SingleShot,
                Duration::from_secs(10),
                move || {
                    let Some(ui) = weak.upgrade() else {
                        return;
                    };
                    if ui.get_starting() {
                        ui.set_starting(false);
                        ui.set_notice("The engine did not answer. See its log.".into());
                    }
                },
            );
        }
    });
    // Sent off the UI thread, since arming can hold the pipe; waited for before the process ends,
    // since the popup can close (focus loss, Esc) before the request went out.
    let shutdown = Rc::new(RefCell::new(None::<std::thread::JoinHandle<()>>));
    ui.on_exit_latch({
        let weak = weak.clone();
        let shutdown = shutdown.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if !ui.get_online() {
                let _ = slint::quit_event_loop();
                return;
            }
            let mut shutdown = shutdown.borrow_mut();
            if shutdown.is_some() {
                return;
            }
            ui.set_busy(true);
            let weak = weak.clone();
            *shutdown = Some(std::thread::spawn(move || {
                let _ = request(&ControlRequest::new(311, ControlCommand::Shutdown));
                let _ = weak.upgrade_in_event_loop(|_| {
                    let _ = slint::quit_event_loop();
                });
            }));
        }
    });

    // The size is worked out from the target monitor: the native window may still have the scale of
    // another one until it has moved there.
    let size = fit(&ui, anchor);

    // Off-screen until `place` moves it, so it never flashes at a default position.
    ui.window()
        .set_position(slint::PhysicalPosition::new(-20000, -20000));
    ui.show()?;
    // The native window appears a moment after show(); place it exactly once.
    let attempts = std::cell::Cell::new(0);
    let placed = std::cell::Cell::new(false);
    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(30),
        move || {
            attempts.set(attempts.get() + 1);
            if !placed.get() {
                placed.set(place(anchor, size) || attempts.get() > 60);
                return;
            }
            // Opened from the overflow flyout, the flyout re-takes focus after our first try, and
            // Esc then goes to it. Keep claiming focus for ~1.5 s; this also dismisses the flyout.
            if !WAS_ACTIVE.load(Ordering::Relaxed) && attempts.get() < 110 {
                let window = HWND(POPUP.load(Ordering::Relaxed) as *mut _);
                if !window.is_invalid() && take_focus(window) {
                    eprintln!("popup: took focus after {} ms", attempts.get() * 30);
                }
            }
        },
    );

    let latest = Arc::new(Mutex::new(None::<(EngineStatus, Instant)>));
    let event_weak = ui.as_weak();
    let event_choices = choices.clone();
    let event_latest = latest.clone();
    std::thread::spawn(move || {
        loop {
            // Window/monitor enumeration is asked once per connection, not part of the event stream,
            // and on a thread of its own: the control pipe can be busy while the status is known.
            let mut asked = false;
            // The settings are asked the same way, again when another program is captured.
            let mut config_for = None::<Option<String>>;
            for event in subscribe(vec![Topic::Status]) {
                let Ok(event) = event else { break };
                let EngineEvent::Status { status } = event.event else {
                    continue;
                };
                if let Ok(mut latest) = event_latest.lock() {
                    *latest = Some((status.clone(), Instant::now()));
                }
                let program = status.executable.clone();
                let choices = event_choices.clone();
                if event_weak
                    .upgrade_in_event_loop(move |ui| show(&ui, Some(status), None, &choices))
                    .is_err()
                {
                    return;
                }
                if config_for.as_ref() != Some(&program) {
                    config_for = Some(program);
                    let weak = event_weak.clone();
                    let choices = event_choices.clone();
                    let latest = event_latest.clone();
                    std::thread::spawn(move || {
                        let Ok(config) = fetch_config() else {
                            return;
                        };
                        let _ = weak.upgrade_in_event_loop(move |ui| {
                            // Nothing is kept for an engine that is gone by now.
                            let Some(status) = current(&latest) else {
                                return;
                            };
                            if let Ok(mut choices) = choices.lock() {
                                choices.config = Some(config);
                            }
                            show(&ui, Some(status), None, &choices);
                        });
                    });
                }
                if !std::mem::replace(&mut asked, true) {
                    let weak = event_weak.clone();
                    let choices = event_choices.clone();
                    let latest = event_latest.clone();
                    std::thread::spawn(move || {
                        let Some(sources) = request(&ControlRequest::new(
                            313,
                            ControlCommand::ListCaptureSources,
                        ))
                        .ok()
                        .and_then(|r| r.sources) else {
                            return;
                        };
                        let _ = weak.upgrade_in_event_loop(move |ui| {
                            if let Some(status) = current(&latest) {
                                show(&ui, Some(status), Some(sources), &choices);
                            }
                        });
                    });
                }
            }
            // A failed connect, malformed event or closed pipe all become the same offline state.
            if let Ok(mut latest) = event_latest.lock() {
                *latest = None;
            }
            let choices = event_choices.clone();
            if event_weak
                .upgrade_in_event_loop(move |ui| show(&ui, None, None, &choices))
                .is_err()
            {
                break;
            }
            // While open, retry a missing/restarted engine at most once a second.
            std::thread::sleep(Duration::from_secs(1));
        }
    });

    // Moves the visible clocks on.
    let clock_weak = ui.as_weak();
    let clock_choices = choices.clone();
    let clock_latest = latest.clone();
    let clock_timer = slint::Timer::default();
    clock_timer.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(1),
        move || {
            let Some(ui) = clock_weak.upgrade() else {
                return;
            };
            let Some(status) = current(&clock_latest) else {
                return;
            };
            if (status.capturing && status.replay_enabled) || status.recording {
                show(&ui, Some(status), None, &clock_choices);
            }
        },
    );
    let result = ui.run();
    if let Some(thread) = shutdown.take() {
        let _ = thread.join();
    }
    result
}
