//! Capture session: one video source (D3D11 hook or WGC) → converter → NVENC → encoded packets.
//!
//! Every packet goes to the RAM replay ring (inline, memory only) and, while recording, to a
//! continuous writer thread through a bounded queue. Replay runs without any recording. Replay
//! memory pressure shortens retention but never touches the continuous queue; a stalled or failed
//! continuous writer stops recording visibly and never blocks the encoder.

mod stage;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::targets::Source;
use latch_shared::{
    AudioProfile, AudioSourceStatus, AudioTracks, MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN,
    VideoCodec,
};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;

use crate::aac::AacEncoder;
use crate::audio::WasapiAudio;
use crate::convert::VideoConverter;
use crate::gpu::D3d11;
use crate::hdr::{Input, Mastering, Origin, display_of};
use crate::hook_capture::HookSource;
use crate::mixer::Mixer;
use crate::mux::{AudioTrack, MIXED_TITLE, MkvMuxer, source_title};
use crate::nvenc::NvencEncoder;
use crate::p010::P010Converter;
use crate::replay::{EncodedPacket, PacketKind, ReplayBuffer, ReplayError, ReplayLimits};
use crate::screenshot::Pixels;
use crate::wgc::{WgcSource, scaled_output_dimensions};
use stage::{Feed, Game, Stage};

pub const FPS: u32 = 60;
// ~13 s of 60 fps video plus two AAC tracks; bounds writer backlog memory to roughly 35 MB.
const CONTINUOUS_QUEUE: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Backend {
    /// Hook fullscreen/borderless windows, WGC otherwise or when the hook fails.
    Auto,
    Hook,
    Wgc,
}

impl Backend {
    pub fn parse(value: Option<&str>) -> Result<Self, String> {
        match value.unwrap_or("auto") {
            "auto" => Ok(Self::Auto),
            "hook" => Ok(Self::Hook),
            "wgc" => Ok(Self::Wgc),
            other => Err(format!("unknown capture backend {other:?} (auto|hook|wgc)")),
        }
    }
}

pub struct SessionOptions {
    /// The process (0 for a display on its own) and what to capture, from `targets::resolve`.
    pub pid: u32,
    pub source: Source,
    /// Capture through Windows ends when this window closes.
    pub window: Option<isize>,
    pub talk: TalkRule,
    pub backend: Backend,
    /// `EngineConfig::hooks_despite_anti_cheat` when this capture was armed. Turning it off ends a
    /// capture that needs it; the idle hook stays loaded until the game ends.
    pub hook_despite_anti_cheat: bool,
    pub audio: AudioProfile,
    pub codec: VideoCodec,
    /// Record HDR pictures as HDR.
    pub hdr: bool,
    /// Video bitrate in bits per second.
    pub bitrate: u32,
    pub limits: ReplayLimits,
}

#[derive(Clone)]
pub struct CaptureInfo {
    pub width: u32,
    pub height: u32,
    /// What the encoder really uses.
    pub codec: VideoCodec,
    /// The recording is HDR10, made for this display.
    pub hdr: Option<Mastering>,
    pub sequence_header: Vec<u8>,
    pub audio: Vec<AudioTrack>,
}

struct RecordRequest {
    output: PathBuf,
    include_replay: bool,
    /// Sequence of the forced IDR (K) once it has been submitted.
    idr_sequence: Option<u64>,
}

struct ContinuousWriter {
    sender: SyncSender<EncodedPacket>,
    handle: JoinHandle<Result<PathBuf, String>>,
}

pub struct Shared {
    pub replay: Mutex<ReplayBuffer>,
    replay_enabled: AtomicBool,
    continuous: Mutex<Option<ContinuousWriter>>,
    failed_writers: Mutex<Vec<JoinHandle<Result<PathBuf, String>>>>,
    record_request: Mutex<Option<RecordRequest>>,
    force_idr: AtomicBool,
    pub info: OnceLock<CaptureInfo>,
    backend: Mutex<Option<&'static str>>,
    pub executable: String,
    pub pid: u32,
    pub source: Source,
    /// See `TalkRule`.
    talk: AtomicU64,
    screenshot: Mutex<Option<SyncSender<Result<Pixels, String>>>>,
    screenshot_wanted: AtomicBool,
    pub encoded_frames: AtomicU64,
    codec: VideoCodec,
    hdr: bool,
    bitrate: u32,
    pub audio_status: Mutex<Vec<AudioSourceStatus>>,
    /// `Input::game_is_hdr10`, for the monitor in the game.
    pub hdr10_game: AtomicBool,
    /// The hook is used although the game has anti-cheat: ends when the user takes that back.
    pub despite_anti_cheat: AtomicBool,
    pub last_error: Mutex<Option<String>>,
    replay_pressure_reported: AtomicBool,
    stop: AtomicBool,
    switch: Mutex<Switch>,
    /// `Switch::wanted` holds something new.
    switch_wanted: AtomicBool,
    return_with_game: AtomicBool,
    keep_after_game: AtomicBool,
}

/// What a running capture of a game can show instead of it.
#[derive(Clone)]
pub struct SecondView {
    pub source: Source,
    /// The window whose closing ends this view.
    pub window: Option<isize>,
    /// Named in the status and in notifications.
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchState {
    pub can_switch: bool,
    /// Label of the second source while it is captured.
    pub second: Option<String>,
    /// A change was asked for and the new source has not delivered a picture yet.
    pub switching: bool,
}

enum Wanted {
    Second(SecondView),
    Game,
    /// The source that is shown: gives up a change.
    Shown,
}

/// The switch as commands and status see it; the session's thread carries it out.
struct Switch {
    wanted: Option<Wanted>,
    /// The source that is captured now.
    live: Source,
    second: Option<String>,
    switching: bool,
    game_closed: bool,
}

// CaptureInfo's ffmpeg parameters are written once (OnceLock) and only cloned afterwards; every
// other field is a std sync primitive or behind one.
unsafe impl Send for Shared {}
unsafe impl Sync for Shared {}

impl Shared {
    /// How frames are captured now; `None` before the capture has started.
    pub fn backend(&self) -> Option<&'static str> {
        self.backend.lock().ok().and_then(|backend| *backend)
    }

    fn set_backend(&self, label: &'static str) {
        if let Ok(mut backend) = self.backend.lock() {
            *backend = Some(label);
        }
    }

    fn report(&self, error: impl Into<String>) {
        let error = error.into();
        eprintln!("capture session: {error}");
        if let Ok(mut last) = self.last_error.lock() {
            *last = Some(error);
        }
    }

