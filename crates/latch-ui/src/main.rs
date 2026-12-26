//! Quick Controls: a small window that shows engine state and sends commands over the control pipe.
//! It owns no capture state, so closing it never affects recording or the replay buffer.

#![windows_subsystem = "windows"]

use std::time::Duration;

use latch_shared::{ControlCommand, ControlRequest, EngineStatus, request};

slint::include_modules!();

fn clock(seconds: f64) -> String {
    let seconds = seconds as u64;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

/// Peak (0..1) to a bar position: -60 dBFS is empty, 0 dBFS is full.
fn bar(peak: f32) -> f32 {
    if peak <= 0.0 {
        0.0
    } else {
        ((20.0 * peak.log10() + 60.0) / 60.0).clamp(0.0, 1.0)
    }
}

fn show(ui: &Quick, status: Option<EngineStatus>) {
    let Some(s) = status else {
        ui.set_online(false);
        ui.set_headline("Engine not running".into());
        ui.set_detail("Replay and recording are unavailable".into());
        ui.set_error("".into());
        return;
    };
    ui.set_online(true);
    ui.set_capturing(s.capturing);
    ui.set_replay_on(s.capturing && s.replay_enabled);
    ui.set_replay_text(clock(s.retained_seconds).into());
    ui.set_can_save(s.capturing && s.retained_seconds > 0.0 && !s.save_in_progress);
    ui.set_recording(s.recording);
    ui.set_recording_text(clock(s.recording_seconds).into());
    ui.set_headline(
        if s.capturing {
            s.executable.clone().unwrap_or_default()
        } else {
            "Not capturing".into()
        }
        .into(),
    );
    ui.set_detail(
        if s.capturing {
            s.capture_backend.clone().unwrap_or_default()
        } else {
            "Press the arm hotkey in a game".into()
        }
        .into(),
    );
    for source in &s.audio {
        let level = bar(source.peak);
        let note = if !source.connected {
            "no device".to_owned()
        } else if source.silent_seconds.is_some_and(|silent| silent > 10.0) {
            "silent".to_owned()
        } else {
            String::new()
        };
        if source.source == "system" {
            ui.set_system_level(level);
            ui.set_system_note(note.into());
            ui.set_system_connected(source.connected);
        } else {
            ui.set_mic_level(level);
            ui.set_mic_note(note.into());
            ui.set_mic_connected(source.connected);
        }
    }
    ui.set_error(s.last_error.unwrap_or_default().into());
}

/// Commands run off the UI thread: the engine can take seconds to answer while it arms.
fn send(command: ControlCommand) {
    std::thread::spawn(move || {
        let _ = request(&ControlRequest::new(300, command));
    });
}

fn main() -> Result<(), slint::PlatformError> {
    let ui = Quick::new()?;
    ui.on_save_replay(|| send(ControlCommand::SaveReplay));
    let weak = ui.as_weak();
    ui.on_toggle_replay(move || {
        let on = weak.upgrade().is_some_and(|ui| ui.get_replay_on());
        send(ControlCommand::SetReplayEnabled { enabled: !on });
    });
    let weak = ui.as_weak();
    ui.on_toggle_recording(move || {
        if weak.upgrade().is_some_and(|ui| ui.get_recording()) {
            send(ControlCommand::StopRecording);
        } else {
            send(ControlCommand::StartRecording {
                include_replay: true,
            });
        }
    });
    ui.on_start_engine(|| {
        // The engine ships next to this executable.
        if let Ok(exe) = std::env::current_exe()
            && let Some(engine) = exe.parent().map(|dir| dir.join("latch-engine.exe"))
        {
            let _ = std::process::Command::new(engine)
                .arg("--background")
                .spawn();
        }
    });

    let weak = ui.as_weak();
    std::thread::spawn(move || {
        loop {
            let status = request(&ControlRequest::new(301, ControlCommand::QueryStatus))
                .ok()
                .and_then(|response| response.status);
            if weak
                .upgrade_in_event_loop(move |ui| show(&ui, status))
                .is_err()
            {
                break;
            }
            // shortcut: fixed 1 s poll; the engine has no push channel yet, so the bars update at 1 Hz.
            std::thread::sleep(Duration::from_secs(1));
        }
    });
    ui.run()
}
