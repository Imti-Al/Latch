//! Non-blocking engine event fan-out. Each subscriber has a bounded queue and a writer thread;
//! a slow or disconnected UI is dropped without ever holding up capture or the control pipe.

use std::fs::File;
use std::io::Write;
use std::os::windows::io::FromRawHandle;
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::time::{Duration, Instant};

use latch_shared::{
    EngineEvent, EngineStatus, EventMessage, NotificationKind, PROTOCOL_VERSION, Subscribe, Topic,
    events_pipe_name,
};
use windows::Win32::Foundation::{ERROR_PIPE_CONNECTED, INVALID_HANDLE_VALUE};
use windows::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
use windows::Win32::System::Pipes::{
    ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};

const QUEUE_LEN: usize = 16;

struct Subscriber {
    topics: Vec<Topic>,
    meter_hz: u32,
    sender: SyncSender<EventMessage>,
}

struct Hub {
    latest_status: Option<EngineStatus>,
    published: Option<(EngineStatus, Instant)>,
    subscribers: Vec<Subscriber>,
    /// The level thread runs.
    metering: bool,
}

static HUB: Mutex<Hub> = Mutex::new(Hub {
    latest_status: None,
    published: None,
    subscribers: Vec::new(),
    metering: false,
});

pub fn start() {
    std::thread::spawn(accept_loop);
}