    /// Only for the log: nothing is wrong.
    fn note(&self, text: impl std::fmt::Display) {
        eprintln!("capture session: {text}");
    }

    /// The device of an audio source works (again): what was wrong with it is over.
    fn listening(&self, name: &str, device: &str) {
        self.note(format_args!("{name}: listening to {device}"));
        if let Ok(mut last) = self.last_error.lock()
            && last.as_ref().is_some_and(|error| error.starts_with(name))
        {
            *last = None;
        }
    }

    /// Single dispatch point for video and audio packets. The continuous lock is held across both
    /// consumers so a recording start (which snapshots replay under the same lock) sees every
    /// packet exactly once: either in the pre-roll snapshot or in the live queue.
    fn dispatch(&self, packet: EncodedPacket) {
        let Ok(mut continuous) = self.continuous.lock() else {
            return;
        };
        self.dispatch_locked(&mut continuous, packet);
    }

    fn dispatch_locked(&self, continuous: &mut Option<ContinuousWriter>, packet: EncodedPacket) {
        if let Some(writer) = continuous.as_ref() {
            match writer.sender.try_send(packet.clone()) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                    // Never block the encoder on disk: stop recording visibly; replay continues.
                    let writer = continuous.take().expect("writer checked above");
                    drop(writer.sender);
                    if let Ok(mut failed) = self.failed_writers.lock() {
                        failed.push(writer.handle);
                    }
                    self.report(
                        "continuous recording stopped: the disk writer fell behind or failed",
                    );
                }
            }
        }
        if !self.replay_enabled.load(Ordering::Acquire) {
            return;
        }
        let Ok(mut replay) = self.replay.lock() else {
            return;
        };
        match replay.push(&packet) {
            Ok(()) => {}
            Err(ReplayError::MemoryPressure) => {
                if !self.replay_pressure_reported.swap(true, Ordering::Relaxed) {
                    self.report("replay memory cap reached; retention shortened (gap recorded)");
                }
            }
            // Admission restarts wait for the next keyframe.
            Err(ReplayError::MissingInitialKeyframe) => {}
            Err(error) => self.report(format!("replay push failed: {error}")),
        }
    }

    pub fn set_replay_enabled(&self, enabled: bool) {
        let was = self.replay_enabled.swap(enabled, Ordering::AcqRel);
        if enabled && !was {
            // Packets were skipped while disabled: restart retention at a fresh IDR so no GOP
            // references a missing frame.
            if let Ok(mut replay) = self.replay.lock() {
                replay.clear();
            }
            self.force_idr.store(true, Ordering::Release);
        }
    }

    /// A microphone is connected and its sound goes into the recording at this moment.
    pub fn microphone_open(&self) -> bool {
        self.audio_status.lock().is_ok_and(|audio| {
            audio
                .iter()
                .any(|source| source.source == "microphone" && source.connected)
        }) && TalkRule::decode(self.talk.load(Ordering::Relaxed)).open()
    }

    pub fn replay_enabled(&self) -> bool {
        self.replay_enabled.load(Ordering::Acquire)
    }

    pub fn recording(&self) -> bool {
        self.continuous
            .lock()
            .is_ok_and(|continuous| continuous.is_some())
            || self
                .record_request
                .lock()
                .is_ok_and(|request| request.is_some())
    }

    /// Install the continuous writer at IDR `k` (called on the video thread with `k` in hand).
    fn begin_recording(&self, request: RecordRequest, k: EncodedPacket) {
        let Ok(mut continuous) = self.continuous.lock() else {
            return;
        };
        if continuous.is_some() {
            self.dispatch_locked(&mut continuous, k);
            return;
        }
        let info = self.info.get().expect("info is set before frames").clone();
        let snapshot = if request.include_replay && self.replay_enabled() {
            match self.replay.lock().map(|mut replay| replay.snapshot()) {
                Ok(Ok(snapshot)) => Some(snapshot),
                Ok(Err(ReplayError::EmptyBuffer)) => None,
                Ok(Err(error)) => {
                    self.report(format!(
                        "pre-roll unavailable ({error}); recording without it"
                    ));
                    None
                }
                Err(_) => None,
            }
        } else {
            None
        };
        // Without pre-roll the file starts exactly at K; audio before K is not written.
        let start_dts = snapshot.is_none().then_some(k.meta.dts);
        let (sender, receiver) = sync_channel(CONTINUOUS_QUEUE);
        let output = request.output;
        let handle = std::thread::spawn(move || {
            write_continuous(&output, &info, snapshot, receiver, start_dts).map(|()| output)
        });
        *continuous = Some(ContinuousWriter { sender, handle });
        self.dispatch_locked(&mut continuous, k);
    }
}

fn write_continuous(
    output: &Path,
    info: &CaptureInfo,
    snapshot: Option<crate::replay::ReplaySnapshot>,
    receiver: Receiver<EncodedPacket>,
    start_dts: Option<i64>,
) -> Result<(), String> {
    if let Some(parent) = output.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let mut muxer = MkvMuxer::new_video_with_audio(
        output,
        info.width,
        info.height,
        info.codec,
        info.hdr,
        &info.sequence_header,
        info.audio.clone(),
    )?;
    if let Some(mut snapshot) = snapshot {
        while let Some(packet) = snapshot.next_packet() {
            muxer.write_pinned(&packet)?;
        }
        // Dropping the snapshot releases the one-save slot and the pinned chunks.
    }
    for packet in receiver {
        match packet.meta.kind {
            PacketKind::Video => muxer.write_video(&packet)?,
            PacketKind::Audio => {
                if start_dts.is_none_or(|start| packet.meta.dts >= start) {
                    muxer.write_audio(&packet)?;
                }
            }
        }
    }
    muxer.finalize()
}

pub struct Session {
    pub shared: Arc<Shared>,
    handle: Option<JoinHandle<Result<(), String>>>,
}

/// When the microphone track carries sound. Changes apply to a running session at once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TalkRule {
    Always,
    Muted,
    /// Modifier bits and virtual key, as `parse_held_key` returns them.
    WhileHeld(u32, u32),
}

impl TalkRule {
    fn encode(self) -> u64 {
        match self {
            Self::Always => 0,
            Self::Muted => 1,
            Self::WhileHeld(modifiers, key) => {
                1 << 63 | u64::from(modifiers) << 32 | u64::from(key)
            }
        }
    }

    fn decode(value: u64) -> Self {
        match value {
            0 => Self::Always,
            1 => Self::Muted,
            _ => Self::WhileHeld((value >> 32) as u32 & 0xff, value as u32),
        }
    }

