//! Live audio levels for the push channel (`Topic::Meters`). Runs only while someone subscribes.
//!
//! While capturing, the session's audio workers already compute peaks and hand them over here (two
//! atomics, no lock). A source no session is recording is opened by a monitor thread instead, so
//! devices can be checked before a game starts. Capture never waits on any of this.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::JoinHandle;
use std::time::Duration;

use latch_shared::{AudioProfile, MeterLevel};

use crate::audio::WasapiAudio;

const NAMES: [&str; 2] = ["system", "microphone"];

struct Source {
    /// Highest peak since the last event, as f32 bits (ordered like the values: peaks are >= 0).
    peak: AtomicU32,
    /// A capture session owns this source.
    session: AtomicBool,
    session_live: AtomicBool,
    monitor_live: AtomicBool,
}

impl Source {
    const fn new() -> Self {
        Self {
            peak: AtomicU32::new(0),
            session: AtomicBool::new(false),
            session_live: AtomicBool::new(false),
            monitor_live: AtomicBool::new(false),
        }
    }
}

static SOURCES: [Source; 2] = [Source::new(), Source::new()];
static RUNNING: AtomicBool = AtomicBool::new(false);
static PROFILE: Mutex<Option<AudioProfile>> = Mutex::new(None);

/// The devices to listen to when no session does.
pub fn configure(profile: &AudioProfile) {
    if let Ok(mut current) = PROFILE.lock() {
        *current = Some(profile.clone());
    }
}

/// (enabled, device name) of one source.
fn configured(microphone: bool) -> (bool, Option<String>) {
    let profile = PROFILE
        .lock()
        .ok()
        .and_then(|profile| profile.clone())
        .unwrap_or_default();
    if microphone {
        (profile.microphone, profile.microphone_device)
    } else {
        (profile.system, profile.system_device)
    }
}

/// Held by a session's audio worker for as long as it records the source.
pub struct SessionFeed(&'static Source);

impl SessionFeed {
    pub fn new(microphone: bool) -> Self {
        let source = &SOURCES[usize::from(microphone)];
        source.session.store(true, Ordering::Relaxed);
        Self(source)
    }

    pub fn observe(&self, peak: f32) {
        self.0.session_live.store(true, Ordering::Relaxed);
        observe(self.0, peak);
    }

    pub fn lost(&self) {
        self.0.session_live.store(false, Ordering::Relaxed);
    }
}

impl Drop for SessionFeed {
    fn drop(&mut self) {
        self.lost();
        self.0.session.store(false, Ordering::Relaxed);
    }
}

fn observe(source: &Source, peak: f32) {
    if RUNNING.load(Ordering::Relaxed) {
        source.peak.fetch_max(peak.to_bits(), Ordering::Relaxed);
    }
}

pub fn peak(data: &[u8]) -> f32 {
    data.chunks_exact(4)
        .map(|sample| f32::from_le_bytes([sample[0], sample[1], sample[2], sample[3]]).abs())
        .fold(0.0, f32::max)
}

/// Peaks since the last call. A source that is off or whose device is unavailable is left out.
fn take_levels() -> Vec<MeterLevel> {
    SOURCES
        .iter()
        .zip(NAMES)
        .filter_map(|(source, name)| {
            let peak = f32::from_bits(source.peak.swap(0, Ordering::Relaxed));
            let live = source.session_live.load(Ordering::Relaxed)
                || source.monitor_live.load(Ordering::Relaxed);
            live.then(|| MeterLevel {
                source: name.into(),
                peak,
            })
        })
        .collect()
}

/// Publishes levels until `publish` returns no interval, i.e. nobody listens any more.
pub fn run(mut publish: impl FnMut(Vec<MeterLevel>) -> Option<Duration>) {
    for source in &SOURCES {
        source.peak.store(0, Ordering::Relaxed);
    }
    RUNNING.store(true, Ordering::Relaxed);
    let mut monitors: [Option<JoinHandle<()>>; 2] = [None, None];
    while let Some(interval) = publish(take_levels()) {
        for (index, monitor) in monitors.iter_mut().enumerate() {
            let microphone = index == 1;
            let idle = monitor.as_ref().is_none_or(JoinHandle::is_finished);
            if idle && !SOURCES[index].session.load(Ordering::Relaxed) && configured(microphone).0 {
                *monitor = Some(std::thread::spawn(move || listen(microphone)));
            }
        }
        std::thread::sleep(interval);
    }
    RUNNING.store(false, Ordering::Relaxed);
    for monitor in monitors.into_iter().flatten() {
        let _ = monitor.join();
    }
}

/// Listens to the configured device until levels stop, a session takes the source over or the
/// settings change. `run` starts it again when it is still needed.
fn listen(microphone: bool) {
    let source = &SOURCES[usize::from(microphone)];
    let wanted = configured(microphone);
    let needed = || {
        RUNNING.load(Ordering::Relaxed)
            && !source.session.load(Ordering::Relaxed)
            && configured(microphone) == wanted
    };
    let result = crate::audio::with_com(|| {
        let device = wanted.1.as_deref();
        let mut audio = if microphone {
            WasapiAudio::microphone(device)?
        } else {
            WasapiAudio::system_loopback(device)?
        };
        source.monitor_live.store(true, Ordering::Relaxed);
        let mut opened = std::time::Instant::now();
        while needed() {
            // Follow the Windows default like a session does.
            if opened.elapsed() > Duration::from_secs(2) {
                opened = std::time::Instant::now();
                if !audio.is_default() {
                    break;
                }
            }
            audio.drain(50, |packet| {
                observe(source, peak(&packet.data));
                Ok(())
            })?;
        }
        Ok(())
    });
    source.monitor_live.store(false, Ordering::Relaxed);
    if result.is_err() {
        // Unavailable device: wait a little before `run` tries again.
        for _ in 0..10 {
            if !needed() {
                return;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peak_is_the_largest_magnitude() {
        let data: Vec<u8> = [0.1f32, -0.75, 0.5]
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        assert_eq!(peak(&data), 0.75);
        assert_eq!(peak(&[]), 0.0);
    }

    #[test]
    fn levels_hold_the_highest_peak_and_leave_out_missing_sources() {
        RUNNING.store(true, Ordering::Relaxed);
        let feed = SessionFeed::new(true);
        assert!(take_levels().is_empty());
        feed.observe(0.25);
        feed.observe(0.5);
        feed.observe(0.125);
        let level = |peak| {
            vec![MeterLevel {
                source: "microphone".into(),
                peak,
            }]
        };
        assert_eq!(take_levels(), level(0.5));
        assert_eq!(take_levels(), level(0.0));
        drop(feed);
        assert!(take_levels().is_empty());
        RUNNING.store(false, Ordering::Relaxed);
    }
}