fn accept_loop() {
    loop {
        let handle = unsafe {
            CreateNamedPipeW(
                &windows::core::HSTRING::from(events_pipe_name()),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                PIPE_UNLIMITED_INSTANCES,
                64 * 1024,
                64 * 1024,
                0,
                None,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            eprintln!(
                "events pipe unavailable: {}",
                windows::core::Error::from_thread()
            );
            return;
        }
        let file = unsafe { File::from_raw_handle(handle.0) };
        match unsafe { ConnectNamedPipe(handle, None) } {
            Ok(()) => {}
            Err(error) if (error.code().0 as u32 & 0xffff) == ERROR_PIPE_CONNECTED.0 => {}
            Err(error) => {
                eprintln!("events connect failed: {error}");
                continue;
            }
        }
        std::thread::spawn(move || {
            if let Err(error) = run_subscriber(file) {
                eprintln!("events subscriber dropped: {error}");
            }
        });
    }
}

fn run_subscriber(mut file: File) -> Result<(), String> {
    crate::control::await_line(&file)?;
    let line = crate::control::read_line(&mut file)?;
    let subscribe: Subscribe =
        serde_json::from_str(line.trim_end()).map_err(|error| error.to_string())?;
    if subscribe.version != PROTOCOL_VERSION {
        return Err(format!(
            "unsupported protocol version {}",
            subscribe.version
        ));
    }
    let (sender, receiver) = std::sync::mpsc::sync_channel(QUEUE_LEN);
    {
        let mut hub = HUB
            .lock()
            .map_err(|_| "events state is poisoned".to_owned())?;
        if subscribe.topics.contains(&Topic::Status) {
            let status = hub.latest_status.clone().unwrap_or_default();
            sender
                .try_send(message(EngineEvent::Status { status }))
                .map_err(|error| error.to_string())?;
        }
        hub.subscribers.push(Subscriber {
            topics: subscribe.topics,
            meter_hz: subscribe.meter_hz.clamp(1, 20),
            sender,
        });
        if meter_interval(&hub).is_some() && !std::mem::replace(&mut hub.metering, true) {
            std::thread::spawn(meter_loop);
        }
    }
    write_events(&mut file, receiver);
    Ok(())
}

/// One level stream serves everyone at the highest rate asked for; `None` when nobody listens.
fn meter_interval(hub: &Hub) -> Option<Duration> {
    hub.subscribers
        .iter()
        .filter(|subscriber| subscriber.topics.contains(&Topic::Meters))
        .map(|subscriber| subscriber.meter_hz)
        .max()
        .map(|hz| Duration::from_secs(1) / hz)
}

fn meter_loop() {
    eprintln!("audio levels on");
    loop {
        crate::meters::run(|levels| {
            let mut hub = HUB.lock().ok()?;
            broadcast(&mut hub, Topic::Meters, EngineEvent::Meters { levels });
            meter_interval(&hub)
        });
        let Ok(mut hub) = HUB.lock() else { return };
        // Someone may have subscribed while the devices were being closed.
        if meter_interval(&hub).is_none() {
            hub.metering = false;
            eprintln!("audio levels off");
            return;
        }
    }
}

fn write_events(file: &mut File, receiver: Receiver<EventMessage>) {
    while let Ok(event) = receiver.recv() {
        let written = serde_json::to_writer(&mut *file, &event)
            .map_err(|error| error.to_string())
            .and_then(|()| file.write_all(b"\n").map_err(|error| error.to_string()))
            .and_then(|()| file.flush().map_err(|error| error.to_string()));
        if written.is_err() {
            break;
        }
    }
}

fn message(event: EngineEvent) -> EventMessage {
    EventMessage {
        version: PROTOCOL_VERSION,
        event,
    }
}

fn broadcast(hub: &mut Hub, topic: Topic, event: EngineEvent) {
    hub.subscribers.retain(|subscriber| {
        if !subscriber.topics.contains(&topic) {
            return true;
        }
        match subscriber.sender.try_send(message(event.clone())) {
            Ok(()) => true,
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => false,
        }
    });
}

/// Tray status is also the latest pushed status. Meaningful changes go immediately; continuously
/// changing counters are refreshed no faster than once a second and identical values never go out.
pub fn publish_status(status: &EngineStatus) {
    let Ok(mut hub) = HUB.lock() else {
        return;
    };
    hub.latest_status = Some(status.clone());
    let now = Instant::now();
    if !should_publish(hub.published.as_ref(), status, now) {
        return;
    }
    hub.published = Some((status.clone(), now));
    broadcast(
        &mut hub,
        Topic::Status,
        EngineEvent::Status {
            status: status.clone(),
        },
    );
}

pub fn notify(kind: NotificationKind, title: &str, text: &str) {
    let Ok(mut hub) = HUB.lock() else {
        return;
    };
    broadcast(
        &mut hub,
        Topic::Notifications,
        EngineEvent::Notification {
            kind,
            title: title.to_owned(),
            text: text.to_owned(),
        },
    );
}

fn status_key(status: &EngineStatus) -> EngineStatus {
    let mut key = status.clone();
    key.retained_seconds = 0.0;
    key.recording_seconds = 0.0;
    key.encoded_frames = 0;
    key.replay_bytes = 0;
    key.dropped_capture_frames = 0;
    for audio in &mut key.audio {
        audio.peak = 0.0;
        audio.silent_seconds = None;
    }
    key
}

fn should_publish(
    published: Option<&(EngineStatus, Instant)>,
    status: &EngineStatus,
    now: Instant,
) -> bool {
    let Some((previous, at)) = published else {
        return true;
    };
    status_key(previous) != status_key(status)
        || (previous != status && now.duration_since(*at) >= Duration::from_secs(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_changes_ignore_and_rate_limit_running_counters() {
        let now = Instant::now();
        let status = EngineStatus {
            capturing: true,
            replay_enabled: true,
            audio: vec![latch_shared::AudioSourceStatus {
                source: "system".into(),
                device: "Default".into(),
                connected: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mut counters = status.clone();
        counters.retained_seconds = 2.0;
        counters.encoded_frames = 120;
        counters.replay_bytes = 4096;
        counters.dropped_capture_frames = 2;
        counters.audio[0].peak = 0.5;
        counters.audio[0].silent_seconds = Some(3.0);
        let published = (status.clone(), now);
        assert!(!should_publish(
            Some(&published),
            &counters,
            now + Duration::from_millis(999)
        ));
        assert!(should_publish(
            Some(&published),
            &counters,
            now + Duration::from_secs(1)
        ));
        assert!(!should_publish(
            Some(&published),
            &status,
            now + Duration::from_secs(2)
        ));

        let mut changed = counters;
        changed.recording = true;
        assert!(should_publish(Some(&published), &changed, now));
    }
}
