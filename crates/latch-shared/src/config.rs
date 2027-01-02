//! Engine settings, stored as JSON and shared with future UI clients.

use serde::{Deserialize, Serialize};

use crate::monitor::{MonitorConfig, StatusIndicators};
use crate::profile::{
    Appearance, AudioProfile, ExportAudio, GameProfile, ReplayProfile, VideoCodec, program_key,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Hotkeys {
    pub save_replay: String,
    pub toggle_recording: String,
    pub toggle_replay: String,
    /// Opens/closes the in-game sidebar (only when `overlay_sidebar` is on).
    pub toggle_sidebar: String,
    pub screenshot: String,
    /// Opens the tray popup. Empty = no shortcut, the default: it would take keys from games.
    pub open_popup: String,
    /// Switches a running capture between the game and the second source. Empty = no shortcut, the default.
    pub switch_source: String,
    /// Off, bar, panel of the performance monitor. May be empty.
    pub toggle_monitor: String,
    /// Held to talk when `audio.microphone_mode` is `push_to_talk`. Only watched, never taken from
    /// the game, so it may be a bare key or a mouse button and match the game's own key.
    pub push_to_talk: String,
}

impl Default for Hotkeys {
    fn default() -> Self {
        Self {
            // The keys of ShadowPlay. While the NVIDIA overlay is on it owns them; the engine then says so.
            save_replay: "Alt+F10".into(),
            toggle_recording: "Alt+F9".into(),
            toggle_replay: "Alt+Shift+F10".into(),
            toggle_sidebar: "Alt+Z".into(),
            screenshot: "Alt+F1".into(),
            open_popup: String::new(),
            switch_source: String::new(),
            toggle_monitor: "Alt+R".into(),
            push_to_talk: "V".into(),
        }
    }
}

impl Hotkeys {
    /// Keys that work beside the NVIDIA overlay (which also owns Ctrl+Alt+R).
    pub fn ctrl_alt() -> Self {
        Self {
            save_replay: "Ctrl+Alt+S".into(),
            toggle_recording: "Ctrl+Alt+C".into(),
            toggle_replay: "Ctrl+Alt+B".into(),
            toggle_sidebar: "Ctrl+Alt+Z".into(),
            screenshot: "Ctrl+Alt+X".into(),
            toggle_monitor: "Ctrl+Alt+M".into(),
            ..Self::default()
        }
    }
}

/// What arming capture (hotkey, tray, `StartCapture` without a pid) captures.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum CaptureTarget {
    /// A fullscreen / borderless-fullscreen application: the foreground one, else the first found.
    #[default]
    AnyGame,
    /// The largest window of this executable (`valheim`, `valheim.exe`), wherever focus is.
    Window { exe: String },
    /// Whatever window has focus at the moment of arming.
    Foreground,
    /// A whole monitor, by position in `ListCaptureSources`. shortcut: an index changes when
    /// monitors are rearranged; store the device name if that bites.
    Display { index: u32 },
}

impl CaptureTarget {
    pub fn label(&self) -> String {
        match self {
            Self::AnyGame => "fullscreen game".into(),
            Self::Window { exe } => format!("window: {exe}"),
            Self::Foreground => "foreground window".into(),
            Self::Display { index } => format!("display {}", index + 1),
        }
    }
}

/// What a running capture of a game shows after `SwitchSource`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum SecondSource {
    /// The display the game is on.
    #[default]
    GameDisplay,
    /// Always this display (`MonitorInfo::name`).
    Display { name: String },
    /// The largest window of this executable.
    Window { exe: String },
}

/// Switching a running capture between the game and a second source.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct SourceSwitch {
    pub second: SecondSource,
    /// Back to the game by itself when it comes to the front again.
    pub return_with_game: bool,
    /// Go on with the second source when the game closes, instead of ending the capture.
    pub keep_after_game: bool,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SidebarSide {
    #[default]
    Left,
    Right,
}

