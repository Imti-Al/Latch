//! View logic shared by the Slint clients (sidebar, app): capture-target labels, config edits over
//! IPC and shortcut capture. No UI toolkit or Windows API here.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::{
    AudioDeviceInfo, AudioProfile, AudioTracks, CaptureSources, CaptureTarget, ControlCommand,
    ControlRequest, EngineConfig, EngineEvent, EngineStatus, GameCapture, GameProfile,
    MONITOR_BACKGROUND, MONITOR_CONTRAST, MONITOR_TEXT_SIZE, MeterLevel, MicrophoneMode,
    MonitorDetail, MonitorInfo, MonitorView, ScreenPosition, SecondSource, SidebarMonitor,
    VideoCodec, parse_held_key, parse_hotkey, program_key, request, subscribe_meters,
};

pub fn clock(seconds: f64) -> String {
    let seconds = seconds.max(0.0) as u64;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

fn window_label(exe: &str, title: &str) -> String {
    let title: String = title.chars().take(30).collect();
    format!("{exe} - {title}")
}

/// How a capture target is shown by a mode selector plus a window/display picker.
#[derive(Debug, Clone, PartialEq)]
pub struct TargetView {
    /// 0 fullscreen game, 1 window, 2 foreground, 3 display
    pub mode: i32,
    pub labels: Vec<String>,
    pub index: usize,
    pub note: String,
    /// The target is not available right now.
    pub warn: bool,
}

pub fn target_view(target: &CaptureTarget, sources: &CaptureSources) -> TargetView {
    let (mode, labels, index, note, warn) = match target {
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
            let missing = found.is_none();
            if missing {
                labels.push(format!("{wanted} (not open)"));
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
            let mut labels: Vec<String> = sources.monitors.iter().map(monitor_label).collect();
            let missing = *index as usize >= labels.len();
            if missing {
                labels.push(format!("Display {} (not connected)", index + 1));
            }
            let note = if missing {
                format!("Display {} is not connected.", index + 1)
            } else {
                "Captures the whole display; no game hook.".into()
            };
            let selected = if missing {
                labels.len() - 1
            } else {
                *index as usize
            };
            (3, labels, selected, note, missing)
        }
    };
    TargetView {
        mode,
        labels,
        index,
        note,
        warn,
    }
}

/// The one selector for the second source: `values[index]` is the current one.
#[derive(Debug, Clone, PartialEq)]
pub struct SecondSourceView {
    pub labels: Vec<String>,
    pub values: Vec<SecondSource>,
    pub index: usize,
    /// It is not available right now.
    pub missing: bool,
}

pub fn second_source_view(second: &SecondSource, sources: &CaptureSources) -> SecondSourceView {
    let mut labels = vec!["Display the game is on".to_owned()];
    let mut values = vec![SecondSource::GameDisplay];
    for monitor in &sources.monitors {
        labels.push(monitor_label(monitor));
        values.push(SecondSource::Display {
            name: monitor.name.clone(),
        });
    }
    for window in &sources.windows {
        labels.push(window_label(&window.exe, &window.title));
        values.push(SecondSource::Window {
            exe: window.exe.clone(),
        });
    }
    let same = |value: &SecondSource| match (value, second) {
        (SecondSource::Window { exe }, SecondSource::Window { exe: wanted }) => {
            program_key(exe) == program_key(wanted)
        }
        _ => value == second,
    };
    let found = values.iter().position(same);
    if found.is_none() {
        labels.push(match second {
            SecondSource::GameDisplay => unreachable!("always listed"),
            SecondSource::Display { .. } => "Display (not connected)".into(),
            SecondSource::Window { exe } => format!("{exe} (not open)"),
        });
        values.push(second.clone());
    }
    SecondSourceView {
        index: found.unwrap_or(values.len() - 1),
        missing: found.is_none(),
        labels,
        values,
    }
}

/// The switch between the game and the second source, as a button shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct SwitchView {
    /// "Show display or window", "Back to game", "Cancel switch"; empty when the game has closed and only
    /// the note is left to show.
    pub action: &'static str,
    /// What is captured instead of the game, or being waited for; empty while the game is shown.
    pub note: String,
    /// What the button sends in `ControlCommand::SwitchSource`.
    pub second: bool,
}

/// `None` while there is nothing to switch.
pub fn switch_view(status: &EngineStatus) -> Option<SwitchView> {
    if !status.capturing {
        return None;
    }
    if !status.can_switch_source {
        return status.second_source.as_ref().map(|name| SwitchView {
            action: "",
            note: format!("Capturing {name}; the game has closed"),
            second: true,
        });
    }
    let (action, note, second) = match (&status.second_source, status.switching_source) {
        (None, false) => ("Show display or window", String::new(), true),
        (Some(name), false) => (
            "Back to game",
            format!("Capturing {name}, not the game"),
            false,
        ),
        // Asking for what is still shown cancels the change.
        (None, true) => (
            "Cancel switch",
            "Waiting for the other source".into(),
            false,
        ),
        (Some(name), true) => (
            "Cancel switch",
            format!("Capturing {name} until the game shows a picture"),
            true,
        ),
    };
    Some(SwitchView {
        action,
        note,
        second,
    })
}