    /// Reads the key state without registering or intercepting anything.
    /// shortcut: Windows hides key states from Latch while an elevated window is in front.
    fn open(self) -> bool {
        let down = |key: u32| unsafe { GetAsyncKeyState(key as i32) } < 0;
        match self {
            Self::Always => true,
            Self::Muted => false,
            Self::WhileHeld(modifiers, key) => {
                down(key)
                    && [
                        (MOD_ALT, down(0x12)),
                        (MOD_CONTROL, down(0x11)),
                        (MOD_SHIFT, down(0x10)),
                        (MOD_WIN, down(0x5b) || down(0x5c)),
                    ]
                    .iter()
                    .all(|(modifier, held)| modifiers & modifier == 0 || *held)
            }
        }
    }
}

/// Keeps the end of a word when the key is released early.
const TALK_TAIL: Duration = Duration::from_millis(250);

impl Session {
    /// Shows `second` in the capture of a game with its first picture; replay, recording and audio go on.
    pub fn show_second(&self, second: SecondView) -> Result<(), String> {
        if !matches!(self.shared.source, Source::Window(_)) {
            return Err("only the capture of a game can change its source".into());
        }
        let mut switch = self.shared.switch.lock().map_err(|_| "switch lock")?;
        if switch.game_closed {
            return Err("the game has closed".into());
        }
        // Naming what is shown cancels a change that is still waiting.
        switch.switching = switch.second.is_none() || !same_source(switch.live, second.source);
        switch.wanted = Some(Wanted::Second(second));
        self.shared.switch_wanted.store(true, Ordering::Release);
        Ok(())
    }

    /// Cancels a change back to the game: the second source that is shown stays.
    pub fn keep_second(&self) -> Result<(), String> {
        let mut switch = self.shared.switch.lock().map_err(|_| "switch lock")?;
        switch.switching = false;
        switch.wanted = Some(Wanted::Shown);
        self.shared.switch_wanted.store(true, Ordering::Release);
        Ok(())
    }

    /// Shows the game again, or cancels a change to the second source.
    pub fn show_game(&self) -> Result<(), String> {
        let mut switch = self.shared.switch.lock().map_err(|_| "switch lock")?;
        if switch.game_closed {
            return Err("the game has closed".into());
        }
        switch.switching = switch.second.is_some();
        switch.wanted = Some(Wanted::Game);
        self.shared.switch_wanted.store(true, Ordering::Release);
        Ok(())
    }

    pub fn set_switch_rules(&self, return_with_game: bool, keep_after_game: bool) {
        let shared = &self.shared;
        (shared.return_with_game).store(return_with_game, Ordering::Relaxed);
        (shared.keep_after_game).store(keep_after_game, Ordering::Relaxed);
    }

    pub fn switch_state(&self) -> SwitchState {
        let game = matches!(self.shared.source, Source::Window(_));
        self.shared.switch.lock().map_or(
            SwitchState {
                can_switch: false,
                second: None,
                switching: false,
            },
            |switch| SwitchState {
                can_switch: game && !switch.game_closed,
                second: switch.second.clone(),
                switching: switch.switching,
            },
        )
    }

    /// What is captured now: the source of the session or the second one.
    pub fn live_source(&self) -> Source {
        (self.shared.switch.lock()).map_or(self.shared.source, |switch| switch.live)
    }

    pub fn set_talk(&self, rule: TalkRule) {
        self.shared.talk.store(rule.encode(), Ordering::Relaxed);
    }

    /// The next captured frame; the receiver times out when the source draws nothing.
    pub fn request_screenshot(&self) -> Result<Receiver<Result<Pixels, String>>, String> {
        let (sender, receiver) = sync_channel(1);
        *self
            .shared
            .screenshot
            .lock()
            .map_err(|_| "screenshot lock poisoned".to_owned())? = Some(sender);
        self.shared.screenshot_wanted.store(true, Ordering::Release);
        Ok(receiver)
    }

    pub fn start(options: SessionOptions) -> Result<Self, String> {
        let (pid, source) = (options.pid, options.source);
        if pid == std::process::id() {
            return Err("refusing to capture the Latch engine itself".into());
        }
        let executable = match pid {
            0 => "Desktop".to_owned(),
            pid => crate::profiles::process_name(pid).unwrap_or_else(|_| "Other".into()),
        };
        if executable.to_ascii_lowercase().starts_with("latch") {
            return Err("refusing to capture a Latch window".into());
        }
        let shared = Arc::new(Shared {
            replay: Mutex::new(ReplayBuffer::new(options.limits)),
            replay_enabled: AtomicBool::new(true),
            continuous: Mutex::new(None),
            failed_writers: Mutex::new(Vec::new()),
            record_request: Mutex::new(None),
            force_idr: AtomicBool::new(false),
            info: OnceLock::new(),
            backend: Mutex::new(None),
            executable,
            pid,
            source,
            talk: AtomicU64::new(options.talk.encode()),
            screenshot: Mutex::new(None),
            screenshot_wanted: AtomicBool::new(false),
            encoded_frames: AtomicU64::new(0),
            codec: options.codec,
            hdr: options.hdr,
            bitrate: options.bitrate,
            hdr10_game: AtomicBool::new(false),
            despite_anti_cheat: AtomicBool::new(false),
            audio_status: Mutex::new(Vec::new()),
            last_error: Mutex::new(None),
            replay_pressure_reported: AtomicBool::new(false),
            stop: AtomicBool::new(false),
            switch: Mutex::new(Switch {
                wanted: None,
                live: source,
                second: None,
                switching: false,
                game_closed: false,
            }),
            switch_wanted: AtomicBool::new(false),
            return_with_game: AtomicBool::new(false),
            keep_after_game: AtomicBool::new(false),
        });
        let (ready_sender, ready) = sync_channel(1);
        let worker = shared.clone();
        let handle = std::thread::spawn(move || {
            let result = run(&worker, options, &ready_sender);
            if let Err(error) = &result {
                worker.report(error.clone());
                let _ = ready_sender.try_send(Err(error.clone()));
            }
            worker.stop.store(true, Ordering::Release);
            result
        });
        match ready.recv_timeout(Duration::from_secs(20)) {
            Ok(Ok(())) => Ok(Self {
                shared,
                handle: Some(handle),
            }),
            Ok(Err(error)) => {
                let _ = handle.join();
                Err(error)
            }
            Err(_) => {
                shared.stop.store(true, Ordering::Release);
                let _ = handle.join();
                Err("capture session did not start within 20 s".into())
            }
        }
    }