/// The monitor the sidebar opens on.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum SidebarMonitor {
    /// The one with the focused window, usually the game.
    Focused,
    /// The one with the mouse pointer.
    Mouse,
    /// The main display of Windows.
    #[default]
    Primary,
    /// Always this one (`MonitorInfo::name`); `Focused` while it is not connected.
    Display { name: String },
}

/// Where on the game's monitor the overlay notification appears.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NotificationPosition {
    TopLeft,
    TopCenter,
    #[default]
    TopRight,
    BottomLeft,
    BottomRight,
}

impl NotificationPosition {
    /// In the order the UIs list them.
    pub const ALL: [Self; 5] = [
        Self::TopLeft,
        Self::TopCenter,
        Self::TopRight,
        Self::BottomLeft,
        Self::BottomRight,
    ];
}

/// What a notification is about, as the user switches it on and off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationGroup {
    Capture,
    CaptureSwitched,
    Replay,
    ReplaySaved,
    Recording,
    Screenshot,
    Problems,
}

impl NotificationGroup {
    /// In the order the UIs list them.
    pub const ALL: [Self; 7] = [
        Self::Capture,
        Self::CaptureSwitched,
        Self::Replay,
        Self::ReplaySaved,
        Self::Recording,
        Self::Screenshot,
        Self::Problems,
    ];
}

/// Which notifications are shown while `notifications` is on.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct NotificationTypes {
    /// Capture started or ended.
    pub capture: bool,
    /// A running capture changed to another source, or between the game hook and Windows' capture.
    pub capture_switched: bool,
    /// Instant replay switched on or off.
    pub replay: bool,
    pub replay_saved: bool,
    /// Recording started or saved.
    pub recording: bool,
    pub screenshot: bool,
    pub problems: bool,
}

impl Default for NotificationTypes {
    fn default() -> Self {
        Self {
            capture: true,
            capture_switched: true,
            replay: true,
            replay_saved: true,
            recording: true,
            screenshot: true,
            problems: true,
        }
    }
}

impl NotificationTypes {
    pub fn shows(mut self, group: NotificationGroup) -> bool {
        *self.switch(group)
    }

    pub fn switch(&mut self, group: NotificationGroup) -> &mut bool {
        match group {
            NotificationGroup::Capture => &mut self.capture,
            NotificationGroup::CaptureSwitched => &mut self.capture_switched,
            NotificationGroup::Replay => &mut self.replay,
            NotificationGroup::ReplaySaved => &mut self.replay_saved,
            NotificationGroup::Recording => &mut self.recording,
            NotificationGroup::Screenshot => &mut self.screenshot,
            NotificationGroup::Problems => &mut self.problems,
        }
    }
}

