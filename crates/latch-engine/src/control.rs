use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::windows::io::FromRawHandle;

use latch_shared::{
    AudioDeviceInfo, ControlCommand, ControlRequest, ControlResponse, EngineConfig, EngineStatus,
    FpsAccess, GameCapture, MAX_CONTROL_MESSAGE_BYTES, MicrophoneMode, MonitorView,
    NotificationGroup, NotificationKind, parse_held_key, parse_hotkey,
};
use windows::Win32::Foundation::{
    ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE, LPARAM, WPARAM,
};
use windows::Win32::Storage::FileSystem::{
    FILE_FLAG_FIRST_PIPE_INSTANCE, FlushFileBuffers, PIPE_ACCESS_DUPLEX,
};
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_WAIT, PeekNamedPipe,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PostThreadMessageW, TranslateMessage, WM_APP, WM_HOTKEY,
    WM_QUIT,
};

use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::monitor::access::FpsAccessControl;
use crate::output::{available_output_path, available_screenshot_path, local_timestamp};
use crate::profiles::{
    current_game_name, initialize as initialize_profiles, start_hook as start_profile_hook,
    stop_hook as stop_profile_hook,
};
use crate::replay::ReplayLimits;
use crate::session::{Backend, Session, SessionOptions, TalkRule};
use crate::settings::{self, output_root};
use crate::targets::Source;
use crate::tray;

const CLIENT_TIMEOUT: Duration = Duration::from_secs(2);
const WM_RECONFIGURE_HOTKEYS: u32 = WM_APP + 4;

#[derive(Default)]
pub struct ControlState {
    config: EngineConfig,
    session: Option<Session>,
    hotkeys: Option<Hotkeys>,
    save_worker: Option<JoinHandle<Result<PathBuf, String>>>,
    last_error: Option<String>,
    /// Length of the replay being saved, for the notification.
    save_seconds: u64,
    recording_since: Option<Instant>,
    /// Cached: reading it spawns reg.exe, too slow for every status poll.
    autostart: bool,
    /// `EngineStatus::last_saved`; a screenshot is saved on a thread of its own.
    last_saved: Arc<Mutex<Option<PathBuf>>>,
    fps_access: Option<FpsAccessControl>,
}

impl ControlState {
    fn new(config: EngineConfig, hotkeys: Hotkeys) -> Self {
        let mut state = Self::default();
        state.config = config;
        state.hotkeys = Some(hotkeys);
        state.autostart = settings::autostart_enabled();
        state.fps_access = FpsAccessControl::new(&settings::data_directory())
            .inspect_err(|error| eprintln!("FPS access unknown: {error}"))
            .ok();
        state
    }

