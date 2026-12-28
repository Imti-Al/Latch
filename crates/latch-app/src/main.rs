//! The Latch app: library and settings. Only an IPC client: closing it never stops capture,
//! recording or replay. It follows engine events and never polls.

// Tests keep the console they are run from: without one, every ffmpeg they start opens a terminal window.
#![cfg_attr(not(test), windows_subsystem = "windows")]

mod clipboard;
mod details;
mod drag;
mod editor;
mod folders;
mod gallery;
mod http;
mod levels;
mod library;
#[cfg(test)]
mod library_test;
#[cfg(test)]
mod look_test;
mod memory;
mod parts;
mod plan;
mod player;
mod preview;
mod programs;
mod projects;
mod selection;
mod settings;
mod share_page;
mod sharing;
mod shrink;
mod speaker;
mod tonemap;
mod trim;
mod update;
mod update_page;
mod waveform;

use std::cell::RefCell;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::time::Duration;

use editor::Opening;
use latch_shared::{
    ControlCommand, ControlRequest, EngineEvent, EngineStatus, NotificationKind, SwitchView, Topic,
    pipe_name, request, stored_config, subscribe, switch_view,
};
use slint::{ComponentHandle, Model, ModelRc, Timer, TimerMode, VecModel, Weak};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND};
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateEventW, INFINITE, SetEvent, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, FindWindowExW, GetWindowThreadProcessId, IsIconic,
    SW_RESTORE, SetForegroundWindow, ShowWindow,
};
use windows::core::{HSTRING, w};

slint::include_modules!();

/// `App.page` of the player.
const PLAYER_PAGE: i32 = 6;

const NOT_STARTED: &str = "Latch did not start. Try again; if it fails again, engine.log in %APPDATA%\\Latch may tell why.";

thread_local! {
    static STATUS: RefCell<Option<EngineStatus>> = const { RefCell::new(None) };
    /// Runs while an engine that was started has not answered yet.
    static STARTING: Timer = Timer::default();
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

/// The items in the model that is shown. Rows that stay equal are not touched, so that nothing in them
/// starts anew.
fn refill<T: Clone + PartialEq + 'static>(current: ModelRc<T>, items: Vec<T>) -> ModelRc<T> {
    let Some(model) = current.as_any().downcast_ref::<VecModel<T>>() else {
        return ModelRc::new(VecModel::from(items));
    };
    if model.row_count() == items.len() {
        for (index, item) in items.into_iter().enumerate() {
            if model.row_data(index).as_ref() != Some(&item) {
                model.set_row_data(index, item);
            }
        }
    } else {
        model.set_vec(items);
    }
    current
}

fn show_status(ui: &App) {
    STATUS.with_borrow(|status| {
        settings::show_status(ui, status.as_ref());
        let Some(s) = status else {
            ui.set_state("Latch is not running".into());
            ui.set_state_detail("Nothing is captured".into());
            ui.set_capturing(false);
            ui.set_recording(false);
            show_switch(ui, None);
            return;
        };
        // It came after all.
        if ui.get_notice() == NOT_STARTED {
            ui.set_notice("".into());
        }
        ui.set_capturing(s.capturing);
        ui.set_recording(s.recording);
        if let (true, Some(program)) = (s.capturing, &s.executable) {
            gallery::captured(ui, program);
        }
        ui.set_can_save(s.capturing && s.replay_enabled && !s.save_in_progress);
        show_switch(ui, switch_view(s));
        let (state, detail) = state_labels(s);
        ui.set_state(state.into());
        ui.set_state_detail(detail.into());
    });
}

fn show_switch(ui: &App, view: Option<SwitchView>) {
    let Some(view) = view else {
        ui.set_switch_action("".into());
        ui.set_switch_note("".into());
        return;
    };
    ui.set_switch_action(view.action.into());
    ui.set_switch_note(view.note.into());
    ui.set_switch_second(view.second);
}

/// What is captured and how, for the main sidebar.
fn state_labels(status: &EngineStatus) -> (String, String) {
    if !status.capturing {
        return ("Not capturing".into(), "Waiting for a game".into());
    }
    let clock =
        |seconds: f64| library::duration_label(Duration::from_secs(seconds.max(0.0) as u64));
    let program = status.captured().unwrap_or("Display");
    let program = program.strip_suffix(".exe").unwrap_or(program);
    let detail = match (status.recording, status.replay_enabled) {
        (true, _) => format!("Recording, {}", clock(status.recording_seconds)),
        (_, true) => format!("Replay on, last {}", clock(status.retained_seconds)),
        _ => "Capturing, replay off".into(),
    };
    (program.into(), detail)
}

