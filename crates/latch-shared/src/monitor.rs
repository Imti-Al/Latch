//! Settings of the performance monitor and the status indicators.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MonitorView {
    #[default]
    Off,
    Bar,
    Panel,
}

impl MonitorView {
    /// In the order the UIs list them and the shortcut goes through them.
    pub const ALL: [Self; 3] = [Self::Off, Self::Bar, Self::Panel];

    pub fn next(self) -> Self {
        match self {
            Self::Off => Self::Bar,
            Self::Bar => Self::Panel,
            Self::Panel => Self::Off,
        }
    }
}

/// How much the monitor shows; each step includes the ones before it.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum MonitorDetail {
    Fps,
    FpsDetails,
    /// Also how busy the CPU and the graphics card are.
    #[default]
    Usage,
    Full,
}

impl MonitorDetail {
    pub const ALL: [Self; 4] = [Self::Fps, Self::FpsDetails, Self::Usage, Self::Full];
}

/// Where on the game's picture something is shown.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ScreenPosition {
    #[default]
    TopLeft,
    TopCenter,
    TopRight,
    BottomLeft,
    BottomCenter,
    BottomRight,
}

impl ScreenPosition {
    /// Row by row, as the UIs draw them.
    pub const ALL: [Self; 6] = [
        Self::TopLeft,
        Self::TopCenter,
        Self::TopRight,
        Self::BottomLeft,
        Self::BottomCenter,
        Self::BottomRight,
    ];
}

/// Of the values, in logical pixels.
pub const MONITOR_TEXT_SIZE: std::ops::RangeInclusive<u32> = 10..=18;
/// Percent.
pub const MONITOR_CONTRAST: std::ops::RangeInclusive<u32> = 40..=100;
/// Percent.
pub const MONITOR_BACKGROUND: std::ops::RangeInclusive<u32> = 0..=100;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct MonitorConfig {
    pub view: MonitorView,
    pub detail: MonitorDetail,
    /// Frame times of the last 10 seconds; not at `MonitorDetail::Fps`.
    pub graph: bool,
    pub position: ScreenPosition,
    pub text_size: u32,
    pub contrast: u32,
    pub background: u32,
    /// Also in what other programs capture from the display, and in Latch's own display recordings. Only the
    /// window used for games without the hook can be hidden from them.
    pub visible_to_capture: bool,
    /// FPS of games without the hook, from Windows' event tracing. Works once the user is in the Windows group
    /// "Performance Log Users" (`ControlCommand::SetFpsAccess`).
    pub fps_without_hook: bool,
    /// Off: a game with the hook gets the window as well.
    pub draw_in_game: bool,
}

impl Default for MonitorConfig {
    fn default() -> Self {
        Self {
            view: MonitorView::default(),
            detail: MonitorDetail::default(),
            graph: true,
            position: ScreenPosition::default(),
            text_size: 13,
            contrast: 100,
            background: 80,
            visible_to_capture: false,
            fps_without_hook: false,
            draw_in_game: true,
        }
    }
}

impl MonitorConfig {
    pub fn validate(&self) -> Result<(), String> {
        for (name, value, range) in [
            ("text_size", self.text_size, MONITOR_TEXT_SIZE),
            ("contrast", self.contrast, MONITOR_CONTRAST),
            ("background", self.background, MONITOR_BACKGROUND),
        ] {
            if !range.contains(&value) {
                return Err(format!(
                    "monitor.{name} must be between {} and {}",
                    range.start(),
                    range.end()
                ));
            }
        }
        Ok(())
    }
}

/// Small marks over the game; they join the monitor when both share a position.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct StatusIndicators {
    /// A red dot with the length, and a warning when a recording lost its picture.
    pub recording: bool,
    pub replay: bool,
    pub microphone: bool,
    pub position: ScreenPosition,
}

impl StatusIndicators {
    pub fn any(&self) -> bool {
        self.recording || self.replay || self.microphone
    }
}

/// Whether Latch may read the FPS of games without the hook.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FpsAccess {
    #[default]
    NotAllowed,
    /// The user is in the group; Windows applies it at the next sign-in.
    SignInAgain,
    Allowed,
}

/// Anti-cheat found in a program since the engine started.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProtectedProgram {
    /// As `GameProfile::exe`.
    pub exe: String,
    /// E.g. "module easyanticheat_x64.dll".
    pub evidence: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_monitor_defaults_are_valid_and_off() {
        let config = MonitorConfig::default();
        assert!(config.validate().is_ok());
        assert_eq!(config.view, MonitorView::Off);
        assert!(!StatusIndicators::default().any());
    }

    #[test]
    fn the_shortcut_goes_through_every_view() {
        for (index, view) in MonitorView::ALL.into_iter().enumerate() {
            assert_eq!(view.next(), MonitorView::ALL[(index + 1) % 3]);
        }
    }

    #[test]
    fn values_outside_their_range_are_refused() {
        let config = MonitorConfig {
            text_size: 40,
            ..Default::default()
        };
        assert!(config.validate().unwrap_err().contains("text_size"));
    }
}