    pub fn handle(&mut self, request: ControlRequest) -> (ControlResponse, bool) {
        self.reap();
        let id = request.id;
        let is_query = matches!(request.command, ControlCommand::QueryStatus);
        let include_config = matches!(
            request.command,
            ControlCommand::GetConfig | ControlCommand::SetConfig { .. }
        );
        let mut restart_required = Vec::new();
        if matches!(request.command, ControlCommand::ListCaptureSources) {
            let mut response = ControlResponse::success(id, self.status());
            response.sources = Some(crate::targets::sources());
            return (response, false);
        }
        if matches!(request.command, ControlCommand::ListAudioDevices) {
            // On its own thread: COM must not be set up on the control thread.
            let listed = std::thread::spawn(crate::audio::list_endpoints)
                .join()
                .unwrap_or_else(|_| Err("listing audio devices failed".into()));
            let response = match listed {
                Ok(devices) => ControlResponse {
                    audio_devices: Some(
                        devices
                            .into_iter()
                            .map(|(direction, name, default)| AudioDeviceInfo {
                                name,
                                input: direction == "input",
                                default,
                            })
                            .collect(),
                    ),
                    ..ControlResponse::success(id, self.status())
                },
                Err(error) => ControlResponse::error(id, error),
            };
            return (response, false);
        }
        let result = match request.command {
            ControlCommand::StartCapture { pid, backend } => backend
                .map(|backend| Backend::parse(Some(&backend)))
                .transpose()
                .and_then(|backend| self.start_capture(pid, backend))
                .inspect(|()| {
                    if let Some(session) = &self.session {
                        let shared = &session.shared;
                        let how = shared.backend().unwrap_or("capture");
                        tray::notify(
                            NotificationKind::CaptureStarted,
                            "Capture started",
                            &format!("{} ({how})", shared.executable),
                        );
                    }
                }),
            ControlCommand::SetAutostart { enabled } => {
                settings::set_autostart(enabled).inspect(|()| self.autostart = enabled)
            }
            ControlCommand::GetConfig => Ok(()),
            ControlCommand::SetConfig { config } => self.set_config(*config).map(|restart| {
                restart_required = restart;
            }),
            ControlCommand::SetCaptureTarget { target } => {
                self.config.capture_target = target;
                crate::auto_capture::configure(&self.config);
                settings::save(&self.config)
            }
            ControlCommand::StopCapture => match self.session.take() {
                Some(session) => {
                    crate::auto_capture::leave_alone(session.shared.pid);
                    session.stop().map(|recording| {
                        tray::notify(NotificationKind::CaptureEnded, "Latch", "Capture stopped");
                        if let Some(path) = recording {
                            self.file_saved(path);
                        }
                    })
                }
                None => Err("capture is not active".into()),
            },
            ControlCommand::StartRecording { include_replay } => {
                // Explicit request AND the setting: a plain press must not write old footage.
                let include_replay = include_replay && self.config.recording_includes_replay;
                let root = output_root(&self.config);
                crate::storage::check_space(&root, crate::storage::RECORDING_RESERVE)
                    .and_then(|()| self.ensure_session())
                    .and_then(|session| {
                        let output = available_output_path(
                            &root,
                            &session.shared.executable,
                            local_timestamp(),
                            false,
                        );
                        session.start_recording(output, include_replay)
                    })
                    .inspect(|()| {
                        self.recording_since = Some(Instant::now());
                        tray::notify(
                            NotificationKind::RecordingStarted,
                            "Recording started",
                            &current_game_label(&self.session),
                        )
                    })
            }
            ControlCommand::StopRecording => match &self.session {
                Some(session) => session.stop_recording().map(|saved| match saved {
                    Some(path) => {
                        tray::notify(
                            NotificationKind::RecordingSaved,
                            "Recording saved",
                            &file_label(&path),
                        );
                        self.file_saved(path);
                    }
                    None => tray::notify_about(
                        Some(NotificationGroup::Recording),
                        NotificationKind::Info,
                        "Latch",
                        "No recording was active",
                    ),
                }),
                None => Err("capture is not active".into()),
            },
            ControlCommand::SaveReplay => self.save_replay().inspect(|()| {
                tray::notify_about(
                    Some(NotificationGroup::ReplaySaved),
                    NotificationKind::Info,
                    "Saving replay",
                    "Writing the buffered footage...",
                )
            }),
            ControlCommand::SetReplayEnabled { enabled } => match &self.session {
                Some(session) => {
                    session.shared.set_replay_enabled(enabled);
                    tray::notify(
                        if enabled {
                            NotificationKind::ReplayOn
                        } else {
                            NotificationKind::ReplayOff
                        },
                        if enabled {
                            "Instant Replay on"
                        } else {
                            "Instant Replay paused"
                        },
                        &captured_label(session),
                    );
                    Ok(())
                }
                None => Err("no replay session is active".into()),
            },
            ControlCommand::TakeScreenshot => self.take_screenshot(),
            ControlCommand::SwitchSource { second } => self.switch_source(second),
            ControlCommand::NextMonitorView => {
                let mut config = self.config.clone();
                config.monitor.view = config.monitor.view.next();
                let view = config.monitor.view;
                self.set_config(config).map(|_| {
                    // Over a game the change is seen; elsewhere the shortcut would seem to do nothing.
                    if !crate::monitor::has_game() {
                        tray::notify_about(
                            None,
                            NotificationKind::Info,
                            "Performance monitor",
                            match view {
                                MonitorView::Off => "Off",
                                MonitorView::Bar => "Bar",
                                MonitorView::Panel => "Panel",
                            },
                        );
                    }
                })
            }
            ControlCommand::SetFpsAccess { allowed } => self.set_fps_access(allowed),
            ControlCommand::AddMarker { .. } => Err("markers are not implemented".into()),
            ControlCommand::ListCaptureSources
            | ControlCommand::ListAudioDevices
            | ControlCommand::QueryStatus => Ok(()),
            ControlCommand::Shutdown => {
                if let Some(session) = self.session.take() {
                    if let Err(error) = session.stop() {
                        self.last_error = Some(error);
                    }
                }
                let _ = self.join_save();
                return (ControlResponse::success(id, self.status()), true);
            }
        };
        match result {
            Ok(()) => {
                let mut response = ControlResponse::success(id, self.status());
                if include_config {
                    response.config = Some(self.config.clone());
                    response.restart_required = restart_required;
                }
                (response, false)
            }
            Err(error) => {
                if !is_query {
                    tray::notify(NotificationKind::Error, "Latch error", &error);
                }
                (ControlResponse::error(id, error), false)
            }
        }
    }