    pub fn is_finished(&self) -> bool {
        self.handle
            .as_ref()
            .is_none_or(|handle| handle.is_finished())
    }

    pub fn start_recording(&self, output: PathBuf, include_replay: bool) -> Result<(), String> {
        if self.shared.recording() {
            return Err("continuous recording is already active".into());
        }
        *self
            .shared
            .record_request
            .lock()
            .map_err(|_| "record request lock poisoned".to_owned())? = Some(RecordRequest {
            output,
            include_replay,
            idr_sequence: None,
        });
        Ok(())
    }

    /// Finalizes the continuous file; capture and replay keep running.
    pub fn stop_recording(&self) -> Result<Option<PathBuf>, String> {
        self.shared
            .record_request
            .lock()
            .map_err(|_| "record request lock poisoned".to_owned())?
            .take();
        let writer = self
            .shared
            .continuous
            .lock()
            .map_err(|_| "continuous lock poisoned".to_owned())?
            .take();
        let mut result = Ok(None);
        if let Some(writer) = writer {
            drop(writer.sender);
            result = writer
                .handle
                .join()
                .map_err(|_| "continuous writer panicked".to_owned())?
                .map(Some);
        }
        let failed = std::mem::take(
            &mut *self
                .shared
                .failed_writers
                .lock()
                .map_err(|_| "writer list lock poisoned".to_owned())?,
        );
        for handle in failed {
            if let Ok(Err(error)) = handle.join() {
                self.shared.report(format!("continuous writer: {error}"));
            }
        }
        result
    }

    /// Writes the pinned replay range on a worker thread; capture continues meanwhile.
    pub fn save_replay(
        &self,
        output: PathBuf,
    ) -> Result<JoinHandle<Result<PathBuf, String>>, String> {
        let info = self
            .shared
            .info
            .get()
            .cloned()
            .ok_or_else(|| "capture metadata is not ready".to_owned())?;
        let mut snapshot = self
            .shared
            .replay
            .lock()
            .map_err(|_| "replay lock poisoned".to_owned())?
            .snapshot()
            .map_err(|error| error.to_string())?;
        Ok(std::thread::spawn(move || {
            if let Some(parent) = output.parent() {
                std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            }
            let mut muxer = MkvMuxer::new_video_with_audio(
                &output,
                info.width,
                info.height,
                info.codec,
                info.hdr,
                &info.sequence_header,
                info.audio,
            )?;
            while let Some(packet) = snapshot.next_packet() {
                muxer.write_pinned(&packet)?;
            }
            muxer.finalize()?;
            Ok(output)
        }))
    }

    pub fn stop(mut self) -> Result<Option<PathBuf>, String> {
        self.shared.stop.store(true, Ordering::Release);
        let joined = self.handle.take().map(|handle| {
            handle
                .join()
                .map_err(|_| "capture session panicked".to_owned())
        });
        let recording = self.stop_recording();
        if let Some(result) = joined {
            result??;
        }
        recording
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
        let _ = self.stop_recording();
    }
}

fn same_source(a: Source, b: Source) -> bool {
    match (a, b) {
        (Source::Window(a), Source::Window(b)) | (Source::Monitor(a), Source::Monitor(b)) => a == b,
        _ => false,
    }
}

/// Keeps the timestamps of a session rising when its source changes.
struct Clock {
    last: i64,
    /// The next frame must not be earlier.
    floor: i64,
}

impl Clock {
    const INTERVAL: i64 = 10_000_000 / FPS as i64;

    fn new() -> Self {
        Self {
            last: i64::MIN,
            floor: i64::MIN,
        }
    }

    /// The first frame of a source is always used: a display that stands still sends no other.
    fn first(&mut self, timestamp: i64) -> i64 {
        self.last = timestamp.max(self.last.saturating_add(Self::INTERVAL));
        self.floor = self.last + Self::INTERVAL / 2;
        self.last
    }

    fn later(&mut self, timestamp: i64) -> bool {
        let rises = timestamp > self.last && timestamp >= self.floor;
        if rises {
            self.last = timestamp;
        }
        rises
    }
}

/// Above the 2 s of the encoder's own key frames, so that steady video never reaches it.
const KEY_FRAME_LIMIT: i64 = 25_000_000;

fn qpc_100ns() -> i64 {
    let (mut counter, mut frequency) = (0, 0);
    // Cannot fail on any supported Windows version.
    unsafe {
        let _ = QueryPerformanceCounter(&mut counter);
        let _ = QueryPerformanceFrequency(&mut frequency);
    }
    (i128::from(counter) * 10_000_000 / i128::from(frequency.max(1))) as i64
}

struct Video {
    shared: Arc<Shared>,
    clock: Clock,
    /// Time of the last key frame, submitted or finished.
    key_frame: i64,
    /// Number of the feed whose frames are recorded.
    live: u32,
    /// A feed that takes over with its first frame, and the colour stage for it.
    next: Option<(u32, Input)>,
    /// What went wrong in a WGC callback; ends the session.
    error: Option<String>,
    encoder: NvencEncoder,
    /// Brings frames into the form that is recorded, SDR or HDR.
    input: Input,
    /// That of the game's hook while another source is live: it knows what the game's 10-bit frames are, and
    /// finding out again would hold up the capture.
    hook_input: Option<Input>,
    converter: Option<(u32, u32, VideoConverter)>,
    /// Instead of `converter` in an HDR session.
    p010: Option<P010Converter>,
    width: u32,
    height: u32,
}

// Used by one thread at a time (the hook loop, or WGC callbacks behind a Mutex); the D3D11
// immediate context is never used concurrently.
unsafe impl Send for Video {}

impl Video {
    /// Whether frames of this feed are recorded; the first one of the next feed takes over.
    fn admit(&mut self, feed: u32) -> bool {
        if self.live == feed {
            return true;
        }
        match self.next.take_if(|(next, _)| *next == feed) {
            Some((_, input)) => {
                self.take_over(feed, input);
                true
            }
            None => false,
        }
    }

    fn take_over(&mut self, feed: u32, mut input: Input) {
        input.set_hdr(self.encoder.hdr());
        let old = std::mem::replace(&mut self.input, input);
        if old.of_hook() {
            self.hook_input = Some(old);
        }
        self.live = feed;
        self.next = None;
        // They hold textures of the old source.
        self.converter = None;
        if let Some(p010) = &mut self.p010 {
            p010.forget_inputs();
        }
    }