/// Seconds an overlay notification may stay (`notification_seconds`).
pub const NOTIFICATION_SECONDS: std::ops::RangeInclusive<u32> = 1..=15;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct EngineConfig {
    /// Empty = the Windows Videos folder, subfolder `Latch`.
    pub output_directory: String,
    /// Whether the start-recording hotkey also writes the replay buffer before the press.
    pub recording_includes_replay: bool,
    /// Master switch for on-screen notifications (saves, recordings, errors); `false` shows none.
    pub notifications: bool,
    /// Where they appear: own overlay instead of the tray balloon. On by default since the
    /// 2026-12-22 benchmark showed no measurable cost; `false` falls back to balloons.
    pub overlay_notifications: bool,
    pub notification_types: NotificationTypes,
    /// Of the overlay; Windows places and times the tray balloon itself. The same for the seconds.
    pub notification_position: NotificationPosition,
    pub notification_seconds: u32,
    /// In-game sidebar on its hotkey. shortcut: off until benchmarked against a game.
    pub overlay_sidebar: bool,
    /// Edge of the game's monitor the sidebar opens at.
    pub sidebar_side: SidebarSide,
    pub sidebar_monitor: SidebarMonitor,
    pub monitor: MonitorConfig,
    pub status_indicators: StatusIndicators,
    /// At the user's own risk: lets `GameProfile::hook_despite_anti_cheat` work. Alone it changes nothing.
    pub allow_hook_with_anti_cheat: bool,
    /// Opt in to Latch's per-user implicit Vulkan layer; off avoids loading it into Vulkan apps.
    pub vulkan_layer: bool,
    /// Arm by itself when a game comes to the front: a fullscreen one, or with a `Window` target
    /// that program at any size.
    pub auto_capture: bool,
    /// Executables `auto_capture` leaves alone.
    pub auto_capture_ignore: Vec<String>,
    /// Total size of recordings to keep, in GB; after a save the oldest are deleted. 0 = no limit.
    pub storage_limit_gb: u32,
    pub bitrate_mbps: u32,
    /// Recordings are H.264 all the same if the graphics card cannot encode this.
    pub video_codec: VideoCodec,
    /// Record HDR pictures as HDR10 files (10 bits, HEVC if `video_codec` is H.264) instead of SDR. SDR all
    /// the same if the graphics card cannot encode that.
    pub hdr_recording: bool,
    pub capture_target: CaptureTarget,
    pub source_switch: SourceSwitch,
    pub replay: ReplayProfile,
    pub audio: AudioProfile,
    /// Used by the app only.
    pub export_audio: ExportAudio,
    /// Used by the app, the sidebar and the popup only.
    pub appearance: Appearance,
    /// The app starts the engine when it opens and none runs. Used by the app only.
    pub start_engine_with_app: bool,
    /// The app looks for a newer release on GitHub when it opens. Used by the app only.
    pub check_for_updates: bool,
    pub hotkeys: Hotkeys,
    /// Per-program overrides, applied when that program is armed (`for_game`).
    pub game_profiles: Vec<GameProfile>,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            output_directory: String::new(),
            recording_includes_replay: false,
            notifications: true,
            overlay_notifications: true,
            notification_types: NotificationTypes::default(),
            notification_position: NotificationPosition::default(),
            notification_seconds: 3,
            overlay_sidebar: false,
            sidebar_side: SidebarSide::default(),
            sidebar_monitor: SidebarMonitor::default(),
            monitor: MonitorConfig::default(),
            status_indicators: StatusIndicators::default(),
            allow_hook_with_anti_cheat: false,
            vulkan_layer: false,
            auto_capture: true,
            auto_capture_ignore: Vec::new(),
            storage_limit_gb: 0,
            bitrate_mbps: 30,
            video_codec: VideoCodec::default(),
            hdr_recording: false,
            capture_target: CaptureTarget::default(),
            source_switch: SourceSwitch::default(),
            replay: ReplayProfile::default(),
            audio: AudioProfile::default(),
            export_audio: ExportAudio::default(),
            appearance: Appearance::default(),
            start_engine_with_app: true,
            check_for_updates: true,
            hotkeys: Hotkeys::default(),
            game_profiles: Vec::new(),
        }
    }
}

/// Settings, log and other per-user state live here.
pub fn data_directory() -> std::path::PathBuf {
    std::env::var_os("APPDATA")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Latch")
}

/// The settings a UI needs before an engine answers. Everything else, and every change, goes
/// through the engine.
#[derive(Deserialize)]
#[serde(default)]
pub struct StoredConfig {
    pub appearance: Appearance,
    pub start_engine_with_app: bool,
    pub check_for_updates: bool,
    pub sidebar_side: SidebarSide,
}

impl Default for StoredConfig {
    fn default() -> Self {
        let config = EngineConfig::default();
        Self {
            appearance: config.appearance,
            start_engine_with_app: config.start_engine_with_app,
            check_for_updates: config.check_for_updates,
            sidebar_side: config.sidebar_side,
        }
    }
}

pub fn stored_config() -> StoredConfig {
    std::fs::read(data_directory().join("config.json"))
        .map(|text| stored_in(&text))
        .unwrap_or_default()
}

fn stored_in(config: &[u8]) -> StoredConfig {
    serde_json::from_slice(config).unwrap_or_default()
}