    /// The user took back the use of the hook in a game with anti-cheat: goes on with Windows' capture.
    fn end_withdrawn_hook(&mut self) {
        let Some(session) = self.session.take_if(|session| {
            let shared = &session.shared;
            shared
                .despite_anti_cheat
                .load(std::sync::atomic::Ordering::Relaxed)
                && !self.config.hooks_despite_anti_cheat(&shared.executable)
        }) else {
            return;
        };
        let (pid, recording) = (session.shared.pid, session.shared.recording());
        match session.stop() {
            Ok(Some(path)) => self.file_saved(path),
            Ok(None) => {}
            Err(error) => self.last_error = Some(error),
        }
        let result = self.start_capture(Some(pid), None).and_then(|()| {
            if !recording {
                return Ok(());
            }
            let command = ControlCommand::StartRecording {
                include_replay: false,
            };
            let (response, _) = self.handle(ControlRequest::new(0, command));
            response.error.map_or(Ok(()), Err)
        });
        match result {
            Ok(()) => tray::notify_about(
                Some(NotificationGroup::CaptureSwitched),
                NotificationKind::Info,
                "Capture goes on without the game hook",
                "The replay starts anew.",
            ),
            Err(error) => {
                tray::notify(NotificationKind::Error, "Capture ended", &error);
                self.last_error = Some(error);
            }
        }
    }

    fn set_fps_access(&self, allowed: bool) -> Result<(), String> {
        const TITLE: &str = "FPS without the game hook";
        let access = self
            .fps_access
            .as_ref()
            .ok_or("Windows did not say which user this is")?;
        access
            .set(allowed, |result| {
                let text = match result {
                    Ok(FpsAccess::Allowed) => "Allowed",
                    Ok(FpsAccess::SignInAgain) => {
                        "Allowed. Sign out of Windows and in again to use it."
                    }
                    Ok(FpsAccess::NotAllowed) => "No longer allowed",
                    Err(error) => {
                        tray::notify(NotificationKind::Error, TITLE, &error.to_string());
                        return;
                    }
                };
                tray::notify_about(None, NotificationKind::Info, TITLE, text);
                crate::monitor::refresh();
            })
            .map_err(|error| error.to_string())
    }

    fn set_config(&mut self, config: EngineConfig) -> Result<Vec<String>, String> {
        config.validate()?;
        settings::save(&config)?;

        let hotkeys_changed = self.config.hotkeys != config.hotkeys;
        let sidebar_changed = self.config.overlay_sidebar != config.overlay_sidebar;
        let vulkan_changed = self.config.vulkan_layer != config.vulkan_layer;
        self.config = config;
        crate::meters::configure(&self.config.audio);
        crate::auto_capture::configure(&self.config);
        crate::monitor::configure(&self.config);
        if let Some(session) = &self.session {
            self.apply_switch_rules(session);
            let shared = &session.shared;
            session.set_talk(talk_rule(&settings_for(
                &self.config,
                shared.pid,
                &shared.executable,
            )));
        }
        tray::apply_config(&self.config, output_root(&self.config));

        let mut restart = Vec::new();
        if vulkan_changed {
            // The layer is registered at startup and games must restart before the loader reads it.
            restart.push("vulkan_layer".into());
        }
        if hotkeys_changed || sidebar_changed {
            let update = self.hotkeys.as_ref().map_or_else(
                || Err("hotkey thread is not running".to_owned()),
                |hotkeys| {
                    hotkeys.reconfigure(self.config.hotkeys.clone(), self.config.overlay_sidebar)
                },
            );
            if let Err(error) = update {
                eprintln!("live hotkey update failed: {error}; restart required");
                if hotkeys_changed {
                    restart.push("hotkeys".into());
                }
                if sidebar_changed {
                    restart.push("overlay_sidebar".into());
                }
            }
        }
        self.end_withdrawn_hook();
        Ok(restart)
    }

    fn start_capture(&mut self, pid: Option<u32>, backend: Option<Backend>) -> Result<(), String> {
        if self.session.is_some() {
            return Err("capture is already active".into());
        }
        let options = session_options(&self.config, pid, backend)?;
        let session = Session::start(options)?;
        self.apply_switch_rules(&session);
        self.session = Some(session);
        self.last_error = None;
        Ok(())
    }

    fn apply_switch_rules(&self, session: &Session) {
        let rules = &self.config.source_switch;
        session.set_switch_rules(rules.return_with_game, rules.keep_after_game);
    }

    fn switch_source(&self, second: bool) -> Result<(), String> {
        let session = self.session.as_ref().ok_or("capture is not active")?;
        let state = session.switch_state();
        if !state.can_switch {
            return Err(match state.second {
                Some(_) => "the game has closed",
                None => "this capture cannot switch sources; it needs a capture of a game",
            }
            .into());
        }
        if !second {
            return session.show_game();
        }
        // Whatever the setting or the window has become: the one shown stays.
        if state.second.is_some() && state.switching {
            return session.keep_second();
        }
        session.show_second(crate::targets::second_view(
            session.shared.pid,
            session.shared.source,
            &self.config.source_switch.second,
        )?)
    }

    /// Recording without armed capture arms it on the foreground window first.
    fn ensure_session(&mut self) -> Result<&Session, String> {
        if self.session.is_none() {
            self.start_capture(None, None)?;
        }
        Ok(self.session.as_ref().expect("session was started"))
    }

