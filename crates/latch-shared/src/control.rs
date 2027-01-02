use serde::{Deserialize, Serialize};

use crate::{CaptureTarget, EngineConfig, FpsAccess, MonitorView, ProtectedProgram, VideoCodec};

pub const PROTOCOL_VERSION: u32 = 1;
pub const MAX_CONTROL_MESSAGE_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ControlCommand {
    /// Arm capture + RAM replay (no recording). `pid: None` = foreground window's process;
    /// `backend`: "auto" (default) | "hook" | "wgc".
    StartCapture {
        pid: Option<u32>,
        backend: Option<String>,
    },
    StopCapture,
    SaveReplay,
    StartRecording {
        include_replay: bool,
    },
    StopRecording,
    /// Saves a PNG of the captured game, or of the window in front when nothing is captured.
    /// Answered at once; the result follows as a notification.
    TakeScreenshot,
    SetReplayEnabled {
        enabled: bool,
    },
    AddMarker {
        label: Option<String>,
    },
    /// Persisted in config.json; applies the next time capture is armed.
    SetCaptureTarget {
        target: CaptureTarget,
    },
    /// Shows the second source (`EngineConfig::source_switch`) in the running capture of a game, or the
    /// game again. Replay, recording and audio go on. Answered at once; the change follows with the
    /// first picture of the new source (`EngineStatus::second_source`). Naming the source that is
    /// already shown cancels a change that is still waiting.
    SwitchSource {
        second: bool,
    },
    /// The next view of the performance monitor (`MonitorView::next`); saved like `SetConfig`.
    NextMonitorView,
    /// Adds the user to the Windows group "Performance Log Users", or removes them if Latch added them. Windows
    /// asks for administrator approval; answered at once, `EngineStatus::fps_access` shows the result.
    SetFpsAccess {
        allowed: bool,
    },
    /// Monitors and windows a target can name; answered in `ControlResponse::sources`.
    ListCaptureSources,
    /// Audio endpoints a source can be set to; answered in `ControlResponse::audio_devices`.
    ListAudioDevices,
    /// Start Latch's engine with Windows (per-user Run entry).
    SetAutostart {
        enabled: bool,
    },
    /// The engine's current settings, answered in `ControlResponse::config`.
    GetConfig,
    /// Replace all settings (validated, saved to config.json, applied where possible).
    /// `ControlResponse::restart_required` names settings that only apply after an engine restart.
    /// Clients must send a config obtained from `GetConfig` with their edits, never a default one.
    SetConfig {
        config: Box<EngineConfig>,
    },
    QueryStatus,
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ControlRequest {
    pub version: u32,
    pub id: u64,
    pub command: ControlCommand,
}

impl ControlRequest {
    pub fn new(id: u64, command: ControlCommand) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            id,
            command,
        }
    }

    pub fn to_line(&self) -> Result<String, serde_json::Error> {
        let mut line = serde_json::to_string(self)?;
        line.push('\n');
        Ok(line)
    }

    pub fn from_line(line: &str) -> Result<Self, String> {
        if line.len() > MAX_CONTROL_MESSAGE_BYTES {
            return Err("control message exceeds 64 KiB".into());
        }
        let request: Self = serde_json::from_str(line).map_err(|error| error.to_string())?;
        if request.version != PROTOCOL_VERSION {
            return Err(format!("unsupported protocol version {}", request.version));
        }
        Ok(request)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ControlResponse {
    pub version: u32,
    pub id: u64,
    pub ok: bool,
    pub status: Option<EngineStatus>,
    pub error: Option<String>,
    #[serde(default)]
    pub sources: Option<CaptureSources>,
    #[serde(default)]
    pub audio_devices: Option<Vec<AudioDeviceInfo>>,
    #[serde(default)]
    pub config: Option<EngineConfig>,
    /// Setting names (config.json keys) whose change waits for an engine restart.
    #[serde(default)]
    pub restart_required: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MonitorInfo {
    pub index: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct WindowInfo {
    pub exe: String,
    pub title: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct CaptureSources {
    pub monitors: Vec<MonitorInfo>,
    pub windows: Vec<WindowInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AudioDeviceInfo {
    /// The name `audio.system_device` / `audio.microphone_device` accept.
    pub name: String,
    /// Recording endpoint (microphone, mixer); otherwise a playback endpoint.
    pub input: bool,
    /// The Windows default of its direction.
    pub default: bool,
}

impl ControlResponse {
    pub fn success(id: u64, status: EngineStatus) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            id,
            ok: true,
            status: Some(status),
            error: None,
            sources: None,
            audio_devices: None,
            config: None,
            restart_required: Vec::new(),
        }
    }

    pub fn error(id: u64, error: impl Into<String>) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            id,
            ok: false,
            status: None,
            error: Some(error.into()),
            sources: None,
            audio_devices: None,
            config: None,
            restart_required: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct AudioSourceStatus {
    /// "system" or "microphone".
    pub source: String,
    /// Endpoint actually opened, or why none is open.
    pub device: String,
    pub connected: bool,
    /// Peak sample level of the last second, 0.0 (silence) to 1.0 (full scale).
    pub peak: f32,
    /// Seconds since the last non-silent sample, if any was ever heard.
    pub silent_seconds: Option<f32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct EngineStatus {
    pub audio: Vec<AudioSourceStatus>,
    pub capturing: bool,
    pub encoded_frames: u64,
    pub replay_enabled: bool,
    pub recording: bool,
    pub capture_target: CaptureTarget,
    pub autostart: bool,
    /// Length of the current continuous recording, 0 when not recording.
    pub recording_seconds: f64,
    pub save_in_progress: bool,
    pub capture_backend: Option<String>,
    /// What the running capture is really compressed with (`video_codec` may not be possible).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<VideoCodec>,
    /// The running capture is recorded in HDR.
    #[serde(default)]
    pub hdr: bool,
    pub executable: Option<String>,
    pub retained_seconds: f64,
    pub replay_bytes: u64,
    pub dropped_capture_frames: u64,
    pub last_error: Option<String>,
    /// Full path of the last replay, recording or screenshot saved since the engine started. The
    /// file may be gone by now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_saved: Option<String>,
    /// The running capture can change to a second source (`ControlCommand::SwitchSource`).
    #[serde(default)]
    pub can_switch_source: bool,
    /// Label of the second source while it is captured instead of the game, e.g. "Display 2".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second_source: Option<String>,
    /// A change was asked for and the new source has not delivered a picture yet.
    #[serde(default)]
    pub switching_source: bool,
    /// `EngineConfig::monitor.view`: the shortcut changes it while a UI is open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitor_view: Option<MonitorView>,
    #[serde(default)]
    pub fps_access: FpsAccess,
    /// Programs with anti-cheat seen since the engine started.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protected_programs: Vec<ProtectedProgram>,
}

impl EngineStatus {
    /// What is captured now, by name: the second source, else the program.
    pub fn captured(&self) -> Option<&str> {
        self.second_source.as_deref().or(self.executable.as_deref())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_round_trip_and_version_check() {
        let request = ControlRequest::new(
            7,
            ControlCommand::StartRecording {
                include_replay: true,
            },
        );
        let line = request.to_line().unwrap();
        assert_eq!(ControlRequest::from_line(line.trim_end()).unwrap(), request);

        let invalid = line.replace("\"version\":1", "\"version\":99");
        assert!(
            ControlRequest::from_line(invalid.trim_end())
                .unwrap_err()
                .contains("version")
        );
    }
}