/// Entries of the selector for the sidebar's monitor.
#[derive(Debug, Clone, PartialEq)]
pub struct SidebarMonitorView {
    pub labels: Vec<String>,
    /// The setting behind each label.
    pub values: Vec<SidebarMonitor>,
    pub index: usize,
}

pub fn sidebar_monitor_view(
    configured: &SidebarMonitor,
    monitors: &[MonitorInfo],
) -> SidebarMonitorView {
    let mut labels: Vec<String> = ["Focused window", "Mouse pointer", "Main display"]
        .map(str::to_owned)
        .into();
    let mut values = vec![
        SidebarMonitor::Focused,
        SidebarMonitor::Mouse,
        SidebarMonitor::Primary,
    ];
    for monitor in monitors {
        labels.push(monitor_label(monitor));
        values.push(SidebarMonitor::Display {
            name: monitor.name.clone(),
        });
    }
    let index = values
        .iter()
        .position(|value| value == configured)
        .unwrap_or_else(|| {
            labels.push("Chosen display (not connected)".into());
            values.push(configured.clone());
            values.len() - 1
        });
    SidebarMonitorView {
        labels,
        values,
        index,
    }
}

fn monitor_label(monitor: &MonitorInfo) -> String {
    format!(
        "Display {}: {}x{}{}",
        monitor.index + 1,
        monitor.width,
        monitor.height,
        if monitor.primary { " (primary)" } else { "" }
    )
}

/// Entries of a device selector. The first is always the Windows default.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceView {
    pub labels: Vec<String>,
    /// The setting behind each label.
    pub values: Vec<Option<String>>,
    pub index: usize,
}

/// The system source can also be an input: virtual mixers such as Wave Link appear as one.
pub fn device_view(
    configured: Option<&str>,
    devices: &[AudioDeviceInfo],
    microphone: bool,
) -> DeviceView {
    let default = devices
        .iter()
        .find(|device| device.default && device.input == microphone);
    let mut labels = vec![match default {
        Some(device) => format!("Windows default ({})", device.name),
        None => "Windows default".into(),
    }];
    let mut values = vec![None];
    for input in [false, true] {
        if microphone && !input {
            continue;
        }
        for device in devices.iter().filter(|device| device.input == input) {
            // Devices are chosen by name, so a second one with the same name cannot be picked.
            if values.iter().flatten().any(|name| *name == device.name) {
                continue;
            }
            labels.push(if input && !microphone {
                format!("{} (input)", device.name)
            } else {
                device.name.clone()
            });
            values.push(Some(device.name.clone()));
        }
    }
    let index = configured
        .filter(|name| !name.is_empty())
        .map_or(0, |name| {
            // Same rule as the engine: the exact name first, then part of one.
            let wanted = name.to_lowercase();
            let matches = |exact: bool| {
                values.iter().position(|value| {
                    value.as_ref().is_some_and(|value| {
                        let value = value.to_lowercase();
                        if exact {
                            value == wanted
                        } else {
                            value.contains(&wanted)
                        }
                    })
                })
            };
            matches(true).or_else(|| matches(false)).unwrap_or_else(|| {
                labels.push(format!("{name} (not connected)"));
                values.push(Some(name.to_owned()));
                values.len() - 1
            })
        });
    DeviceView {
        labels,
        values,
        index,
    }
}

/// 0 always on, 1 push-to-talk, 2 off.
pub fn microphone_mode(audio: &AudioProfile) -> i32 {
    match audio.microphone_mode {
        _ if !audio.microphone => 2,
        MicrophoneMode::Always => 0,
        MicrophoneMode::PushToTalk => 1,
    }
}

pub fn set_microphone_mode(audio: &mut AudioProfile, mode: i32) {
    audio.microphone = mode != 2;
    match mode {
        0 => audio.microphone_mode = MicrophoneMode::Always,
        1 => audio.microphone_mode = MicrophoneMode::PushToTalk,
        // Off keeps the mode for the next time.
        _ => {}
    }
}

pub fn set_mixed_tracks(audio: &mut AudioProfile, mixed: bool) {
    audio.tracks = if mixed {
        AudioTracks::Mixed
    } else {
        AudioTracks::Separate
    };
}

pub fn fetch_audio_devices() -> Result<Vec<AudioDeviceInfo>, String> {
    let response = request(&ControlRequest::new(422, ControlCommand::ListAudioDevices))?;
    response
        .audio_devices
        .ok_or_else(|| response.error.unwrap_or_else(|| "no device list".into()))
}