    fn submit(
        &mut self,
        texture: &ID3D11Texture2D,
        width: u32,
        height: u32,
        timestamp_100ns: i64,
    ) -> Result<(), String> {
        let frame = texture;
        let texture = &self.input.prepare(self.encoder.d3d(), frame)?;
        if let Some(hdr10) = self.input.game_is_hdr10() {
            self.shared.hdr10_game.store(hdr10, Ordering::Relaxed);
        }
        if self.shared.screenshot_wanted.swap(false, Ordering::AcqRel)
            && let Some(sender) = self
                .shared
                .screenshot
                .lock()
                .ok()
                .and_then(|mut s| s.take())
        {
            let picture = self.input.screenshot(self.encoder.d3d(), frame);
            let pixels = picture.and_then(|picture| {
                crate::screenshot::read_back(
                    self.encoder.device(),
                    self.encoder.context(),
                    &picture,
                )
            });
            let _ = sender.try_send(pixels);
        }
        // Diagnostic ablation: hook and shared-texture consume run, convert/NVENC do not.
        if std::env::var_os("LATCH_SKIP_ENCODE").is_some() {
            return Ok(());
        }
        if self.p010.is_none()
            && self
                .converter
                .as_ref()
                .is_none_or(|(w, h, _)| (*w, *h) != (width, height))
        {
            // Source resize: same encoder size, the video processor fits the picture into it.
            self.converter = Some((
                width,
                height,
                VideoConverter::new(
                    self.encoder.d3d(),
                    width,
                    height,
                    self.width,
                    self.height,
                    FPS,
                )?,
            ));
        }
        crate::stats::mark("2_admitted", timestamp_100ns);
        let output = self.encoder.input_texture();
        if let Some(p010) = &mut self.p010 {
            p010.convert(self.encoder.d3d(), texture, &output)?;
        } else {
            let (_, _, converter) = self.converter.as_ref().expect("converter exists");
            converter.convert(texture, &output)?;
        }
        crate::stats::mark("3_converted", timestamp_100ns);
        self.encode(timestamp_100ns)
    }

    /// Windows sends no pictures of a source that stands still. Its last one again, once a second and when a
    /// recording waits for its first: otherwise the recording starts late, and the replay loses its key frames.
    fn repeat_if_still(&mut self) -> Result<(), String> {
        // A little in the past, so that a picture that is just arriving is not older.
        let now = qpc_100ns() - 1_000_000;
        let waiting = self.shared.force_idr.load(Ordering::Acquire)
            || (self.shared.record_request.lock())
                .is_ok_and(|request| request.as_ref().is_some_and(|r| r.idr_sequence.is_none()));
        let silence = if waiting { Clock::INTERVAL } else { 10_000_000 };
        // Before the first picture there is nothing to repeat.
        if self.clock.last == i64::MIN || now - self.clock.last < silence || !self.clock.later(now)
        {
            return Ok(());
        }
        self.encoder.repeat_input();
        self.encode(now)
    }

    /// Submits the encoder's input surface.
    fn encode(&mut self, timestamp_100ns: i64) -> Result<(), String> {
        // A new recording request forces an IDR on this frame and remembers its sequence (K).
        let mut force = self.shared.force_idr.swap(false, Ordering::AcqRel);
        if let Some(request) = self
            .shared
            .record_request
            .lock()
            .map_err(|_| "record request lock poisoned".to_owned())?
            .as_mut()
            .filter(|request| request.idr_sequence.is_none())
        {
            request.idr_sequence = Some(self.encoder.next_sequence());
            force = true;
        }
        // The encoder counts pictures, not time: a source that seldom changes would get no key frame for minutes.
        force |= timestamp_100ns - self.key_frame > KEY_FRAME_LIMIT;
        if force {
            self.key_frame = timestamp_100ns;
        }
        let packets =
            self.encoder
                .encode(timestamp_100ns / 10, 1_000_000 / i64::from(FPS), force)?;
        crate::stats::mark("4_submitted", timestamp_100ns);
        self.deliver(packets)
    }

    /// Async NVENC returns packets a few frames after submission; K is matched by sequence.
    fn deliver(&mut self, packets: Vec<EncodedPacket>) -> Result<(), String> {
        for packet in packets {
            crate::stats::mark("5_completed", packet.meta.pts * 10);
            if packet.meta.keyframe {
                self.key_frame = self.key_frame.max(packet.meta.pts * 10);
            }
            self.shared.encoded_frames.fetch_add(1, Ordering::Relaxed);
            let request = {
                let mut pending = self
                    .shared
                    .record_request
                    .lock()
                    .map_err(|_| "record request lock poisoned".to_owned())?;
                let is_k = pending
                    .as_ref()
                    .is_some_and(|request| request.idr_sequence == Some(packet.meta.sequence));
                if is_k { pending.take() } else { None }
            };
            match request {
                Some(request) if packet.meta.keyframe => {
                    self.shared.begin_recording(request, packet)
                }
                Some(_) => {
                    self.shared
                        .report("forced IDR was not a keyframe; recording not started");
                    self.shared.dispatch(packet);
                }
                None => self.shared.dispatch(packet),
            }
        }
        Ok(())
    }

    fn collect_finished(&mut self) -> Result<(), String> {
        let packets = self.encoder.collect_finished()?;
        self.deliver(packets)
    }

    /// Drains in-flight frames so the replay ring and writer receive every submitted frame.
    fn finish(&mut self) -> Result<(), String> {
        let packets = self.encoder.flush()?;
        self.deliver(packets)
    }
}