/// An engine that has just gone is no matter of pipes to the user.
fn plain(error: String) -> String {
    match error.starts_with("cannot connect to Latch engine") {
        true => "Latch is not running. Start it and try again.".into(),
        false => error,
    }
}

fn send(weak: &Weak<App>, command: ControlCommand) {
    if let Some(ui) = weak.upgrade() {
        ui.set_notice("".into());
    }
    let weak = weak.clone();
    std::thread::spawn(move || {
        let outcome = request(&ControlRequest::new(501, command)).and_then(|response| {
            if response.ok {
                Ok(())
            } else {
                Err(response.error.unwrap_or_else(|| "command failed".into()))
            }
        });
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if let Err(error) = outcome {
                ui.set_notice(plain(error).into());
            }
            // Also puts a control back when the engine refused the change.
            show_status(&ui);
        });
    });
}

/// Runs a shell action (which can take seconds) off the UI thread and shows its error.
fn shell(
    weak: &Weak<App>,
    path: Option<PathBuf>,
    action: fn(&std::path::Path) -> Result<(), String>,
) {
    let Some(path) = path else { return };
    let weak = weak.clone();
    std::thread::spawn(move || {
        let error = action(&path).err().unwrap_or_default();
        let _ = weak.upgrade_in_event_loop(move |ui| ui.set_notice(error.into()));
    });
}

/// Follows the engine for as long as the app is open; reconnects at most once a second.
fn follow_engine(weak: Weak<App>) {
    loop {
        let mut connected = false;
        for event in subscribe(vec![Topic::Status, Topic::Notifications]) {
            let Ok(event) = event else { break };
            let first = !std::mem::replace(&mut connected, true);
            let delivered = weak.upgrade_in_event_loop(move |ui| {
                let files_changed = match event.event {
                    EngineEvent::Status { status } => {
                        STATUS.set(Some(status));
                        show_status(&ui);
                        first
                    }
                    EngineEvent::Notification { kind, .. } => match kind {
                        // The file is created with the next keyframe, after this event.
                        NotificationKind::RecordingStarted => {
                            let weak = ui.as_weak();
                            slint::Timer::single_shot(Duration::from_secs(1), move || {
                                gallery::refresh(&weak);
                            });
                            false
                        }
                        NotificationKind::ReplaySaved
                        | NotificationKind::RecordingSaved
                        | NotificationKind::ScreenshotSaved
                        | NotificationKind::CaptureEnded => true,
                        _ => false,
                    },
                    EngineEvent::Meters { .. } => false,
                };
                if files_changed {
                    gallery::refresh(&ui.as_weak());
                }
                if first {
                    settings::refresh(&ui.as_weak());
                }
            });
            if delivered.is_err() {
                return;
            }
        }
        let offline = weak.upgrade_in_event_loop(|ui| {
            STATUS.set(None);
            show_status(&ui);
        });
        if offline.is_err() {
            return;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// When the app is opened (also a second time), not whenever the engine is gone: an engine the
/// user has exited stays off.
fn start_engine_if_wanted(weak: &Weak<App>) {
    if stored_config().start_engine_with_app {
        start_engine(weak);
    }
}

/// Blocks while it looks for a running engine, so never call it on the UI thread.
fn start_engine(weak: &Weak<App>) {
    if engine_running() {
        return;
    }
    let _ = weak.upgrade_in_event_loop(|ui| {
        ui.global::<Settings>().set_starting(true);
        // An engine that never answers must not hide the button for good.
        let weak = ui.as_weak();
        let give_up = move || {
            if let Some(ui) = weak.upgrade() {
                let page = ui.global::<Settings>();
                if page.get_starting() {
                    page.set_starting(false);
                    ui.set_notice(NOT_STARTED.into());
                }
            }
        };
        // Another attempt has its own ten seconds.
        STARTING.with(|timer| timer.start(TimerMode::SingleShot, Duration::from_secs(10), give_up));
    });
    let started = std::env::current_exe().and_then(|exe| {
        std::process::Command::new(exe.with_file_name("latch-engine.exe"))
            .arg("--background")
            .creation_flags(CREATE_NO_WINDOW.0)
            .spawn()
    });
    if let Err(error) = started {
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.global::<Settings>().set_starting(false);
            ui.set_notice(format!("Could not start the engine: {error}").into());
        });
    }
}

/// A second engine would empty the log of the first, so one that is only busy counts as running.
fn engine_running() -> bool {
    request(&ControlRequest::new(1, ControlCommand::QueryStatus)).is_ok()
        || std::fs::read_dir(r"\\.\pipe\").is_ok_and(|pipes| {
            let name = pipe_name();
            pipes
                .flatten()
                .any(|pipe| name.ends_with(&*pipe.file_name().to_string_lossy()))
        })
}