/// Bar length (0 to 1) over the top 60 dB and a label, e.g. "-12 dB".
fn level_view(peak: f32) -> (f32, String) {
    let db = 20.0 * peak.max(1e-6).log10();
    if db < -60.0 {
        return (0.0, "silent".into());
    }
    ((db / 60.0 + 1.0).min(1.0), format!("{db:.0} dB"))
}

/// Bar and label of one source in a level event; `None` = no level is known.
pub fn source_level(levels: Option<&[MeterLevel]>, source: &str, enabled: bool) -> (f32, String) {
    match levels {
        Some(levels) if enabled => levels
            .iter()
            .find(|level| level.source == source)
            .map_or((0.0, "unavailable".into()), |level| level_view(level.peak)),
        _ => (0.0, String::new()),
    }
}

/// Follows audio levels while a view shows them. Dropping or stopping it ends the subscription, and
/// with that the engine's work.
#[derive(Default)]
pub struct MeterFeed(Option<Arc<AtomicBool>>);

impl MeterFeed {
    /// `deliver` runs on a background thread; `None` = the engine is gone. It returns false to end.
    pub fn start(&mut self, deliver: impl Fn(Option<Vec<MeterLevel>>) -> bool + Send + 'static) {
        if self.0.is_some() {
            return;
        }
        let active = Arc::new(AtomicBool::new(true));
        self.0 = Some(active.clone());
        std::thread::spawn(move || {
            while active.load(Ordering::Relaxed) {
                for event in subscribe_meters(15) {
                    let Ok(event) = event else { break };
                    if !active.load(Ordering::Relaxed) {
                        return;
                    }
                    if let EngineEvent::Meters { levels } = event.event
                        && !deliver(Some(levels))
                    {
                        return;
                    }
                }
                if !active.load(Ordering::Relaxed) || !deliver(None) {
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
    }

    pub fn stop(&mut self) {
        if let Some(active) = self.0.take() {
            active.store(false, Ordering::Relaxed);
        }
    }
}

impl Drop for MeterFeed {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn fetch_config() -> Result<EngineConfig, String> {
    let response = request(&ControlRequest::new(420, ControlCommand::GetConfig))?;
    if !response.ok {
        return Err(response.error.unwrap_or_else(|| "GetConfig failed".into()));
    }
    response
        .config
        .ok_or_else(|| "engine returned no config".into())
}

/// Applies one edit to the engine's current settings. Returns the stored settings and the ones that
/// wait for an engine restart. Never synthesises missing values: each edit starts from a fresh copy.
pub fn edit_config(
    change: impl FnOnce(&mut EngineConfig) -> Result<(), String>,
) -> Result<(EngineConfig, Vec<String>), String> {
    let mut config = fetch_config()?;
    change(&mut config)?;
    config.validate()?;
    let response = request(&ControlRequest::new(
        421,
        ControlCommand::SetConfig {
            config: Box::new(config.clone()),
        },
    ))?;
    if !response.ok {
        return Err(response.error.unwrap_or_else(|| "SetConfig failed".into()));
    }
    Ok((response.config.unwrap_or(config), response.restart_required))
}

/// What to tell the user after an edit was stored.
pub fn saved_note(restart: &[String], next_arm: bool) -> String {
    match (restart.is_empty(), next_arm) {
        (true, true) => "Saved. Applies next time capture is armed.".into(),
        (true, false) => "Saved. Changes apply immediately.".into(),
        (false, _) => {
            let mut note = format!("Saved. Applies after restart: {}.", restart.join(", "));
            if next_arm {
                note.push_str(" Other changes apply next time capture is armed.");
            }
            note
        }
    }
}

pub fn update_video(
    config: &mut EngineConfig,
    bitrate: &str,
    seconds: &str,
    memory_mib: &str,
) -> Result<(), String> {
    let number = |value: &str, name: &str| {
        value
            .trim()
            .parse::<u64>()
            .map_err(|_| format!("{name} must be a whole number"))
    };
    let bitrate = number(bitrate, "Bitrate")?;
    let seconds = number(seconds, "Replay length")?;
    let memory_mib = number(memory_mib, "Replay memory")?;
    config.bitrate_mbps = u32::try_from(bitrate).map_err(|_| "Bitrate is too large".to_owned())?;
    config.replay.duration_seconds =
        u32::try_from(seconds).map_err(|_| "Replay length is too large".to_owned())?;
    config.replay.memory_bytes = memory_mib
        .checked_mul(1024 * 1024)
        .ok_or_else(|| "Replay memory is too large".to_owned())?;
    config.validate()
}

/// The choices of a game profile a selector shows; 0 is always "as in the general settings".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProfileField {
    /// 1 on, 2 off
    AutoCapture,
    /// 1 the window through Windows, 2 the whole display
    Capture,
    /// 1 on, 2 off
    SystemAudio,
    /// 1 always, 2 push-to-talk, 3 off
    Microphone,
    /// 1 separate, 2 mixed
    AudioTracks,
}

impl ProfileField {
    pub const ALL: [Self; 5] = [
        Self::AutoCapture,
        Self::Capture,
        Self::SystemAudio,
        Self::Microphone,
        Self::AudioTracks,
    ];
}

pub fn profile_choice(profile: &GameProfile, field: ProfileField) -> i32 {
    let on_off = |value: Option<bool>| value.map_or(0, |on| if on { 1 } else { 2 });
    match field {
        ProfileField::AutoCapture => on_off(profile.auto_capture),
        ProfileField::SystemAudio => on_off(profile.system_audio),
        ProfileField::Capture => match profile.capture {
            None => 0,
            Some(GameCapture::Wgc) => 1,
            Some(GameCapture::Display) => 2,
        },
        ProfileField::Microphone => match (profile.microphone, profile.microphone_mode) {
            (Some(false), _) => 3,
            (_, Some(MicrophoneMode::PushToTalk)) => 2,
            (Some(true), _) | (_, Some(MicrophoneMode::Always)) => 1,
            (None, None) => 0,
        },
        ProfileField::AudioTracks => match profile.audio_tracks {
            None => 0,
            Some(AudioTracks::Separate) => 1,
            Some(AudioTracks::Mixed) => 2,
        },
    }
}

pub fn set_profile_choice(profile: &mut GameProfile, field: ProfileField, choice: i32) {
    let on_off = match choice {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    };
    match field {
        ProfileField::AutoCapture => profile.auto_capture = on_off,
        ProfileField::SystemAudio => profile.system_audio = on_off,
        ProfileField::Capture => {
            profile.capture = match choice {
                1 => Some(GameCapture::Wgc),
                2 => Some(GameCapture::Display),
                _ => None,
            }
        }
        ProfileField::Microphone => {
            (profile.microphone, profile.microphone_mode) = match choice {
                1 => (Some(true), Some(MicrophoneMode::Always)),
                2 => (Some(true), Some(MicrophoneMode::PushToTalk)),
                3 => (Some(false), None),
                _ => (None, None),
            }
        }
        ProfileField::AudioTracks => {
            profile.audio_tracks = match choice {
                1 => Some(AudioTracks::Separate),
                2 => Some(AudioTracks::Mixed),
                _ => None,
            }
        }
    }
}

/// Settings of the performance monitor that are a number for the UIs, in the order of `ALL`: the place of
/// a choice in the list of its type, or the value itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MonitorSetting {
    View,
    Detail,
    Position,
    TextSize,
    Contrast,
    Background,
    IndicatorPosition,
}

impl MonitorSetting {
    pub const ALL: [Self; 7] = [
        Self::View,
        Self::Detail,
        Self::Position,
        Self::TextSize,
        Self::Contrast,
        Self::Background,
        Self::IndicatorPosition,
    ];

    /// A slider sets it, so many values can follow each other.
    pub fn slides(self) -> bool {
        matches!(self, Self::TextSize | Self::Contrast | Self::Background)
    }

    /// The least and the greatest value.
    pub fn range(self) -> (i32, i32) {
        let ends =
            |range: std::ops::RangeInclusive<u32>| (*range.start() as i32, *range.end() as i32);
        match self {
            Self::View => (0, MonitorView::ALL.len() as i32 - 1),
            Self::Detail => (0, MonitorDetail::ALL.len() as i32 - 1),
            Self::Position | Self::IndicatorPosition => (0, ScreenPosition::ALL.len() as i32 - 1),
            Self::TextSize => ends(MONITOR_TEXT_SIZE),
            Self::Contrast => ends(MONITOR_CONTRAST),
            Self::Background => ends(MONITOR_BACKGROUND),
        }
    }

    pub fn get(self, config: &EngineConfig) -> i32 {
        fn place<T: PartialEq>(all: &[T], value: T) -> i32 {
            all.iter().position(|one| *one == value).unwrap_or(0) as i32
        }
        let monitor = &config.monitor;
        match self {
            Self::View => place(&MonitorView::ALL, monitor.view),
            Self::Detail => place(&MonitorDetail::ALL, monitor.detail),
            Self::Position => place(&ScreenPosition::ALL, monitor.position),
            Self::TextSize => monitor.text_size as i32,
            Self::Contrast => monitor.contrast as i32,
            Self::Background => monitor.background as i32,
            Self::IndicatorPosition => {
                place(&ScreenPosition::ALL, config.status_indicators.position)
            }
        }
    }

    /// A value outside the range becomes the nearest one in it.
    pub fn set(self, config: &mut EngineConfig, value: i32) {
        let (least, most) = self.range();
        let value = value.clamp(least, most);
        let place = value as usize;
        let monitor = &mut config.monitor;
        match self {
            Self::View => monitor.view = MonitorView::ALL[place],
            Self::Detail => monitor.detail = MonitorDetail::ALL[place],
            Self::Position => monitor.position = ScreenPosition::ALL[place],
            Self::TextSize => monitor.text_size = value as u32,
            Self::Contrast => monitor.contrast = value as u32,
            Self::Background => monitor.background = value as u32,
            Self::IndicatorPosition => {
                config.status_indicators.position = ScreenPosition::ALL[place];
            }
        }
    }
}

/// Keeps the view of the performance monitor in a UI's copy of the settings: the shortcut changes it in the
/// engine, and only the status tells.
#[derive(Debug, Default)]
pub struct MonitorViewFollower {
    told: Option<MonitorView>,
    /// What `told` was when it was last compared with the settings.
    followed: Option<MonitorView>,
}

impl MonitorViewFollower {
    /// `EngineStatus::monitor_view`, or `None` without an engine.
    pub fn tell(&mut self, view: Option<MonitorView>) {
        self.told = view;
        if view.is_none() {
            self.followed = None;
        }
    }

    /// Returns whether `config` had another view. Only a view that is news counts: after an own change the
    /// status can still have the one from before. Not to be called while settings are read or stored, whose
    /// answer would replace `config`, but after that.
    pub fn follow(&mut self, config: &mut EngineConfig) -> bool {
        let Some(view) = self.told else { return false };
        let news = self.followed.replace(view) != Some(view);
        news && std::mem::replace(&mut config.monitor.view, view) != view
    }
}

/// Mbps of the quality presets Performance, Balanced and High.
pub const QUALITY_PRESETS: [u32; 3] = [20, 30, 50];

/// Order of the choices of Format.
pub const VIDEO_CODECS: [VideoCodec; 3] = [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1];

/// Says what the running capture records, where that is not the chosen format.
pub fn format_warning(
    chosen: VideoCodec,
    hdr_chosen: bool,
    running: Option<(VideoCodec, bool)>,
) -> String {
    let Some((running, hdr)) = running else {
        return String::new();
    };
    // H.264 has no HDR, so the engine takes HEVC for it. Without HDR now, the next capture may be of
    // another game that has it.
    let next = match chosen {
        VideoCodec::H264 if hdr && hdr_chosen => VideoCodec::Hevc,
        other => other,
    };
    let leaves_hdr = hdr && !hdr_chosen;
    if next == running && !leaves_hdr {
        return String::new();
    }
    // The engine falls back to H.264, in HDR to HEVC, on a card that cannot encode the chosen format.
    let fallback = if hdr {
        VideoCodec::Hevc
    } else {
        VideoCodec::H264
    };
    let unless = if running == fallback && next != running && !leaves_hdr {
        ", if the graphics card can record it"
    } else {
        ""
    };
    format!(
        "This capture records {}{}. {} applies to the next one{unless}.",
        running.label(),
        if hdr { " in HDR" } else { "" },
        next.label()
    )
}

/// "2 min 5 s"
pub fn length_label(seconds: u32) -> String {
    match (seconds / 60, seconds % 60) {
        (0, seconds) => format!("{seconds} s"),
        (1, 0) => "60 s".into(),
        (minutes, 0) => format!("{minutes} min"),
        (minutes, seconds) => format!("{minutes} min {seconds} s"),
    }
}

pub fn memory_label(mebibytes: u32) -> String {
    if mebibytes.is_multiple_of(1024) {
        format!("{} GB", mebibytes / 1024)
    } else {
        format!("{mebibytes} MB")
    }
}

pub fn mebibytes(bytes: u64) -> u32 {
    u32::try_from(bytes >> 20).unwrap_or(u32::MAX)
}

/// What a game does differently, in a line.
pub fn profile_summary(profile: &GameProfile) -> String {
    let choice = |field, names: &[&'static str]| {
        let choice = profile_choice(profile, field);
        (choice > 0).then(|| names[choice as usize - 1].to_owned())
    };
    let parts = [
        choice(
            ProfileField::AutoCapture,
            &["automatic replay on", "automatic replay off"],
        ),
        choice(ProfileField::Capture, &["Windows capture", "whole display"]),
        profile.bitrate_mbps.map(|mbps| format!("{mbps} Mbps")),
        profile
            .replay_seconds
            .map(|seconds| format!("replay {}", length_label(seconds))),
        profile
            .replay_memory_bytes
            .map(|bytes| format!("limit {}", memory_label(mebibytes(bytes)))),
        choice(
            ProfileField::SystemAudio,
            &["system sound on", "system sound off"],
        ),
        choice(
            ProfileField::Microphone,
            &[
                "microphone always on",
                "microphone push to talk",
                "microphone off",
            ],
        ),
        choice(
            ProfileField::AudioTracks,
            &["separate tracks", "one mixed track"],
        ),
        profile
            .hook_despite_anti_cheat
            .then(|| "game hook despite anti-cheat".into()),
    ];
    let parts: Vec<String> = parts.into_iter().flatten().collect();
    if parts.is_empty() {
        "same as everywhere".into()
    } else {
        parts.join(", ")
    }
}

/// Says that the captured program has settings of its own, which the general ones do not change.
/// Empty when nothing is captured or it has none.
pub fn overrides_note(config: &EngineConfig, status: &EngineStatus) -> String {
    let program = status.executable.as_deref().filter(|_| status.capturing);
    let Some(profile) = program.and_then(|program| config.game_profile(program)) else {
        return String::new();
    };
    // Whether it is captured by itself no longer matters.
    let mut profile = profile.clone();
    profile.auto_capture = None;
    // Without the general permission it does nothing.
    profile.hook_despite_anti_cheat &= config.allow_hook_with_anti_cheat;
    let own = GameProfile {
        exe: profile.exe.clone(),
        ..Default::default()
    };
    if profile == own {
        return String::new();
    }
    let name = profile.exe.trim();
    let name = name.strip_suffix(".exe").unwrap_or(name);
    format!(
        "{name} has its own settings: {}. Change them in the Latch app under Games.",
        profile_summary(&profile)
    )
}

/// Delete or Backspace, which leave a shortcut that may be empty without keys.
pub fn clears_hotkey(text: &str) -> bool {
    matches!(text, "\u{8}" | "\u{7f}")
}

/// A key press as a shortcut string; `None` while only modifiers are held. `held` = push-to-talk, which
/// may be a bare key.
pub fn captured_hotkey(
    text: &str,
    control: bool,
    alt: bool,
    shift: bool,
    meta: bool,
    held: bool,
) -> Result<Option<String>, String> {
    let mut chars = text.chars();
    let Some(character) = chars.next() else {
        return Ok(None);
    };
    if chars.next().is_some() {
        return Ok(None);
    }
    let code = character as u32;
    let key = if character.is_ascii_alphanumeric() {
        character.to_ascii_uppercase().to_string()
    } else if (0xf704..=0xf71b).contains(&code) {
        format!("F{}", code - 0xf704 + 1)
    } else {
        // Modifier presses on their own are not a complete shortcut.
        return Ok(None);
    };
    let mut combo = String::new();
    for (pressed, name) in [
        (control, "Ctrl"),
        (alt, "Alt"),
        (shift, "Shift"),
        (meta, "Win"),
    ] {
        if pressed {
            combo.push_str(name);
            combo.push('+');
        }
    }
    combo.push_str(&key);
    let checked = if held {
        parse_held_key(&combo)
    } else {
        parse_hotkey(&combo)
    };
    checked.map(|_| Some(combo))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sidebar_monitor_lists_the_rules_then_the_displays() {
        let monitor = |index: u32| MonitorInfo {
            index,
            name: format!(r"\\.\DISPLAY{}", index + 1),
            width: 1920,
            height: 1080,
            primary: index == 0,
        };
        let monitors = [monitor(0), monitor(1)];
        let view = sidebar_monitor_view(&SidebarMonitor::default(), &monitors);
        assert_eq!((view.index, view.labels.len()), (2, 5));
        for (index, value) in view.values.iter().enumerate() {
            let json = serde_json::to_string(value).unwrap();
            assert_eq!(
                serde_json::from_str::<SidebarMonitor>(&json).unwrap(),
                *value
            );
            assert_eq!(sidebar_monitor_view(value, &monitors).index, index);
        }
        // Unplugged: still shown, and kept when picked again.
        let gone = view.values[4].clone();
        let view = sidebar_monitor_view(&gone, &monitors[..1]);
        assert_eq!((view.index, &view.values[view.index]), (4, &gone));
        assert_eq!(view.labels[4], "Chosen display (not connected)");
    }

    #[test]
    fn captured_hotkeys_use_shared_validation_and_escape_incomplete_keys() {
        assert_eq!(
            captured_hotkey("s", true, true, false, false, false),
            Ok(Some("Ctrl+Alt+S".into()))
        );
        assert_eq!(
            captured_hotkey("\u{f710}", true, false, true, false, false),
            Ok(Some("Ctrl+Shift+F13".into()))
        );
        assert!(captured_hotkey("s", false, false, false, false, false).is_err());
        assert_eq!(
            captured_hotkey("\u{0010}", true, false, false, false, false),
            Ok(None)
        );
        assert_eq!(
            captured_hotkey("v", false, false, false, false, true),
            Ok(Some("V".into()))
        );
    }

    #[test]
    fn video_edits_validate_numbers_and_preserve_unrelated_config() {
        let mut config = EngineConfig::default();
        config.output_directory = "keep".into();
        update_video(&mut config, "35", "90", "512").unwrap();
        assert_eq!(config.bitrate_mbps, 35);
        assert_eq!(config.replay.duration_seconds, 90);
        assert_eq!(config.replay.memory_bytes, 512 * 1024 * 1024);
        assert_eq!(config.output_directory, "keep");
        assert!(update_video(&mut config, "0", "90", "512").is_err());
        assert!(update_video(&mut config, "35", "90", "1").is_err());
    }

    #[test]
    fn profile_choices_round_trip_and_default_clears_the_override() {
        let mut profile = GameProfile::default();
        for (field, choices) in ProfileField::ALL.into_iter().zip([3, 3, 3, 4, 3]) {
            for choice in (0..choices).rev() {
                set_profile_choice(&mut profile, field, choice);
                assert_eq!(profile_choice(&profile, field), choice, "{field:?}");
            }
        }
        assert_eq!(profile, GameProfile::default());
    }

    #[test]
    fn another_format_than_the_running_one_is_told() {
        use VideoCodec::{Av1, H264, Hevc};
        for (chosen, hdr, running) in [
            (Hevc, false, None),
            (Av1, true, Some((Av1, true))),
            (H264, true, Some((Hevc, true))),
            (H264, true, Some((H264, false))),
        ] {
            assert_eq!(format_warning(chosen, hdr, running), "");
        }
        for (chosen, hdr, running, text) in [
            (
                H264,
                false,
                (Hevc, false),
                "This capture records HEVC. H.264 applies to the next one.",
            ),
            (
                Av1,
                false,
                (H264, false),
                "This capture records H.264. AV1 applies to the next one, if the graphics card can record it.",
            ),
            (
                Av1,
                true,
                (Hevc, true),
                "This capture records HEVC in HDR. AV1 applies to the next one, if the graphics card can record it.",
            ),
            (
                H264,
                true,
                (Av1, true),
                "This capture records AV1 in HDR. HEVC applies to the next one.",
            ),
            (
                H264,
                false,
                (Hevc, true),
                "This capture records HEVC in HDR. H.264 applies to the next one.",
            ),
        ] {
            assert_eq!(format_warning(chosen, hdr, Some(running)), text);
        }
    }

    #[test]
    fn a_captured_program_with_its_own_settings_is_named() {
        let mut config = EngineConfig {
            game_profiles: vec![GameProfile {
                exe: "Valheim.exe".into(),
                auto_capture: Some(true),
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut status = EngineStatus {
            capturing: true,
            executable: Some("valheim".into()),
            ..Default::default()
        };
        assert_eq!(overrides_note(&config, &status), "");
        config.game_profiles[0].bitrate_mbps = Some(50);
        assert_eq!(
            overrides_note(&config, &status),
            "Valheim has its own settings: 50 Mbps. Change them in the Latch app under Games."
        );
        status.capturing = false;
        assert_eq!(overrides_note(&config, &status), "");
    }

    #[test]
    fn a_profile_with_only_the_hook_permission_is_not_empty() {
        let mut config = EngineConfig {
            allow_hook_with_anti_cheat: true,
            game_profiles: vec![GameProfile {
                exe: "ironvale.exe".into(),
                hook_despite_anti_cheat: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let status = EngineStatus {
            capturing: true,
            executable: Some("ironvale".into()),
            ..Default::default()
        };
        let note = overrides_note(&config, &status);
        assert!(note.contains(": game hook despite anti-cheat."), "{note}");
        config.allow_hook_with_anti_cheat = false;
        assert_eq!(overrides_note(&config, &status), "");
    }

    #[test]
    fn the_view_follows_the_shortcut_but_not_a_late_status() {
        let mut config = EngineConfig::default();
        let mut follower = MonitorViewFollower::default();
        // An older engine tells nothing.
        config.monitor.view = MonitorView::Bar;
        follower.tell(None);
        assert!(!follower.follow(&mut config));
        assert_eq!(config.monitor.view, MonitorView::Bar);
        follower.tell(Some(MonitorView::Off));
        assert!(follower.follow(&mut config));
        assert_eq!(config.monitor.view, MonitorView::Off);
        // An own change is stored before the first status that has it.
        config.monitor.view = MonitorView::Panel;
        follower.tell(Some(MonitorView::Off));
        assert!(!follower.follow(&mut config));
        assert_eq!(config.monitor.view, MonitorView::Panel);
        follower.tell(Some(MonitorView::Panel));
        assert!(!follower.follow(&mut config));
        // Back with the shortcut, also when two views were told before it could be followed.
        follower.tell(Some(MonitorView::Off));
        assert!(follower.follow(&mut config));
        follower.tell(Some(MonitorView::Bar));
        follower.tell(Some(MonitorView::Panel));
        assert!(follower.follow(&mut config));
        assert_eq!(config.monitor.view, MonitorView::Panel);
        // After a new connection the first status counts again.
        config.monitor.view = MonitorView::Off;
        follower.tell(None);
        follower.tell(Some(MonitorView::Panel));
        assert!(follower.follow(&mut config));
    }

    #[test]
    fn numbers_of_the_monitor_round_trip_and_stay_in_their_range() {
        let mut config = EngineConfig::default();
        for setting in MonitorSetting::ALL {
            let (least, most) = setting.range();
            for (value, stored) in [
                (least, least),
                (most, most),
                (least - 1, least),
                (999, most),
            ] {
                setting.set(&mut config, value);
                assert_eq!(setting.get(&config), stored, "{setting:?}");
                assert!(config.validate().is_ok(), "{setting:?}");
            }
        }
        let monitor = &config.monitor;
        assert_eq!(monitor.view, MonitorView::Panel);
        assert_eq!(monitor.detail, MonitorDetail::Full);
        assert_eq!(monitor.position, ScreenPosition::BottomRight);
        assert_eq!(monitor.text_size, *MONITOR_TEXT_SIZE.end());
    }

    #[test]
    fn device_choices_cover_defaults_mixers_partial_and_missing_names() {
        let device = |name: &str, input, default| AudioDeviceInfo {
            name: name.into(),
            input,
            default,
        };
        let devices = [
            device("Speakers", false, true),
            device("Rec Mix (Virtual)", true, false),
            device("Mic", true, true),
            device("Mic", true, false),
        ];
        let system = device_view(Some("rec mix"), &devices, false);
        assert_eq!(
            system.labels,
            [
                "Windows default (Speakers)",
                "Speakers",
                "Rec Mix (Virtual) (input)",
                "Mic (input)"
            ]
        );
        assert_eq!(
            system.values[system.index].as_deref(),
            Some("Rec Mix (Virtual)")
        );
        let microphone = device_view(None, &devices, true);
        assert_eq!(microphone.index, 0);
        assert_eq!(microphone.values.len(), 3);
        let missing = device_view(Some("Headset"), &devices, true);
        assert_eq!(missing.labels[missing.index], "Headset (not connected)");
        assert_eq!(missing.values[missing.index].as_deref(), Some("Headset"));
    }

    #[test]
    fn levels_use_a_decibel_scale() {
        assert_eq!(level_view(0.0), (0.0, "silent".into()));
        assert_eq!(level_view(1.0), (1.0, "0 dB".into()));
        let (bar, label) = level_view(0.1);
        assert!((bar - 2.0 / 3.0).abs() < 0.001);
        assert_eq!(label, "-20 dB");
    }

    #[test]
    fn missing_targets_stay_selectable_and_warn() {
        let sources = CaptureSources::default();
        let window = target_view(
            &CaptureTarget::Window {
                exe: "game.exe".into(),
            },
            &sources,
        );
        assert_eq!((window.mode, window.index, window.warn), (1, 0, true));
        assert_eq!(window.labels, ["game (not open)"]);
        assert!(!target_view(&CaptureTarget::AnyGame, &sources).warn);
    }

    #[test]
    fn a_missing_second_source_stays_selected() {
        let sources = CaptureSources::default();
        assert_eq!(
            second_source_view(&SecondSource::GameDisplay, &sources).index,
            0
        );
        let window = SecondSource::Window {
            exe: "firefox.exe".into(),
        };
        let view = second_source_view(&window, &sources);
        assert!(view.missing);
        assert_eq!(view.values[view.index], window);
        let open = CaptureSources {
            windows: vec![crate::WindowInfo {
                exe: "Firefox".into(),
                title: "Guide".into(),
            }],
            ..Default::default()
        };
        let view = second_source_view(&window, &open);
        assert_eq!((view.index, view.missing), (1, false));
    }

    #[test]
    fn the_switch_offers_the_other_source_or_cancels() {
        let mut status = EngineStatus {
            capturing: true,
            ..Default::default()
        };
        assert_eq!(switch_view(&status), None);
        status.can_switch_source = true;
        assert!(switch_view(&status).unwrap().second);
        status.switching_source = true;
        assert!(!switch_view(&status).unwrap().second);
        status.second_source = Some("Display 1".into());
        assert!(switch_view(&status).unwrap().second);
        status.switching_source = false;
        let view = switch_view(&status).unwrap();
        assert!(!view.second && view.note.contains("Display 1"));
        // The game has closed and the display stays: it must still be said.
        status.can_switch_source = false;
        let view = switch_view(&status).unwrap();
        assert!(view.action.is_empty() && view.note.contains("Display 1"));
    }
}
