//! View logic shared by the Slint clients (sidebar, app): capture-target labels, config edits over
//! IPC and shortcut capture. No UI toolkit or Windows API here.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::{
    AudioDeviceInfo, AudioProfile, AudioTracks, CaptureSources, CaptureTarget, ControlCommand,
    ControlRequest, EngineConfig, EngineEvent, GameCapture, GameProfile, MeterLevel,
    MicrophoneMode, MonitorInfo, SidebarMonitor, parse_held_key, parse_hotkey, request,
    subscribe_meters,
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
}
