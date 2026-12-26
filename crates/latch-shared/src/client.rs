//! Client side of the control pipe, shared by the CLI, the tray and the UI.

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::time::{Duration, Instant};

use crate::{
    ControlRequest, ControlResponse, EventMessage, MAX_CONTROL_MESSAGE_BYTES, PROTOCOL_VERSION,
    Subscribe, Topic, events_pipe_name,
};

pub const PIPE_NAME: &str = r"\\.\pipe\latch-control-v1";
const ERROR_FILE_NOT_FOUND: i32 = 2;

/// The pipe to serve or connect to. `LATCH_PIPE` overrides it so a test engine and its clients
/// can run beside a user's engine without ever reaching it; normal use never sets it.
pub fn pipe_name() -> String {
    std::env::var("LATCH_PIPE").unwrap_or_else(|_| PIPE_NAME.to_owned())
}
const ERROR_PIPE_BUSY: i32 = 231;

/// The server has one pipe instance, so a second client waits its turn.
fn connect() -> std::io::Result<File> {
    let started = Instant::now();
    loop {
        let error = match OpenOptions::new().read(true).write(true).open(pipe_name()) {
            Ok(file) => return Ok(file),
            Err(error) => error,
        };
        let limit = match error.raw_os_error() {
            // Arming a capture can hold the server for up to 20 s.
            Some(ERROR_PIPE_BUSY) => Duration::from_secs(25),
            // Between two clients the pipe briefly does not exist.
            Some(ERROR_FILE_NOT_FOUND) => Duration::from_millis(100),
            _ => return Err(error),
        };
        if started.elapsed() > limit {
            return Err(error);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

pub fn request(request: &ControlRequest) -> Result<ControlResponse, String> {
    let mut file = connect().map_err(|error| format!("cannot connect to Latch engine: {error}"))?;
    let line = request.to_line().map_err(|error| error.to_string())?;
    file.write_all(line.as_bytes())
        .map_err(|error| error.to_string())?;
    file.flush().map_err(|error| error.to_string())?;
    let mut response = String::new();
    BufReader::new(&mut file)
        .take(MAX_CONTROL_MESSAGE_BYTES as u64 + 1)
        .read_line(&mut response)
        .map_err(|error| error.to_string())?;
    serde_json::from_str(&response).map_err(|error| error.to_string())
}

struct EventStream {
    reader: Option<BufReader<File>>,
    error: Option<String>,
}

/// Connects and subscribes without a background thread. The returned iterator blocks for events;
/// connection, read and JSON failures are yielded once, and end-of-pipe ends the iteration.
pub fn subscribe(topics: Vec<Topic>) -> impl Iterator<Item = Result<EventMessage, String>> {
    subscribe_with(Subscribe::new(topics))
}

/// Audio levels `hz` times a second (the engine allows 1 to 20) until the iterator is dropped.
pub fn subscribe_meters(hz: u32) -> impl Iterator<Item = Result<EventMessage, String>> {
    subscribe_with(Subscribe {
        meter_hz: hz,
        ..Subscribe::new(vec![Topic::Meters])
    })
}

fn subscribe_with(request: Subscribe) -> EventStream {
    let connected = (|| {
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(events_pipe_name())
            .map_err(|error| format!("cannot connect to Latch engine: {error}"))?;
        let mut line = serde_json::to_string(&request).map_err(|error| error.to_string())?;
        line.push('\n');
        file.write_all(line.as_bytes())
            .map_err(|error| error.to_string())?;
        file.flush().map_err(|error| error.to_string())?;
        Ok(BufReader::new(file))
    })();
    match connected {
        Ok(reader) => EventStream {
            reader: Some(reader),
            error: None,
        },
        Err(error) => EventStream {
            reader: None,
            error: Some(error),
        },
    }
}

impl Iterator for EventStream {
    type Item = Result<EventMessage, String>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(error) = self.error.take() {
            return Some(Err(error));
        }
        let mut line = String::new();
        let read = match self
            .reader
            .as_mut()?
            .by_ref()
            .take(MAX_CONTROL_MESSAGE_BYTES as u64 + 1)
            .read_line(&mut line)
        {
            Ok(read) => read,
            Err(error) => {
                self.reader = None;
                return Some(Err(error.to_string()));
            }
        };
        if read == 0 {
            self.reader = None;
            return None;
        }
        if read > MAX_CONTROL_MESSAGE_BYTES || !line.ends_with('\n') {
            self.reader = None;
            return Some(Err("event exceeds 64 KiB or is incomplete".into()));
        }
        match serde_json::from_str::<EventMessage>(line.trim_end()) {
            Ok(message) if message.version == PROTOCOL_VERSION => Some(Ok(message)),
            Ok(message) => Some(Err(format!(
                "unsupported protocol version {}",
                message.version
            ))),
            Err(error) => Some(Err(error.to_string())),
        }
    }
}