    fn save_replay(&mut self) -> Result<(), String> {
        if self.save_worker.is_some() {
            return Err("a replay save is already in progress".into());
        }
        let session = self
            .session
            .as_ref()
            .ok_or_else(|| "no replay buffer is available".to_owned())?;
        let root = output_root(&self.config);
        let (buffered, length_us) = session.shared.replay.lock().map_or((0, 0), |replay| {
            let usage = replay.memory_usage();
            (usage.total_bytes as u64, usage.retained_us)
        });
        crate::storage::check_space(&root, buffered + buffered / 8)?;
        let output =
            available_output_path(&root, &session.shared.executable, local_timestamp(), true);
        self.save_worker = Some(session.save_replay(output)?);
        self.save_seconds = (length_us as f64 / 1_000_000.0).round() as u64;
        Ok(())
    }

    fn file_saved(&self, saved: PathBuf) {
        remember_saved(&self.last_saved, &saved);
        crate::storage::after_save(
            output_root(&self.config),
            self.config.storage_limit_gb,
            saved,
        );
    }

    /// The picture is taken and written on a worker; the result is a notification.
    fn take_screenshot(&mut self) -> Result<(), String> {
        let (frame, source, name) = match &self.session {
            Some(session) => (
                Some(session.request_screenshot()?),
                session.live_source(),
                session.shared.executable.clone(),
            ),
            None => {
                // Without a capture: the chosen display, else the window in front.
                let target = match &self.config.capture_target {
                    display @ latch_shared::CaptureTarget::Display { .. } => display.clone(),
                    _ => latch_shared::CaptureTarget::Foreground,
                };
                let (pid, source) = crate::targets::resolve(None, &target)?;
                let name = match source {
                    crate::targets::Source::Monitor(_) => "Desktop".into(),
                    crate::targets::Source::Window(_) => {
                        crate::profiles::process_name(pid).unwrap_or_else(|_| "Other".into())
                    }
                };
                (None, source, name)
            }
        };
        let root = output_root(&self.config);
        let last_saved = self.last_saved.clone();
        std::thread::spawn(move || {
            let pixels = frame
                .and_then(|frame| frame.recv_timeout(Duration::from_secs(1)).ok())
                // Nothing drew in the meantime (a still window): ask Windows for the picture.
                .unwrap_or_else(|| crate::screenshot::capture_once(source));
            let path = available_screenshot_path(&root, &name, local_timestamp());
            match pixels.and_then(|pixels| crate::screenshot::save_png(&path, &pixels)) {
                Ok(()) => {
                    remember_saved(&last_saved, &path);
                    tray::notify(
                        NotificationKind::ScreenshotSaved,
                        "Screenshot saved",
                        &file_label(&path),
                    );
                }
                Err(error) => {
                    eprintln!("screenshot failed: {error}");
                    tray::notify(NotificationKind::Error, "Screenshot failed", &error);
                }
            }
        });
        Ok(())
    }

    fn status(&mut self) -> EngineStatus {
        let mut status = EngineStatus {
            save_in_progress: self.save_worker.is_some(),
            executable: Some(current_game_name()),
            capture_target: self.config.capture_target.clone(),
            autostart: self.autostart,
            last_error: self.last_error.clone(),
            monitor_view: Some(self.config.monitor.view),
            fps_access: self
                .fps_access
                .as_ref()
                .map_or_else(Default::default, FpsAccessControl::state),
            protected_programs: crate::hook_policy::protected_programs(),
            last_saved: self
                .last_saved
                .lock()
                .ok()
                .and_then(|path| Some(path.as_ref()?.to_string_lossy().into_owned())),
            ..Default::default()
        };
        if let Some(session) = &self.session {
            let shared = &session.shared;
            status.capturing = true;
            status.recording = shared.recording();
            status.recording_seconds = self
                .recording_since
                .filter(|_| status.recording)
                .map_or(0.0, |since| since.elapsed().as_secs_f64());
            status.replay_enabled = shared.replay_enabled();
            let switch = session.switch_state();
            status.can_switch_source = switch.can_switch;
            status.second_source = switch.second;
            status.switching_source = switch.switching;
            status.capture_backend = shared.backend().map(str::to_owned);
            status.video_codec = shared.info.get().map(|info| info.codec);
            status.hdr = shared.info.get().is_some_and(|info| info.hdr.is_some());
            status.executable = Some(shared.executable.clone());
            if let Ok(audio) = shared.audio_status.lock() {
                status.audio = audio.clone();
            }
            status.encoded_frames = shared
                .encoded_frames
                .load(std::sync::atomic::Ordering::Relaxed);
            if let Ok(replay) = shared.replay.lock() {
                let usage = replay.memory_usage();
                status.retained_seconds = usage.retained_us as f64 / 1_000_000.0;
                status.replay_bytes = usage.total_bytes as u64;
            }
            if let Ok(error) = shared.last_error.lock() {
                status.last_error = error.clone().or(status.last_error);
            }
        }
        status
    }