fn run(
    shared: &Arc<Shared>,
    options: SessionOptions,
    ready: &SyncSender<Result<(), String>>,
) -> Result<(), String> {
    let SessionOptions {
        pid,
        source,
        window,
        backend,
        hook_despite_anti_cheat: despite,
        audio,
        ..
    } = options;
    let choice = match (source, backend) {
        // A display has no process to hook.
        (Source::Monitor(_), _) | (_, Backend::Wgc) => None,
        // Explicit hook (CLI): the same rules for anti-cheat games and excluded apps, and never Vulkan.
        (_, Backend::Hook) => Some(
            crate::hook_policy::may_hook(pid, &shared.executable, despite)
                .map_err(|reason| format!("hook refused: {reason}"))?,
        ),
        // D3D hook first; Vulkan uses its layer only when enabled and present. Otherwise WGC.
        (Source::Window(_), Backend::Auto) => {
            let layer = crate::vk_layer::enabled();
            match crate::hook_policy::decide(pid, &shared.executable, layer, despite) {
                Ok(choice) => Some(choice),
                // The user can change this one, so it is shown and not only logged.
                Err(reason) if reason.contains(crate::hook_policy::NO_ACCESS) => {
                    shared.report(format!("using WGC: {reason}"));
                    None
                }
                Err(reason) => {
                    eprintln!("capture: using WGC: {reason}");
                    None
                }
            }
        }
    };
    let mut late = None;
    if let Some(crate::hook_policy::Decision {
        backend: choice,
        accepted,
    }) = choice
    {
        // Before the attempt: the log must have it even if the game does not survive it.
        if let Some(evidence) = accepted {
            shared.despite_anti_cheat.store(true, Ordering::Relaxed);
            shared.report(format!(
                "using the game hook in {} although it has anti-cheat ({evidence}), as set for this game; this can lead to a ban",
                shared.executable
            ));
        }
        match run_hook(shared, pid, source, choice, backend, audio.clone(), ready) {
            Ok(()) => return Ok(()),
            // Games can take minutes to load before they present.
            Err(error)
                if backend == Backend::Auto
                    && shared.info.get().is_none()
                    && choice == crate::hook_policy::GameBackend::Hook
                    && crate::hook_capture::is_waiting(pid) =>
            {
                shared.note(format_args!(
                    "{error}; using WGC until the game can be captured directly"
                ));
                late = Some(stage::LateHook::new(despite));
            }
            Err(error) if backend == Backend::Auto && shared.info.get().is_none() => {
                let name = if choice == crate::hook_policy::GameBackend::VulkanLayer {
                    "Vulkan layer"
                } else {
                    "game hook"
                };
                shared.report(format!("{name} unavailable ({error}); using WGC"));
            }
            Err(error) => return Err(error),
        }
    }
    run_wgc(shared, source, window, backend, late, audio, ready)
}

fn run_hook(
    shared: &Arc<Shared>,
    pid: u32,
    target: Source,
    choice: crate::hook_policy::GameBackend,
    backend: Backend,
    audio: AudioProfile,
    ready: &SyncSender<Result<(), String>>,
) -> Result<(), String> {
    let vulkan = choice == crate::hook_policy::GameBackend::VulkanLayer;
    let mut source = if vulkan {
        HookSource::attach_vulkan(pid, Duration::from_secs(5))?
    } else {
        let dll = crate::hook_spike::hook_dll_path()?;
        HookSource::attach(pid, &dll, Duration::from_secs(5))?
    };
    let old_faults = source.producer_faults().0;
    let d3d = D3d11::new_nvidia()?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let first = loop {
        if let Some(frame) = source.next_frame(&d3d.device, &d3d.context, 50)? {
            break frame;
        }
        // The layer may have withdrawn the slots of an earlier capture and failed to replace them.
        if vulkan && source.producer_faults().0 > old_faults {
            return Err("the Vulkan layer could not start a new capture".into());
        }
        if Instant::now() > deadline || source.process_exited() {
            return Err("the hooked process produced no frame".into());
        }
    };
    shared.set_backend(if vulkan {
        "vulkan-layer"
    } else {
        source.label()
    });
    let input = Input::new(target, Origin::Hook, display_of(target));
    let mut video = start_video(
        shared,
        d3d,
        input,
        Some(&first.texture),
        (first.width, first.height),
    )?;
    let audio_workers = start_audio(shared, audio, &video)?;
    let _ = ready.try_send(Ok(()));
    let stamp = video.clock.first(first.timestamp_100ns);
    // A failure ends the session in `Stage::run`, which also ends the audio.
    video.error = video
        .submit(&first.texture, first.width, first.height, stamp)
        .err();
    let game = Game::new(pid, target, backend, Some(choice));
    let video = Arc::new(Mutex::new(video));
    Stage::new(shared, video, Feed::hook(source), game).run(audio_workers)
}

fn run_wgc(
    shared: &Arc<Shared>,
    source: Source,
    window: Option<isize>,
    backend: Backend,
    late: Option<stage::LateHook>,
    audio: AudioProfile,
    ready: &SyncSender<Result<(), String>>,
) -> Result<(), String> {
    let _winrt = enter_winrt()?;
    let d3d = D3d11::new_nvidia()?;
    let display = display_of(source);
    let mut wgc = WgcSource::open(&d3d, source, display.hdr)?;
    let size = (wgc.width, wgc.height);
    let input = Input::new(source, Origin::Wgc, display);
    let video = Arc::new(Mutex::new(start_video(shared, d3d, input, None, size)?));
    let audio_workers = start_audio(shared, audio, &*video.lock().map_err(|_| "video lock")?)?;
    crate::monitor::leave_game();
    stage::start_wgc(&mut wgc, &video, stage::FIRST)?;
    shared.set_backend("wgc");
    if !wgc.min_update_interval {
        shared.note("WGC MinUpdateInterval unavailable; rational QPC pacing only");
    }
    let _ = ready.try_send(Ok(()));
    let game = Game::new(shared.pid, source, backend, None);
    let feed = Feed::wgc(wgc, source, window, display);
    let result = Stage::new(shared, video, feed, game)
        .wait_for_hook(late)
        .run(audio_workers);
    crate::stats::report();
    result
}

fn start_video(
    shared: &Arc<Shared>,
    d3d: D3d11,
    mut input: Input,
    first: Option<&ID3D11Texture2D>,
    (source_width, source_height): (u32, u32),
) -> Result<Video, String> {
    let hdr = shared.hdr && input.suits_hdr(&d3d, first);
    let (width, height) = scaled_output_dimensions(source_width, source_height);
    let open = |hdr: bool| {
        let (d3d, codec) = (d3d.clone(), shared.codec);
        let encoder = NvencEncoder::new(d3d, codec, hdr, width, height, FPS, shared.bitrate)?;
        let p010 = match encoder.hdr() {
            true => Some(P010Converter::new(encoder.d3d(), encoder.dimensions())?),
            false => None,
        };
        Ok::<_, String>((encoder, p010))
    };
    let (encoder, p010) = match open(hdr) {
        Err(error) if hdr => {
            shared.report(format!("HDR recording failed ({error}); recording SDR"));
            open(false)?
        }
        opened => opened?,
    };
    input.set_hdr(encoder.hdr());
    eprintln!(
        "capture: {} at {source_width}x{source_height}, {}{} at {} Mbps",
        shared.executable,
        encoder.codec().label(),
        if encoder.hdr() { " HDR" } else { "" },
        shared.bitrate / 1_000_000
    );
    let (width, height) = encoder.dimensions();
    shared
        .replay
        .lock()
        .map_err(|_| "replay lock poisoned".to_owned())?
        .set_codec_config(1, Arc::from(encoder.sequence_header()))
        .map_err(|error| error.to_string())?;
    Ok(Video {
        shared: shared.clone(),
        clock: Clock::new(),
        key_frame: 0,
        live: stage::FIRST,
        next: None,
        error: None,
        encoder,
        input,
        hook_input: None,
        converter: None,
        p010,
        width,
        height,
    })
}