impl EngineConfig {
    pub fn game_profile(&self, executable: &str) -> Option<&GameProfile> {
        let key = program_key(executable);
        self.game_profiles
            .iter()
            .find(|profile| program_key(&profile.exe) == key)
    }

    /// The settings `executable` is captured with: these, with its profile's overrides applied.
    pub fn for_game(&self, executable: &str) -> Self {
        let mut config = self.clone();
        if let Some(profile) = self.game_profile(executable) {
            fn apply<T: Copy>(setting: &mut T, value: Option<T>) {
                if let Some(value) = value {
                    *setting = value;
                }
            }
            apply(&mut config.bitrate_mbps, profile.bitrate_mbps);
            apply(&mut config.replay.duration_seconds, profile.replay_seconds);
            apply(&mut config.replay.memory_bytes, profile.replay_memory_bytes);
            apply(&mut config.audio.system, profile.system_audio);
            apply(&mut config.audio.microphone, profile.microphone);
            apply(&mut config.audio.microphone_mode, profile.microphone_mode);
            apply(&mut config.audio.tracks, profile.audio_tracks);
        }
        config
    }

    /// Whether the user accepted the risk of a ban for this program.
    pub fn hooks_despite_anti_cheat(&self, executable: &str) -> bool {
        self.allow_hook_with_anti_cheat
            && self
                .game_profile(executable)
                .is_some_and(|profile| profile.hook_despite_anti_cheat)
    }

    fn validate_video(&self) -> Result<(), String> {
        if !(1..=200).contains(&self.bitrate_mbps) {
            return Err("bitrate_mbps must be between 1 and 200".into());
        }
        self.replay.validate()
    }