    fn reap(&mut self) {
        if self
            .save_worker
            .as_ref()
            .is_some_and(|worker| worker.is_finished())
        {
            let _ = self.join_save();
        }
        if self.session.as_ref().is_some_and(Session::is_finished) {
            let session = self.session.take().expect("session checked");
            // A problem during the capture, which can have ended normally all the same.
            let last_message = session
                .shared
                .last_error
                .lock()
                .ok()
                .and_then(|message| message.clone());
            match session.stop() {
                Ok(recording) => {
                    tray::notify(
                        NotificationKind::CaptureEnded,
                        "Capture ended",
                        "the game closed",
                    );
                    self.last_error = last_message;
                    if let Some(path) = recording {
                        self.file_saved(path);
                    }
                }
                Err(error) => {
                    tray::notify_about(
                        Some(NotificationGroup::Problems),
                        NotificationKind::CaptureEnded,
                        "Capture stopped by an error",
                        &error,
                    );
                    self.last_error = Some(error);
                }
            }
        }
    }

    fn join_save(&mut self) -> Result<(), String> {
        let Some(worker) = self.save_worker.take() else {
            return Ok(());
        };
        match worker.join() {
            Ok(Ok(path)) => {
                eprintln!("replay saved: {}", path.display());
                tray::notify(
                    NotificationKind::ReplaySaved,
                    "Replay saved",
                    &saved_text(self.save_seconds, &path),
                );
                self.file_saved(path);
                Ok(())
            }
            Ok(Err(error)) => {
                self.last_error = Some(error.clone());
                tray::notify(NotificationKind::Error, "Replay save failed", &error);
                Err(error)
            }
            Err(_) => {
                self.last_error = Some("replay save worker panicked".into());
                tray::notify(
                    NotificationKind::Error,
                    "Replay save failed",
                    "the save worker crashed",
                );
                Err("replay save worker panicked".into())
            }
        }
    }
}

impl Drop for ControlState {
    fn drop(&mut self) {
        if let Some(session) = self.session.take() {
            if let Err(error) = session.stop() {
                eprintln!("capture shutdown failed: {error}");
            }
        }
        let _ = self.join_save();
    }
}

/// New keys, sidebar on/off, and where the hotkey thread reports the combinations it could not
/// register (so the caller can fall back to `restart_required`).
type HotkeyUpdate = (
    latch_shared::Hotkeys,
    bool,
    std::sync::mpsc::SyncSender<Vec<String>>,
);

struct Hotkeys {
    thread_id: u32,
    handle: Option<JoinHandle<()>>,
}

impl Hotkeys {
    fn start(keys: latch_shared::Hotkeys, sidebar: bool) -> Result<Self, String> {
        let (sender, receiver) = std::sync::mpsc::sync_channel(0);
        let handle = std::thread::spawn(move || hotkey_thread(sender, keys, sidebar));
        let thread_id = receiver
            .recv()
            .map_err(|_| "hotkey thread failed to start".to_owned())??;
        Ok(Self {
            thread_id,
            handle: Some(handle),
        })
    }

    /// Re-registers on the hotkey thread. Ok only when every combination registered cleanly.
    fn reconfigure(&self, keys: latch_shared::Hotkeys, sidebar: bool) -> Result<(), String> {
        let (reply, answer) = std::sync::mpsc::sync_channel::<Vec<String>>(1);
        let update: *mut HotkeyUpdate = Box::into_raw(Box::new((keys, sidebar, reply)));
        let posted = unsafe {
            PostThreadMessageW(
                self.thread_id,
                WM_RECONFIGURE_HOTKEYS,
                WPARAM(0),
                LPARAM(update as isize),
            )
        };
        if let Err(error) = posted {
            unsafe { drop(Box::from_raw(update)) };
            return Err(error.to_string());
        }
        match answer.recv_timeout(Duration::from_secs(2)) {
            Ok(failed) if failed.is_empty() => Ok(()),
            Ok(failed) => Err(format!("could not register {}", failed.join(", "))),
            Err(_) => Err("hotkey thread did not answer".into()),
        }
    }
}