fn start_audio(
    shared: &Arc<Shared>,
    enabled: AudioProfile,
    video: &Video,
) -> Result<AudioWorkers, String> {
    let sources = [(false, enabled.system), (true, enabled.microphone)];
    let wanted: Vec<bool> = sources
        .into_iter()
        .filter_map(|(microphone, on)| on.then_some(microphone))
        .collect();
    // The tracks exist from the start whatever the devices do, so the file layout is stable. Their
    // numbers are MKV stream indexes, consecutive also when one source is off.
    let mut sinks = Vec::new();
    let mut audio = Vec::new();
    let mut mixer = None;
    if enabled.tracks == AudioTracks::Mixed && wanted.len() > 1 {
        let mix = Mixer::new(1)?;
        audio.push((MIXED_TITLE, mix.parameters()));
        let mix = Arc::new(Mutex::new(mix));
        sinks.extend((0..wanted.len()).map(|source| AudioSink::Mix(mix.clone(), source)));
        mixer = Some(mix);
    } else {
        for (track, &microphone) in (1u16..).zip(&wanted) {
            let encoder = AacEncoder::new(track, &crate::audio::capture_format())?;
            audio.push((source_title(microphone), encoder.parameters()));
            sinks.push(AudioSink::Track(encoder));
        }
    }
    let handles = wanted
        .into_iter()
        .zip(sinks)
        .map(|(microphone, sink)| {
            let worker = shared.clone();
            let device = if microphone {
                enabled.microphone_device.clone()
            } else {
                enabled.system_device.clone()
            };
            std::thread::spawn(move || audio_worker(sink, microphone, device, &worker))
        })
        .collect();
    let workers = AudioWorkers {
        shared: shared.clone(),
        handles,
        mixer,
    };
    let _ = shared.info.set(CaptureInfo {
        width: video.width,
        height: video.height,
        codec: video.encoder.codec(),
        hdr: video.input.mastering(),
        sequence_header: video.encoder.sequence_header().to_vec(),
        audio,
    });
    Ok(workers)
}

struct AudioWorkers {
    shared: Arc<Shared>,
    handles: Vec<JoinHandle<Result<u64, String>>>,
    mixer: Option<Arc<Mutex<Mixer>>>,
}

