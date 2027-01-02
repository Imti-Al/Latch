use serde::{Deserialize, Serialize};

pub const DEFAULT_REPLAY_SECONDS: u32 = 120;
pub const DEFAULT_REPLAY_MEMORY_BYTES: u64 = 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReplayMode {
    Ram,
    Hybrid,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct ReplayProfile {
    pub mode: ReplayMode,
    pub duration_seconds: u32,
    pub memory_bytes: u64,
}

impl Default for ReplayProfile {
    fn default() -> Self {
        Self {
            mode: ReplayMode::Ram,
            duration_seconds: DEFAULT_REPLAY_SECONDS,
            memory_bytes: DEFAULT_REPLAY_MEMORY_BYTES,
        }
    }
}

impl ReplayProfile {
    pub fn validate(&self) -> Result<(), String> {
        if self.duration_seconds == 0 {
            return Err("replay duration must be greater than zero".into());
        }
        if self.memory_bytes < 16 * 1024 * 1024 {
            return Err("replay memory budget must be at least 16 MiB".into());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MicrophoneMode {
    #[default]
    Always,
    /// The microphone track is silent unless `hotkeys.push_to_talk` is held.
    PushToTalk,
}

/// What happens to several audio tracks when the app exports a recording as MP4. Independent of
/// `AudioTracks`, which decides how recordings are made.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ExportAudio {
    /// The export controls offer both.
    #[default]
    Ask,
    /// One track with everything; many players and sites use only the first track of a file.
    Merge,
    Separate,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Theme {
    #[default]
    BlueGrey,
    /// Pure black, for OLED screens.
    Oled,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InterfaceSize {
    Compact,
    #[default]
    Normal,
    Roomy,
}

/// How Latch's own windows look. The engine only keeps it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Appearance {
    pub theme: Theme,
    /// Of the app; the popup and the sidebar have a fixed size.
    pub size: InterfaceSize,
    /// The library plays a silent preview under the pointer.
    pub hover_preview: bool,
    /// "2 h ago" instead of the date and time.
    pub relative_times: bool,
    /// The storage of the collapsed main sidebar is a ring instead of a bar.
    pub storage_ring: bool,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            theme: Theme::default(),
            size: InterfaceSize::default(),
            hover_preview: true,
            relative_times: false,
            storage_ring: false,
        }
    }
}

/// How recordings are compressed.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    /// Opens everywhere.
    #[default]
    H264,
    Hevc,
    /// Needs an RTX 40 or newer to record.
    Av1,
}

impl VideoCodec {
    pub fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Hevc => "HEVC",
            Self::Av1 => "AV1",
        }
    }
}

/// How the enabled sources are laid out in a recording.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AudioTracks {
    /// One track per source, so that they can be edited apart.
    #[default]
    Separate,
    /// All sources in one track; many players play only the first track of a file.
    Mixed,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct AudioProfile {
    pub system: bool,
    pub microphone: bool,
    /// Endpoint for the system track, matched by (part of) its name: an output (recorded by
    /// loopback, e.g. "Game") or an input such as a mixer ("Rec Mix"). `None` = the Windows
    /// default output.
    pub system_device: Option<String>,
    /// Capture endpoint for the microphone track, matched the same way. `None` = default input.
    pub microphone_device: Option<String>,
    /// How the microphone is recorded when `microphone` is on.
    pub microphone_mode: MicrophoneMode,
    pub tracks: AudioTracks,
}

impl Default for AudioProfile {
    fn default() -> Self {
        Self {
            system: true,
            microphone: false,
            system_device: None,
            microphone_device: None,
            microphone_mode: MicrophoneMode::Always,
            tracks: AudioTracks::Separate,
        }
    }
}

/// How a game with a profile is captured, instead of choosing by itself (hook or layer, then WGC).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GameCapture {
    /// Windows Graphics Capture of the game's window; nothing is injected.
    Wgc,
    /// The whole display the game is on, with everything shown there.
    Display,
}

/// Settings for one program that differ from the general ones; `None` = as in the general settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct GameProfile {
    /// `valheim` or `valheim.exe`.
    pub exe: String,
    /// `Some(true)` arms the program at any size, also while `auto_capture` is off.
    pub auto_capture: Option<bool>,
    pub capture: Option<GameCapture>,
    /// Only with `EngineConfig::allow_hook_with_anti_cheat`: use the game hook although the game has anti-cheat.
    pub hook_despite_anti_cheat: bool,
    pub bitrate_mbps: Option<u32>,
    pub replay_seconds: Option<u32>,
    pub replay_memory_bytes: Option<u64>,
    // shortcut: no per-game audio devices; add them when someone needs a different device per game.
    pub system_audio: Option<bool>,
    pub microphone: Option<bool>,
    pub microphone_mode: Option<MicrophoneMode>,
    pub audio_tracks: Option<AudioTracks>,
}

/// The form program names are compared in: lower case, without `.exe`.
pub fn program_key(name: &str) -> String {
    let name = name.trim().to_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_owned()
}