/// The event that a second start signals; `None` when this is the second start. Named after the
/// pipe so an isolated test app never meets the user's.
fn single_instance() -> Option<HANDLE> {
    let name = HSTRING::from(format!(
        r"Local\LatchApp-{}",
        pipe_name().replace('\\', "_")
    ));
    unsafe {
        let event = CreateEventW(None, false, false, &name).ok()?;
        if GetLastError() == ERROR_ALREADY_EXISTS {
            let _ = AllowSetForegroundWindow(ASFW_ANY);
            let _ = SetEvent(event);
            return None;
        }
        Some(event)
    }
}

fn app_window() -> Option<HWND> {
    let mut window = HWND::default();
    loop {
        window = unsafe { FindWindowExW(None, Some(window), None, w!("Latch")) }.ok()?;
        let mut pid = 0;
        unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
        if pid == std::process::id() {
            return Some(window);
        }
    }
}

fn bring_to_front() {
    let Some(window) = app_window() else { return };
    unsafe {
        if IsIconic(window).as_bool() {
            let _ = ShowWindow(window, SW_RESTORE);
        }
        let _ = SetForegroundWindow(window);
    }
}

fn main() -> Result<(), slint::PlatformError> {
    let Some(activate) = single_instance() else {
        return Ok(());
    };
    let ui = App::new()?;
    settings::show_appearance(&ui, stored_config().appearance);
    gallery::connect(&ui);
    editor::connect(&ui);
    share_page::connect(&ui);
    settings::connect(&ui);
    update_page::connect(&ui);
    ui.on_start_capture({
        let weak = ui.as_weak();
        move || {
            let command = ControlCommand::StartCapture {
                pid: None,
                backend: None,
            };
            send(&weak, command);
        }
    });
    ui.on_save_replay({
        let weak = ui.as_weak();
        move || send(&weak, ControlCommand::SaveReplay)
    });
    ui.on_toggle_recording({
        let weak = ui.as_weak();
        move || {
            let recording = weak.upgrade().is_some_and(|ui| ui.get_recording());
            let command = match recording {
                true => ControlCommand::StopRecording,
                false => ControlCommand::StartRecording {
                    include_replay: true,
                },
            };
            send(&weak, command);
        }
    });
    ui.on_switch_source({
        let weak = ui.as_weak();
        move |second| send(&weak, ControlCommand::SwitchSource { second })
    });
    gallery::refresh(&ui.as_weak());
    update_page::check_if_wanted(&ui);

    let weak = ui.as_weak();
    std::thread::spawn(move || follow_engine(weak));
    let weak = ui.as_weak();
    let activate = activate.0 as isize;
    std::thread::spawn(move || {
        start_engine_if_wanted(&weak);
        while unsafe { WaitForSingleObject(HANDLE(activate as *mut _), INFINITE) }.0 == 0 {
            if slint::invoke_from_event_loop(bring_to_front).is_err() {
                return;
            }
            start_engine_if_wanted(&weak);
        }
    });
    ui.run()?;
    editor::finish(&ui);
    settings::finish();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_second_source_is_named_while_it_is_captured() {
        let mut status = EngineStatus {
            capturing: true,
            executable: Some("valheim.exe".into()),
            ..Default::default()
        };
        assert_eq!(state_labels(&status).0, "valheim");
        status.second_source = Some("Display 2".into());
        assert_eq!(state_labels(&status).0, "Display 2");
    }
}
