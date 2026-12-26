//! Push channel: engine -> UI events on a second named pipe, so UIs stop polling.
//!
//! Protocol (versioned like the control pipe, `PROTOCOL_VERSION`): a client connects to
//! `events_pipe_name()`, writes one `Subscribe` JSON line, then reads `EventMessage` JSON lines
//! until it disconnects. The engine sends a `Status` event immediately after subscribing, then on
//! every change. The control pipe (request/response) is unchanged; commands still go there.
//! The events pipe allows many simultaneous subscribers; a slow subscriber is dropped, never waited
//! on. Meters are only computed while at least one subscriber asked for them.

use serde::{Deserialize, Serialize};

use crate::{EngineStatus, PROTOCOL_VERSION, pipe_name};

/// `<control pipe>-events`, so `LATCH_PIPE` test isolation covers both pipes.
pub fn events_pipe_name() -> String {
    format!("{}-events", pipe_name())
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum Topic {
    Status,
    Notifications,
    /// Audio levels; computed and sent only while subscribed. Also available without a capture:
    /// the engine then listens to the configured devices itself.
    Meters,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Subscribe {
    pub version: u32,
    pub topics: Vec<Topic>,
    /// Meter update rate, clamped by the engine to 1..=20 Hz. Ignored without `Topic::Meters`.
    /// With several subscribers everyone gets the highest rate asked for.
    #[serde(default)]
    pub meter_hz: u32,
}

impl Subscribe {
    pub fn new(topics: Vec<Topic>) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            topics,
            meter_hz: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum NotificationKind {
    ReplayOn,
    ReplayOff,
    ReplaySaved,
    RecordingStarted,
    RecordingSaved,
    ScreenshotSaved,
    CaptureStarted,
    CaptureEnded,
    Error,
    Info,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MeterLevel {
    /// "system" or "microphone".
    pub source: String,
    /// Peak since the previous meter event, 0.0..=1.0.
    pub peak: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum EngineEvent {
    Status {
        status: EngineStatus,
    },
    Notification {
        kind: NotificationKind,
        title: String,
        text: String,
    },
    /// Enabled sources whose device is available; an unavailable one is left out.
    Meters {
        levels: Vec<MeterLevel>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct EventMessage {
    pub version: u32,
    #[serde(flatten)]
    pub event: EngineEvent,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn event_wire_format_is_stable() {
        let message = EventMessage {
            version: PROTOCOL_VERSION,
            event: EngineEvent::Notification {
                kind: NotificationKind::ReplaySaved,
                title: "Replay saved".into(),
                text: "valheim".into(),
            },
        };
        let line = serde_json::to_string(&message).unwrap();
        assert_eq!(
            line,
            r#"{"version":1,"event":"notification","kind":"replay_saved","title":"Replay saved","text":"valheim"}"#
        );
        assert_eq!(
            serde_json::from_str::<EventMessage>(&line).unwrap(),
            message
        );
        let subscribe: Subscribe =
            serde_json::from_str(r#"{"version":1,"topics":["status"]}"#).unwrap();
        assert_eq!(subscribe.meter_hz, 0);
    }
}