    fn validate_profiles(&self) -> Result<(), String> {
        if self.game_profiles.len() > MAX_GAME_PROFILES {
            return Err(format!(
                "at most {MAX_GAME_PROFILES} game profiles are supported"
            ));
        }
        let mut known = std::collections::HashSet::new();
        for profile in &self.game_profiles {
            let key = program_key(&profile.exe);
            if key.is_empty() || key.len() > 255 || key.contains(['\\', '/', ':']) {
                return Err(format!(
                    "a game profile needs a program name such as \"valheim.exe\", not {:?}",
                    profile.exe
                ));
            }
            self.for_game(&key)
                .validate_video()
                .map_err(|error| format!("{}: {error}", profile.exe))?;
            if !known.insert(key) {
                return Err(format!("{} already has a game profile", profile.exe));
            }
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        self.validate_video()?;
        self.validate_profiles()?;
        for hotkey in [
            &self.hotkeys.save_replay,
            &self.hotkeys.toggle_recording,
            &self.hotkeys.toggle_replay,
            &self.hotkeys.toggle_sidebar,
            &self.hotkeys.screenshot,
        ] {
            parse_hotkey(hotkey)?;
        }
        for optional in [
            &self.hotkeys.open_popup,
            &self.hotkeys.switch_source,
            &self.hotkeys.toggle_monitor,
        ] {
            if !optional.is_empty() {
                parse_hotkey(optional)?;
            }
        }
        match &self.source_switch.second {
            SecondSource::Display { name } if name.is_empty() => {
                return Err("the second source needs a display".into());
            }
            SecondSource::Window { exe } if program_key(exe).is_empty() => {
                return Err(
                    "the second source needs a program name such as \"firefox.exe\"".into(),
                );
            }
            _ => {}
        }
        parse_held_key(&self.hotkeys.push_to_talk)?;
        self.monitor.validate()?;
        if !NOTIFICATION_SECONDS.contains(&self.notification_seconds) {
            return Err(format!(
                "notification_seconds must be between {} and {}",
                NOTIFICATION_SECONDS.start(),
                NOTIFICATION_SECONDS.end()
            ));
        }
        if (1..MIN_STORAGE_LIMIT_GB).contains(&self.storage_limit_gb) {
            return Err(format!(
                "the storage limit must be 0 (off) or at least {MIN_STORAGE_LIMIT_GB} GB"
            ));
        }
        Ok(())
    }
}

/// Keeps the settings well inside one control message (`MAX_CONTROL_MESSAGE_BYTES`).
pub const MAX_GAME_PROFILES: usize = 100;

/// A mistyped tiny limit would delete nearly everything at the next save.
pub const MIN_STORAGE_LIMIT_GB: u32 = 5;

pub const MOD_ALT: u32 = 1;
pub const MOD_CONTROL: u32 = 2;
pub const MOD_SHIFT: u32 = 4;
pub const MOD_WIN: u32 = 8;

/// "Ctrl+Alt+S" → (Win32 modifier bits, virtual-key code). Keys: A-Z, 0-9, F1-F24.
pub fn parse_hotkey(text: &str) -> Result<(u32, u32), String> {
    let invalid = || format!("unsupported hotkey {text:?} (e.g. \"Ctrl+Alt+S\" or \"Shift+F9\")");
    let (modifiers, key) = parse_keys(text).ok_or_else(invalid)?;
    // A bare letter or digit would swallow normal typing; mouse buttons cannot be registered.
    if (modifiers == 0 && key < 0x70) || key < 0x08 {
        return Err(invalid());
    }
    Ok((modifiers, key))
}

/// A key that is only watched while held: also a bare "V" or "Mouse3" to "Mouse5".
pub fn parse_held_key(text: &str) -> Result<(u32, u32), String> {
    parse_keys(text)
        .ok_or_else(|| format!("unsupported key {text:?} (e.g. \"V\", \"Ctrl+T\" or \"Mouse4\")"))
}

fn parse_keys(text: &str) -> Option<(u32, u32)> {
    let mut modifiers = 0;
    let mut key = None;
    for part in text.split('+').map(|part| part.trim().to_ascii_uppercase()) {
        match part.as_str() {
            "ALT" => modifiers |= MOD_ALT,
            "CTRL" | "CONTROL" => modifiers |= MOD_CONTROL,
            "SHIFT" => modifiers |= MOD_SHIFT,
            "WIN" => modifiers |= MOD_WIN,
            _ if key.is_some() => return None,
            "MOUSE3" => key = Some(0x04),
            "MOUSE4" => key = Some(0x05),
            "MOUSE5" => key = Some(0x06),
            _ if part.len() == 1 && part.chars().all(|c| c.is_ascii_alphanumeric()) => {
                key = Some(u32::from(part.as_bytes()[0]));
            }
            _ => {
                let number: u32 = part
                    .strip_prefix('F')
                    .and_then(|number| number.parse().ok())
                    .filter(|number| (1..=24).contains(number))?;
                key = Some(0x70 + number - 1);
            }
        }
    }
    Some((modifiers, key?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::{AudioTracks, InterfaceSize, Theme};

    #[test]
    fn hotkeys_parse_and_reject_typing_keys() {
        assert_eq!(parse_hotkey("Ctrl+Alt+S"), Ok((3, 'S' as u32)));
        assert_eq!(parse_hotkey("shift + f9"), Ok((4, 0x78)));
        assert_eq!(parse_hotkey("F12"), Ok((0, 0x7B)));
        for bad in ["S", "Ctrl+", "Ctrl+Alt", "Ctrl+A+B", "Ctrl+F25", "Ctrl+Esc"] {
            assert!(parse_hotkey(bad).is_err(), "{bad}");
        }
        assert!(parse_hotkey("Ctrl+Mouse4").is_err());
    }

    #[test]
    fn the_ctrl_alt_keys_are_valid_and_differ() {
        let hotkeys = Hotkeys::ctrl_alt();
        let keys = std::collections::HashSet::from(
            [
                &hotkeys.save_replay,
                &hotkeys.toggle_recording,
                &hotkeys.toggle_replay,
                &hotkeys.toggle_sidebar,
                &hotkeys.screenshot,
                &hotkeys.push_to_talk,
            ]
            .map(|key| parse_held_key(key).unwrap()),
        );
        assert_eq!(keys.len(), 6);
        let config = EngineConfig {
            hotkeys,
            ..Default::default()
        };
        config.validate().unwrap();
    }

    #[test]
    fn only_the_popup_can_be_without_a_shortcut() {
        let mut config = EngineConfig::default();
        assert!(config.hotkeys.open_popup.is_empty());
        config.validate().unwrap();
        assert!(config.hotkeys.switch_source.is_empty());
        config.hotkeys.switch_source = "D".into();
        assert!(config.validate().is_err());
        config.hotkeys.switch_source = "Ctrl+Alt+D".into();
        assert!(config.validate().is_ok());
        config.hotkeys.open_popup = "P".into();
        assert!(config.validate().is_err());
        config.hotkeys.open_popup = "Ctrl+Alt+P".into();
        config.validate().unwrap();
        config.hotkeys.screenshot.clear();
        assert!(config.validate().is_err());
    }

    #[test]
    fn held_keys_may_be_bare_or_mouse_buttons() {
        assert_eq!(parse_held_key("v"), Ok((0, 'V' as u32)));
        assert_eq!(parse_held_key("Mouse4"), Ok((0, 5)));
        assert_eq!(parse_held_key("Ctrl+T"), Ok((MOD_CONTROL, 'T' as u32)));
        assert!(parse_held_key("Ctrl").is_err());
    }

    #[test]
    fn a_ui_reads_its_settings_from_any_settings_file() {
        let read = |text: &str| stored_in(text.as_bytes());
        let oled = read(r#"{"bitrate_mbps":30,"appearance":{"theme":"oled"}}"#).appearance;
        assert_eq!(
            (oled.theme, oled.size, oled.hover_preview),
            (Theme::Oled, InterfaceSize::Normal, true)
        );
        for other in ["{}", "", "broken", r#"{"appearance":{"theme":"pink"}}"#] {
            assert_eq!(read(other).appearance, Appearance::default(), "{other}");
            assert!(read(other).start_engine_with_app, "{other}");
        }
        assert!(!read(r#"{"start_engine_with_app":false}"#).start_engine_with_app);
    }

    #[test]
    fn tiny_storage_limits_are_refused() {
        let with_limit = |storage_limit_gb| EngineConfig {
            storage_limit_gb,
            ..Default::default()
        };
        assert!(with_limit(0).validate().is_ok());
        assert!(with_limit(1).validate().is_err());
        assert!(with_limit(MIN_STORAGE_LIMIT_GB).validate().is_ok());
    }

    #[test]
    fn a_profile_overrides_only_what_it_sets_and_only_for_its_program() {
        let mut config: EngineConfig = serde_json::from_str(
            r#"{"bitrate_mbps":30,"game_profiles":[{"exe":"Valheim.exe","bitrate_mbps":50,"microphone":false,"audio_tracks":"mixed"}]}"#,
        )
        .unwrap();
        config.validate().unwrap();
        let game = config.for_game("valheim");
        assert_eq!((game.bitrate_mbps, game.audio.microphone), (50, false));
        assert_eq!(
            (config.audio.tracks, game.audio.tracks),
            (AudioTracks::Separate, AudioTracks::Mixed)
        );
        assert_eq!(
            (game.replay, game.audio.system),
            (config.replay.clone(), true)
        );
        assert_eq!(config.for_game("other"), config);
        // A general change reaches the settings the profile leaves open.
        config.replay.duration_seconds = 30;
        assert_eq!(config.for_game("VALHEIM").replay.duration_seconds, 30);
    }

    #[test]
    fn bad_profiles_are_refused() {
        let check = |profiles: Vec<GameProfile>| {
            EngineConfig {
                game_profiles: profiles,
                ..Default::default()
            }
            .validate()
        };
        let game = |exe: &str| GameProfile {
            exe: exe.into(),
            ..Default::default()
        };
        assert!(check(vec![game("a"), game("b.exe")]).is_ok());
        assert!(check(vec![game("a"), game("A.exe")]).is_err());
        assert!(check(vec![game(" .exe")]).is_err());
        assert!(check(vec![game(r"C:\games\a.exe")]).is_err());
        assert!(
            check(vec![GameProfile {
                bitrate_mbps: Some(0),
                ..game("a")
            }])
            .unwrap_err()
            .starts_with("a: bitrate")
        );
        assert!(
            check(
                (0..=MAX_GAME_PROFILES)
                    .map(|i| game(&i.to_string()))
                    .collect()
            )
            .is_err()
        );
    }

    #[test]
    fn partial_config_keeps_defaults_and_defaults_are_valid() {
        let config: EngineConfig = serde_json::from_str(r#"{"bitrate_mbps":35}"#).unwrap();
        assert_eq!(config.bitrate_mbps, 35);
        assert!(!config.vulkan_layer);
        assert_eq!(config.video_codec, VideoCodec::H264);
        let config: EngineConfig = serde_json::from_str(r#"{"video_codec":"av1"}"#).unwrap();
        assert_eq!(config.video_codec, VideoCodec::Av1);
        assert_eq!(config.replay, ReplayProfile::default());
        config.validate().unwrap();
    }
}

#[cfg(test)]
mod capture_target_tests {
    use super::*;

    #[test]
    fn capture_target_defaults_and_round_trips() {
        // An old config without the key keeps working and arms on fullscreen games.
        let config: EngineConfig = serde_json::from_str("{}").unwrap();
        assert_eq!(config.capture_target, CaptureTarget::AnyGame);
        assert_eq!(config.source_switch, SourceSwitch::default());
        // Settings added later take their default when a file lacks them; a present value wins.
        assert!(config.notifications && config.overlay_notifications);
        let kept: EngineConfig =
            serde_json::from_str(r#"{"overlay_notifications":false}"#).unwrap();
        assert!(!kept.overlay_notifications && kept.notifications);
        assert_eq!(kept.sidebar_side, SidebarSide::Left);
        let right = br#"{"sidebar_side":"right"}"#;
        assert_eq!(stored_in(right).sidebar_side, SidebarSide::Right);
        for target in [
            CaptureTarget::Foreground,
            CaptureTarget::Window {
                exe: "valheim".into(),
            },
            CaptureTarget::Display { index: 1 },
        ] {
            let json = serde_json::to_string(&target).unwrap();
            assert_eq!(
                serde_json::from_str::<CaptureTarget>(&json).unwrap(),
                target
            );
        }
        assert_eq!(
            serde_json::to_string(&CaptureTarget::Display { index: 0 }).unwrap(),
            r#"{"mode":"display","index":0}"#
        );
    }
}

#[cfg(test)]
mod notification_tests {
    use super::*;

    #[test]
    fn old_files_show_everything_and_a_switch_moves_one_type() {
        let config: EngineConfig = serde_json::from_str(r#"{"notifications":true}"#).unwrap();
        assert_eq!(config.notification_position, NotificationPosition::TopRight);
        assert_eq!(config.notification_seconds, 3);
        for group in NotificationGroup::ALL {
            assert!(config.notification_types.shows(group));
            let mut types = config.notification_types;
            *types.switch(group) = false;
            for other in NotificationGroup::ALL {
                assert_eq!(types.shows(other), other != group);
            }
        }
        // A file that names only some types, and the names in it.
        let config: EngineConfig = serde_json::from_str(
            r#"{"notification_types":{"replay_saved":false},"notification_position":"top_center"}"#,
        )
        .unwrap();
        assert!(!config.notification_types.replay_saved && config.notification_types.problems);
        assert_eq!(
            config.notification_position,
            NotificationPosition::TopCenter
        );
    }

    #[test]
    fn the_time_shown_has_limits() {
        for (seconds, valid) in [(0, false), (1, true), (15, true), (16, false)] {
            let config = EngineConfig {
                notification_seconds: seconds,
                ..Default::default()
            };
            assert_eq!(config.validate().is_ok(), valid, "{seconds}");
        }
    }
}