impl AudioWorkers {
    fn finish(self) -> Result<(), String> {
        self.shared.stop.store(true, Ordering::Release);
        let mut first_error = None;
        for handle in self.handles {
            let result = handle
                .join()
                .unwrap_or_else(|_| Err("audio worker panicked".to_owned()));
            if let Err(error) = result {
                first_error.get_or_insert(error);
            }
        }
        if let Some(mixer) = self.mixer {
            let flushed = mixer
                .lock()
                .map_err(|_| "audio mixer lock poisoned".to_owned())
                .and_then(|mut mixer| mixer.flush());
            match flushed {
                Ok(packets) => packets
                    .into_iter()
                    .for_each(|packet| self.shared.dispatch(packet)),
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        first_error.map_or(Ok(()), Err)
    }
}

/// Where a source's samples go: its own track, or the mix it shares (with its number there).
enum AudioSink {
    Track(AacEncoder),
    Mix(Arc<Mutex<Mixer>>, usize),
}

impl AudioSink {
    /// Takes a captured packet, or `None` when there was none, which keeps a mix going.
    fn write(
        &mut self,
        packet: Option<&crate::audio::AudioPacket>,
        shared: &Shared,
    ) -> Result<(), String> {
        match self {
            Self::Track(encoder) => {
                if let Some(packet) = packet {
                    for packet in encoder.encode(packet)? {
                        shared.dispatch(packet);
                    }
                }
            }
            Self::Mix(mixer, source) => {
                // Held while dispatching, so that packets of the two workers stay in order.
                let mut mixer = mixer.lock().map_err(|_| "audio mixer lock poisoned")?;
                if let Some(packet) = packet {
                    mixer.push(*source, packet);
                }
                for packet in mixer.encode()? {
                    shared.dispatch(packet);
                }
            }
        }
        Ok(())
    }

    /// The device is gone or about to change.
    fn disconnect(&mut self) {
        match self {
            Self::Track(encoder) => encoder.discard_partial_frame(),
            Self::Mix(mixer, source) => {
                if let Ok(mut mixer) = mixer.lock() {
                    mixer.disconnect(*source);
                }
            }
        }
    }
}

fn audio_worker(
    mut sink: AudioSink,
    microphone: bool,
    device: Option<String>,
    shared: &Shared,
) -> Result<u64, String> {
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .map_err(|error| error.to_string())?;
    struct ComGuard;
    impl Drop for ComGuard {
        fn drop(&mut self) {
            unsafe { CoUninitialize() };
        }
    }
    let _com = ComGuard;
    let name = if microphone {
        "microphone"
    } else {
        "system audio"
    };
    let mut frames = 0;
    let mut heard_until = Instant::now();
    let mut meter = Meter::new(name);
    let levels = crate::meters::SessionFeed::new(microphone);
    let mut audio: Option<WasapiAudio> = None;
    let mut checked = Instant::now();
    let mut reported = false;
    while !shared.stop.load(Ordering::Acquire) {
        // Follow the default device (headset plugged in, output switched).
        if checked.elapsed() > Duration::from_secs(2) {
            checked = Instant::now();
            if audio.as_ref().is_some_and(|audio| !audio.is_default()) {
                audio = None;
            }
        }
        let Some(device) = audio.as_mut() else {
            sink.disconnect();
            sink.write(None, shared)?;
            let opened = if microphone {
                WasapiAudio::microphone(device.as_deref())
            } else {
                WasapiAudio::system_loopback(device.as_deref())
            };
            match opened {
                Ok(opened) => {
                    meter.device = format!(
                        "{}{}",
                        opened.device_name(),
                        if device.is_some() {
                            ""
                        } else {
                            " (Windows default)"
                        }
                    );
                    meter.connected = true;
                    shared.listening(name, &meter.device);
                    audio = Some(opened);
                    reported = false;
                }
                Err(error) => {
                    meter.connected = false;
                    meter.device = format!("unavailable: {error}");
                    if !reported {
                        shared.report(format!("{name} unavailable, retrying: {error}"));
                        reported = true;
                    }
                    meter.publish(shared, name);
                    std::thread::sleep(Duration::from_millis(500));
                }
            }
            continue;
        };
        let mut encode_error = None;
        let drained = device.drain(100, |mut packet| {
            frames += u64::from(packet.frames);
            // Levels show the device itself, so a microphone can be checked without talking.
            levels.observe(meter.observe(&packet));
            if microphone {
                if TalkRule::decode(shared.talk.load(Ordering::Relaxed)).open() {
                    heard_until = Instant::now() + TALK_TAIL;
                } else if Instant::now() > heard_until {
                    packet.data.fill(0);
                }
            }
            if let Err(error) = sink.write(Some(&packet), shared) {
                encode_error = Some(error);
            }
            Ok(())
        });
        if let Some(error) = encode_error {
            return Err(error);
        }
        if let Err(error) = drained {
            shared.report(format!("{name} interrupted, reconnecting: {error}"));
            meter.connected = false;
            levels.lost();
            audio = None;
        }
        sink.write(None, shared)?;
        meter.tick(shared, name);
    }
    if let AudioSink::Track(mut encoder) = sink {
        for packet in encoder.flush()? {
            shared.dispatch(packet);
        }
    }
    Ok(frames)
}

/// Per-source level meter. A source that stays at digital silence while connected is almost
/// always routed to the wrong device, so that is reported loudly instead of recorded quietly.
struct Meter {
    device: String,
    connected: bool,
    peak: f32,
    window_peak: f32,
    window_start: Instant,
    last_heard: Option<Instant>,
    started: Instant,
    warned: bool,
}

const SILENCE_WARNING: Duration = Duration::from_secs(10);
const AUDIBLE: f32 = 1.0e-4; // about -80 dBFS

impl Meter {
    fn new(_name: &str) -> Self {
        Self {
            device: "not opened yet".into(),
            connected: false,
            peak: 0.0,
            window_peak: 0.0,
            window_start: Instant::now(),
            last_heard: None,
            started: Instant::now(),
            warned: false,
        }
    }

    fn observe(&mut self, packet: &crate::audio::AudioPacket) -> f32 {
        let peak = crate::meters::peak(&packet.data);
        self.window_peak = self.window_peak.max(peak);
        if peak > AUDIBLE {
            self.last_heard = Some(Instant::now());
            self.warned = false;
        }
        peak
    }

    fn tick(&mut self, shared: &Shared, name: &str) {
        if self.window_start.elapsed() >= Duration::from_secs(1) {
            self.peak = self.window_peak;
            self.window_peak = 0.0;
            self.window_start = Instant::now();
            let silent_for = self
                .last_heard
                .map_or(self.started.elapsed(), |at| at.elapsed());
            if self.connected && silent_for > SILENCE_WARNING && !self.warned {
                self.warned = true;
                shared.note(format_args!(
                    "no {name} sound on {} for {} s (normal if nothing is playing). If something \
                     is, it goes to another device; see audio.{}_device in config.json",
                    self.device,
                    silent_for.as_secs(),
                    if name == "microphone" {
                        "microphone"
                    } else {
                        "system"
                    }
                ));
            }
            self.publish(shared, name);
        }
    }

    fn publish(&self, shared: &Shared, name: &str) {
        let source = if name == "microphone" {
            "microphone"
        } else {
            "system"
        };
        let entry = AudioSourceStatus {
            source: source.into(),
            device: self.device.clone(),
            connected: self.connected,
            peak: self.peak,
            silent_seconds: self
                .last_heard
                .map(|at| at.elapsed().as_secs_f32())
                .or(Some(self.started.elapsed().as_secs_f32()).filter(|_| self.peak <= AUDIBLE)),
        };
        if let Ok(mut all) = shared.audio_status.lock() {
            match all.iter_mut().find(|existing| existing.source == source) {
                Some(existing) => *existing = entry,
                None => all.push(entry),
            }
        }
    }
}

struct WinRtGuard;

/// windows-rs caches WinRT class factories for the process. When the last session thread called
/// `RoUninitialize` the apartment went away and the next session crashed on a stale factory, so
/// one parked thread keeps the multithreaded apartment alive for the engine's lifetime.
pub(crate) fn with_winrt<T>(work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let _winrt = enter_winrt()?;
    work()
}

fn enter_winrt() -> Result<WinRtGuard, String> {
    keep_winrt_alive();
    unsafe { RoInitialize(RO_INIT_MULTITHREADED) }.map_err(|error| error.to_string())?;
    Ok(WinRtGuard)
}

fn keep_winrt_alive() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let (ready, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = unsafe { RoInitialize(RO_INIT_MULTITHREADED) };
            let _ = ready.send(());
            loop {
                std::thread::park();
            }
        });
        let _ = wait.recv();
    });
}

impl Drop for WinRtGuard {
    fn drop(&mut self) {
        unsafe { RoUninitialize() };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn talk_rules_survive_the_atomic() {
        for rule in [
            TalkRule::Always,
            TalkRule::Muted,
            TalkRule::WhileHeld(0, 'V' as u32),
            TalkRule::WhileHeld(MOD_CONTROL | MOD_SHIFT, 0x06),
        ] {
            assert_eq!(TalkRule::decode(rule.encode()), rule);
        }
        assert!(TalkRule::Always.open() && !TalkRule::Muted.open());
    }

    #[test]
    fn timestamps_rise_across_a_change_of_source() {
        let step = Clock::INTERVAL;
        let mut clock = Clock::new();
        assert_eq!(clock.first(1_000_000), 1_000_000);
        assert!(clock.later(1_000_000 + step) && !clock.later(1_000_000 + step));
        let last = clock.last;
        // The only picture of a still display is older than the game's last one.
        assert_eq!(clock.first(500_000), last + step);
        // Its next ones count once they are a fair distance after it.
        assert!(!clock.later(last + step) && !clock.later(last + step + 10_000));
        assert!(clock.later(last + 2 * step));
        let last = clock.last;
        assert_eq!(clock.first(last + 5 * step), last + 5 * step);
    }

    #[test]
    fn sources_are_the_same_only_within_their_kind() {
        assert!(same_source(Source::Monitor(1), Source::Monitor(1)));
        assert!(!same_source(Source::Monitor(1), Source::Window(1)));
    }
}