impl Drop for Hotkeys {
    fn drop(&mut self) {
        unsafe {
            let _ = PostThreadMessageW(
                self.thread_id,
                WM_QUIT,
                Default::default(),
                Default::default(),
            );
        }
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn hotkey_action(id: usize) {
    if id == 4 {
        tray::toggle_sidebar();
        return;
    }
    if id == 6 {
        tray::toggle_popup();
        return;
    }
    let request = match id {
        1 => ControlRequest::new(101, ControlCommand::SaveReplay),
        2 | 3 | 7 => ControlRequest::new(102, ControlCommand::QueryStatus),
        5 => ControlRequest::new(105, ControlCommand::TakeScreenshot),
        8 => ControlRequest::new(108, ControlCommand::NextMonitorView),
        _ => return,
    };
    let status = match request_checked(&request) {
        Ok(response) => response.status.unwrap_or_default(),
        Err(error) => return eprintln!("hotkey command failed: {error}"),
    };
    let command = match id {
        2 if status.recording => ControlCommand::StopRecording,
        2 => ControlCommand::StartRecording {
            include_replay: true,
        },
        // Not armed: arm capture + replay on the foreground game. Armed: toggle replay.
        3 if status.capturing => ControlCommand::SetReplayEnabled {
            enabled: !status.replay_enabled,
        },
        3 => ControlCommand::StartCapture {
            pid: None,
            backend: None,
        },
        7 => ControlCommand::SwitchSource {
            second: switch_to_second(&status),
        },
        _ => return,
    };
    if let Err(error) = request_checked(&ControlRequest::new(104, command)) {
        eprintln!("hotkey command failed: {error}");
    }
}

/// The shortcut asks for the source that is not shown; while a change is waiting, for the shown one,
/// which cancels it.
fn switch_to_second(status: &EngineStatus) -> bool {
    status.second_source.is_some() == status.switching_source
}

/// `request`, with a refused command (ok = false) turned into an error.
fn request_checked(message: &ControlRequest) -> Result<ControlResponse, String> {
    let response = request(message)?;
    if response.ok {
        Ok(response)
    } else {
        Err(response.error.unwrap_or_else(|| "command failed".into()))
    }
}

/// Registers every enabled combination; returns the ones that could not be registered.
fn register_hotkeys(
    keys: &latch_shared::Hotkeys,
    sidebar: bool,
    registered: &mut Vec<i32>,
) -> Vec<String> {
    let mut failed = Vec::new();
    let mut hotkeys = vec![
        (1, &keys.save_replay),
        (2, &keys.toggle_recording),
        (3, &keys.toggle_replay),
        (5, &keys.screenshot),
    ];
    if sidebar {
        hotkeys.push((4, &keys.toggle_sidebar));
    }
    if !keys.open_popup.is_empty() {
        hotkeys.push((6, &keys.open_popup));
    }
    if !keys.switch_source.is_empty() {
        hotkeys.push((7, &keys.switch_source));
    }
    if !keys.toggle_monitor.is_empty() {
        hotkeys.push((8, &keys.toggle_monitor));
    }
    for (id, text) in hotkeys {
        // Another program may own a combination (overlays often do). Losing one hotkey must
        // not take the recorder down; the control pipe still offers every command.
        let registration = parse_hotkey(text).and_then(|(modifiers, key)| {
            let modifiers = HOT_KEY_MODIFIERS(modifiers) | MOD_NOREPEAT;
            unsafe { RegisterHotKey(None, id, modifiers, key) }.map_err(|error| error.to_string())
        });
        match registration {
            Ok(()) => registered.push(id),
            Err(error) => {
                eprintln!("hotkey {text} is unavailable: {error}");
                failed.push(text.clone());
            }
        }
    }
    failed
}

fn hotkey_thread(
    startup: std::sync::mpsc::SyncSender<Result<u32, String>>,
    keys: latch_shared::Hotkeys,
    sidebar: bool,
) {
    initialize_profiles();
    let profile_hook = match start_profile_hook() {
        Ok(hook) => Some(hook),
        Err(error) => {
            eprintln!("foreground profile hook failed: {error}");
            None
        }
    };
    let thread_id = unsafe { GetCurrentThreadId() };
    let mut registered = Vec::new();
    let taken = register_hotkeys(&keys, sidebar, &mut registered);
    let tray_window = crate::tray::create();
    if !taken.is_empty() {
        tray::notify(
            NotificationKind::Error,
            "Shortcuts not available",
            &format!(
                "{} in use by another program, such as the NVIDIA overlay. Choose others in Settings > Shortcuts.",
                taken.join(", ")
            ),
        );
    }
    let _ = startup.send(Ok(thread_id));
    let mut message = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
        if result.0 <= 0 {
            break;
        }
        if message.message == WM_RECONFIGURE_HOTKEYS {
            let (keys, sidebar, reply) =
                unsafe { *Box::from_raw(message.lParam.0 as *mut HotkeyUpdate) };
            for id in registered.drain(..) {
                unsafe {
                    let _ = UnregisterHotKey(None, id);
                }
            }
            let _ = reply.send(register_hotkeys(&keys, sidebar, &mut registered));
            continue;
        }
        if message.message != WM_HOTKEY {
            // The tray window's messages arrive on this loop.
            unsafe {
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
            continue;
        }
        // Arming a capture can take seconds; a worker keeps the tray responsive meanwhile.
        let id = message.wParam.0;
        std::thread::spawn(move || hotkey_action(id));
    }
    crate::tray::destroy(tray_window);
    for id in registered {
        unsafe {
            let _ = UnregisterHotKey(None, id);
        }
    }
    if let Some(hook) = profile_hook {
        stop_profile_hook(hook);
    }
}

pub fn serve() -> Result<(), String> {
    let config = settings::load();
    eprintln!("recordings go to {}", output_root(&config).display());
    tray::init(&config, output_root(&config));
    let hotkeys = Hotkeys::start(config.hotkeys.clone(), config.overlay_sidebar)?;
    crate::meters::configure(&config.audio);
    let mut state = ControlState::new(config, hotkeys);
    crate::events::start();
    crate::auto_capture::configure(&state.config);
    crate::monitor::configure(&state.config);
    let mut monitor_started = false;
    let status = state.status();
    tray::publish(&status);
    crate::events::publish_status(&status);
    loop {
        let handle = unsafe {
            CreateNamedPipeW(
                &windows::core::HSTRING::from(latch_shared::pipe_name()),
                PIPE_ACCESS_DUPLEX | FILE_FLAG_FIRST_PIPE_INSTANCE,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                MAX_CONTROL_MESSAGE_BYTES as u32,
                MAX_CONTROL_MESSAGE_BYTES as u32,
                0,
                None,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(windows::core::Error::from_thread().to_string());
        }
        let mut file = unsafe { File::from_raw_handle(handle.0) };
        // Not before the pipe shows that no other engine runs.
        if !monitor_started {
            monitor_started = true;
            crate::monitor::start();
        }
        // Nothing a client does may end the engine: it owns the replay buffer and recordings.
        match unsafe { ConnectNamedPipe(handle, None) } {
            Ok(()) => {}
            Err(error) if (error.code().0 as u32 & 0xffff) == ERROR_PIPE_CONNECTED.0 => {}
            Err(error) => {
                eprintln!("control connect failed: {error}");
                continue;
            }
        }
        let served = serve_client(&mut file, &mut state);
        match &served {
            Ok(_) => {
                let _ = unsafe { FlushFileBuffers(handle) };
            }
            Err(error) => eprintln!("control client dropped: {error}"),
        }
        let _ = unsafe { DisconnectNamedPipe(handle) };
        if served == Ok(true) {
            crate::monitor::stop();
            return Ok(());
        }
    }
}

/// Waits for a complete request line so a silent or half-written client cannot stall the engine.
pub(crate) fn await_line(file: &File) -> Result<(), String> {
    let handle = HANDLE(file.as_raw_handle());
    let mut buffer = vec![0u8; MAX_CONTROL_MESSAGE_BYTES];
    let started = Instant::now();
    while started.elapsed() < CLIENT_TIMEOUT {
        let mut read = 0;
        unsafe {
            PeekNamedPipe(
                handle,
                Some(buffer.as_mut_ptr().cast()),
                buffer.len() as u32,
                Some(&mut read),
                None,
                None,
            )
        }
        .map_err(|error| error.to_string())?;
        if buffer[..read as usize].contains(&b'\n') {
            return Ok(());
        }
        if read as usize == buffer.len() {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    Err("no complete request arrived in time".into())
}

fn remember_saved(last: &Mutex<Option<PathBuf>>, path: &std::path::Path) {
    if let Ok(mut last) = last.lock() {
        *last = Some(path.to_owned());
    }
}

fn file_label(path: &std::path::Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// "Saved last 1m 30s to <folder> folder"; the folder is the game's, or Desktop.
fn saved_text(seconds: u64, path: &std::path::Path) -> String {
    let length = match (seconds / 60, seconds % 60) {
        (0, seconds) => format!("{seconds}s"),
        (minutes, 0) => format!("{minutes}m"),
        (minutes, seconds) => format!("{minutes}m {seconds}s"),
    };
    let folder = path.parent().map(file_label).unwrap_or_default();
    format!("Saved last {length} to {folder} folder")
}

fn current_game_label(session: &Option<Session>) -> String {
    session.as_ref().map(captured_label).unwrap_or_default()
}

/// The game, or what is captured instead of it.
fn captured_label(session: &Session) -> String {
    let second = session.switch_state().second;
    second.unwrap_or_else(|| session.shared.executable.clone())
}

fn talk_rule(config: &EngineConfig) -> TalkRule {
    match config.audio.microphone_mode {
        _ if !config.audio.microphone => TalkRule::Muted,
        MicrophoneMode::Always => TalkRule::Always,
        MicrophoneMode::PushToTalk => match parse_held_key(&config.hotkeys.push_to_talk) {
            Ok((modifiers, key)) => TalkRule::WhileHeld(modifiers, key),
            // Validated when saved; silence is the safe side of a private microphone.
            Err(_) => TalkRule::Muted,
        },
    }
}

/// The settings for a capture of `executable`; a display on its own (pid 0) has no game profile.
fn settings_for(config: &EngineConfig, pid: u32, executable: &str) -> EngineConfig {
    if pid == 0 {
        config.clone()
    } else {
        config.for_game(executable)
    }
}

/// Finds what to capture and the settings for it, including the program's profile. An explicit
/// `pid` beats the configured target, an explicit `backend` the profile's way of capturing.
pub fn session_options(
    config: &EngineConfig,
    pid: Option<u32>,
    backend: Option<Backend>,
) -> Result<SessionOptions, String> {
    let (pid, mut source) = crate::targets::resolve(pid, &config.capture_target)?;
    let executable = crate::profiles::process_name(pid).unwrap_or_default();
    let window = match source {
        Source::Window(window) => Some(window),
        Source::Monitor(_) => None,
    };
    let capture = match (backend, pid) {
        (None, 1..) => config
            .game_profile(&executable)
            .and_then(|profile| profile.capture),
        _ => None,
    };
    let backend = match (capture, window) {
        (Some(GameCapture::Wgc), _) => Backend::Wgc,
        (Some(GameCapture::Display), Some(window)) => {
            source = crate::targets::display_of(window);
            Backend::Wgc
        }
        _ => backend.unwrap_or(Backend::Auto),
    };
    let hook_despite_anti_cheat = config.hooks_despite_anti_cheat(&executable);
    let config = settings_for(config, pid, &executable);
    Ok(SessionOptions {
        pid,
        source,
        window,
        talk: talk_rule(&config),
        backend,
        hook_despite_anti_cheat,
        codec: config.video_codec,
        hdr: config.hdr_recording,
        bitrate: config.bitrate_mbps * 1_000_000,
        limits: ReplayLimits::new(
            config.replay.duration_seconds,
            config.replay.memory_bytes as usize,
        ),
        audio: config.audio,
    })
}

pub use latch_shared::request;

fn serve_client(file: &mut File, state: &mut ControlState) -> Result<bool, String> {
    await_line(file)?;
    let line = read_line(file)?;
    let (response, shutdown) = match ControlRequest::from_line(line.trim_end()) {
        Ok(request) => state.handle(request),
        Err(error) => (ControlResponse::error(0, error), false),
    };
    if let Some(status) = &response.status {
        tray::publish(status);
        crate::events::publish_status(status);
    }
    crate::monitor::capture(
        state
            .session
            .as_ref()
            .map(|session| Arc::downgrade(&session.shared)),
        state.recording_since,
    );
    serde_json::to_writer(&mut *file, &response).map_err(|error| error.to_string())?;
    file.write_all(b"\n").map_err(|error| error.to_string())?;
    file.flush().map_err(|error| error.to_string())?;
    Ok(shutdown)
}

pub(crate) fn read_line(file: &mut File) -> Result<String, String> {
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let read = reader
        .by_ref()
        .take(MAX_CONTROL_MESSAGE_BYTES as u64 + 1)
        .read_line(&mut line)
        .map_err(|error| error.to_string())?;
    if read == 0 {
        return Err("control connection closed before a message arrived".into());
    }
    if read > MAX_CONTROL_MESSAGE_BYTES || !line.ends_with('\n') {
        return Err("control message exceeds 64 KiB or is incomplete".into());
    }
    Ok(line)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn get_config_returns_current_values_and_invalid_set_changes_nothing() {
        let mut state = ControlState::default();
        state.config.bitrate_mbps = 37;
        let (response, _) = state.handle(ControlRequest::new(10, ControlCommand::GetConfig));
        assert_eq!(response.config.unwrap().bitrate_mbps, 37);

        let invalid = EngineConfig {
            bitrate_mbps: 0,
            ..state.config.clone()
        };
        let (response, _) = state.handle(ControlRequest::new(
            11,
            ControlCommand::SetConfig {
                config: Box::new(invalid),
            },
        ));
        assert!(!response.ok);
        assert!(response.error.unwrap().contains("bitrate_mbps"));
        assert_eq!(state.config.bitrate_mbps, 37);
    }

    #[test]
    fn status_and_shutdown_are_real_but_unavailable_commands_fail_visibly() {
        let mut state = ControlState::default();
        let (status, shutdown) = state.handle(ControlRequest::new(1, ControlCommand::QueryStatus));
        assert!(status.ok);
        assert!(!shutdown);
        let (unavailable, _) = state.handle(ControlRequest::new(2, ControlCommand::SaveReplay));
        assert!(!unavailable.ok);
        assert!(unavailable.error.unwrap().contains("replay"));
        let (_, shutdown) = state.handle(ControlRequest::new(3, ControlCommand::Shutdown));
        assert!(shutdown);
    }

    #[test]
    fn switching_needs_a_capture_and_the_shortcut_toggles_or_cancels() {
        let mut state = ControlState::default();
        let (response, _) = state.handle(ControlRequest::new(
            1,
            ControlCommand::SwitchSource { second: true },
        ));
        assert_eq!(response.error.as_deref(), Some("capture is not active"));

        let mut status = EngineStatus::default();
        assert!(switch_to_second(&status));
        status.switching_source = true;
        assert!(!switch_to_second(&status));
        status.second_source = Some("Display 2".into());
        assert!(switch_to_second(&status));
        status.switching_source = false;
        assert!(!switch_to_second(&status));
    }

    #[test]
    fn status_names_the_last_saved_file() {
        let mut state = ControlState::default();
        assert_eq!(state.status().last_saved, None);
        let last = state.last_saved.clone();
        for name in ["a.mkv", "b.png"] {
            remember_saved(&last, std::path::Path::new(name));
            assert_eq!(state.status().last_saved.as_deref(), Some(name));
        }
    }
}
