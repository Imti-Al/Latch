//! Plays one recording: FFmpeg decodes, all audio tracks are heard together, and the picture is
//! scaled to the size shown. Everything runs on one thread that sleeps while paused.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ffmpeg_next as ffmpeg;
use ffmpeg_next::software::resampling;
use ffmpeg_next::{ChannelLayout, Packet, Rational, codec, color, ffi, format, frame, media};
use slint::{Rgb8Pixel, SharedPixelBuffer};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

use crate::preview::{SharedInput, open_shared};
use crate::shrink::convertible;
use crate::speaker::{RATE, Speaker};
use crate::tonemap::{ToneMap, is_hdr};
use crate::trim::picture_interval;

/// Times are microseconds from the start of the file.
const SECOND: i64 = 1_000_000;
/// Decoded pictures kept ready.
const FRAMES_AHEAD: usize = 3;
/// A track further behind the file than this is treated as silent (its device was lost).
const TRACK_LAG: i64 = RATE;
/// Container times are rounded; blocks closer than this to the previous one follow it directly.
const JOIN: i64 = RATE / 50;
/// After this many output failures the player continues without sound.
const OUTPUT_FAILURES: u32 = 3;

pub type Picture = SharedPixelBuffer<Rgb8Pixel>;

pub enum Command {
    Toggle,
    Pause,
    Seek(i64),
    /// Pauses at the next (`true`) or the previous picture.
    Step(bool),
    /// The space for the picture in physical pixels.
    Size(u32, u32),
    /// 0 to 1.
    Volume(f32),
    /// How loud each audio track is, see `level`.
    Levels(Vec<f32>),
    /// Plays from the first to the last of these pictures again and again.
    Loop(Option<(i64, i64)>),
}

pub enum Event {
    Opened {
        duration: i64,
        /// The name of every audio track in the order of the file, empty if it has none. Also of tracks that
        /// cannot be decoded.
        tracks: Vec<String>,
        size: (u32, u32),
        /// Of the pictures, if an export can turn it into H.264; else empty.
        format: &'static str,
        /// The recording is HDR (PQ).
        hdr: bool,
        /// How long one picture is shown.
        interval: i64,
    },
    /// A new picture is in `Player::picture`.
    Picture,
    State {
        playing: bool,
        position: i64,
        /// Time of the picture shown.
        picture: i64,
    },
    Failed(String),
    /// The file is no longer in use. Always the last event.
    Closed,
}

/// Pictures on their way to the UI and back. Making a new one for a 4K window takes 10 ms, copying
/// into a used one under 1 ms.
#[derive(Default)]
struct Shared {
    latest: Option<Picture>,
    used: VecDeque<Picture>,
}

impl Shared {
    fn reuse(&mut self, width: u32, height: u32) -> Picture {
        self.used
            .retain(|picture| (picture.width(), picture.height()) == (width, height));
        // The newest may still be on screen until the next redraw. Writing to it would be safe, but
        // copies it first.
        let used = (self.used.len() > 1).then(|| self.used.pop_front());
        used.flatten()
            .unwrap_or_else(|| Picture::new(width, height))
    }
}

/// Dropping it ends playback; `Event::Closed` follows.
pub struct Player {
    commands: Sender<Command>,
    shared: Arc<Mutex<Shared>>,
}

impl Player {
    pub fn open(path: PathBuf, events: impl Fn(Event) + Send + 'static) -> Self {
        let (commands, receiver) = channel();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let pictures = shared.clone();
        std::thread::spawn(move || {
            let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            let played = Media::open(&path)
                .and_then(|media| Playback::new(media, pictures, &events).run(&receiver));
            if let Err(error) = played {
                events(Event::Failed(error));
            }
            events(Event::Closed);
        });
        Self { commands, shared }
    }

    pub fn send(&self, command: Command) {
        // Fails only after the player ended with an error, which was reported.
        let _ = self.commands.send(command);
    }

    /// The newest picture, once.
    pub fn picture(&self) -> Option<Picture> {
        self.shared.lock().unwrap().latest.take()
    }

    /// Gives back a picture that was replaced.
    pub fn recycle(&self, picture: Picture) {
        self.shared.lock().unwrap().used.push_back(picture);
    }
}

pub fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

/// How loud the audio track with this number in the file is: 0 is muted, 1 unchanged, 2 the most. Tracks
/// that are not in the list are unchanged.
pub fn level(levels: &[f32], number: usize) -> f32 {
    levels
        .get(number)
        .map_or(1.0, |level| level.clamp(0.0, 2.0))
}

/// The name of an audio track, empty if it has none.
pub fn track_title(stream: &format::stream::Stream) -> String {
    let tags = stream.metadata();
    // FFmpeg finds the name of an MP4's track only here, and writes this one if there is none.
    let handler = || {
        tags.get("handler_name")
            .filter(|name| *name != "SoundHandler")
    };
    let title = tags.get("title").filter(|title| !title.is_empty());
    title.or_else(handler).unwrap_or_default().to_owned()
}

pub fn to_samples(time: i64) -> i64 {
    time * RATE / SECOND
}

fn to_time(samples: i64) -> i64 {
    samples * SECOND / RATE
}

/// The largest size with the picture's shape that fits the view.
fn fit(picture: (u32, u32), view: (u32, u32)) -> (u32, u32) {
    let [pw, ph, vw, vh] = [picture.0, picture.1, view.0, view.1].map(u64::from);
    if pw * ph * vw * vh == 0 {
        return (0, 0);
    }
    let (width, height) = if pw * vh > vw * ph {
        (vw, (vw * ph + pw / 2) / pw)
    } else {
        ((vh * pw + ph / 2) / ph, vh)
    };
    (width.max(1) as u32, height.max(1) as u32)
}

/// Sums the audio tracks on one timeline, counted in samples from the start of the file.
#[derive(Default)]
pub struct Mix {
    pub start: i64,
    /// How loud each track is in what is taken from now on.
    pub levels: Vec<f32>,
    /// Of each track, from `start` on.
    samples: Vec<VecDeque<[f32; 2]>>,
    /// Where each track's sound ends so far.
    ends: Vec<Option<i64>>,
}

impl Mix {
    pub fn new(tracks: usize) -> Self {
        Self {
            start: 0,
            levels: vec![1.0; tracks],
            samples: vec![VecDeque::new(); tracks],
            ends: vec![None; tracks],
        }
    }

    pub fn reset(&mut self, start: i64) {
        self.start = start;
        self.samples.iter_mut().for_each(VecDeque::clear);
        self.ends.fill(None);
    }

    fn add(&mut self, track: usize, at: i64, samples: &[[f32; 2]]) {
        let end = &mut self.ends[track];
        let at = end.filter(|end| (at - end).abs() < JOIN).unwrap_or(at);
        let from = at.max(self.start).max(end.unwrap_or(i64::MIN));
        *end = Some((at + samples.len() as i64).max(end.unwrap_or(i64::MIN)));
        let Some(new) = samples.get((from - at) as usize..) else {
            return;
        };
        // Never less than there is: a track's sound is added in order.
        let offset = (from - self.start) as usize;
        self.samples[track].resize(offset, [0.0; 2]);
        self.samples[track].extend(new);
    }

    /// Up to where the mix is final, given how far the file was read.
    pub fn ready(&self, read: i64, at_end: bool) -> i64 {
        if at_end {
            return self.ends.iter().flatten().copied().fold(read, i64::max);
        }
        let complete = self
            .ends
            .iter()
            .map(|end| end.unwrap_or(i64::MIN))
            .min()
            .unwrap_or(read);
        complete.max(read - TRACK_LAG)
    }

    /// The next samples, at most `count` and not beyond `ready`; silence where no track has sound.
    pub fn take(&mut self, count: usize, ready: i64) -> Vec<[f32; 2]> {
        let count = count.min((ready - self.start).max(0) as usize);
        let mut taken = vec![[0.0; 2]; count];
        for (samples, level) in self.samples.iter_mut().zip(&self.levels) {
            let sound = count.min(samples.len());
            for (sum, sample) in taken.iter_mut().zip(samples.drain(..sound)) {
                sum[0] += sample[0] * level;
                sum[1] += sample[1] * level;
            }
        }
        self.start += count as i64;
        taken
    }
}

pub struct Track {
    pub stream: usize,
    time_base: Rational,
    decoder: codec::decoder::Audio,
    /// Made for the first block's format.
    resampler: Option<resampling::Context>,
}

impl Track {
    pub fn open(stream: &format::stream::Stream) -> Result<Self, ffmpeg::Error> {
        let context = codec::context::Context::from_parameters(stream.parameters())?;
        let mut decoder = context.decoder();
        decoder.set_packet_time_base(stream.time_base());
        Ok(Self {
            stream: stream.index(),
            time_base: stream.time_base(),
            decoder: decoder.audio()?,
            resampler: None,
        })
    }

    /// Before decoding goes on at another place.
    pub fn flush(&mut self) {
        self.decoder.flush();
    }

    pub fn decode(&mut self, packet: &Packet, origin: i64, mix: &mut Mix, index: usize) {
        // A damaged block is skipped; the gap is silent.
        if self.decoder.send_packet(packet).is_err() {
            return;
        }
        let mut block = frame::Audio::empty();
        while self.decoder.receive_frame(&mut block).is_ok() {
            let Some(time) = block.timestamp() else {
                continue;
            };
            let at = to_samples(micros(time, self.time_base) - origin);
            if let Some(samples) = self.convert(&block) {
                mix.add(index, at, &samples);
            }
        }
    }

    fn convert(&mut self, block: &frame::Audio) -> Option<Vec<[f32; 2]>> {
        let packed = format::Sample::F32(format::sample::Type::Packed);
        if self.resampler.is_none() {
            self.resampler = resampling::Context::get(
                block.format(),
                block.channel_layout(),
                block.rate(),
                packed,
                ChannelLayout::STEREO,
                RATE as u32,
            )
            .ok();
        }
        let room = block.samples() * RATE as usize / block.rate().max(1) as usize + 64;
        let mut output = frame::Audio::new(packed, room, ChannelLayout::STEREO);
        self.resampler.as_mut()?.run(block, &mut output).ok()?;
        let samples = output.plane::<(f32, f32)>(0).iter();
        Some(samples.map(|&(left, right)| [left, right]).collect())
    }
}

pub fn micros(time: i64, base: Rational) -> i64 {
    use ffmpeg::Rescale;
    time.rescale(base, Rational(1, SECOND as i32))
}

/// So many errors without a picture in between mean that the graphics card cannot go on, such as with too little
/// memory, and not that the file is damaged.
const CARD_FAILURES: u32 = 3;

/// The open file: reads packets, decodes sound at once and pictures on demand.
struct Media {
    input: SharedInput,
    video_stream: usize,
    video_base: Rational,
    video: codec::decoder::Video,
    /// See `Event::Opened`.
    format: &'static str,
    /// See `tonemap::is_hdr`.
    hdr: bool,
    /// The graphics card decodes.
    on_card: bool,
    /// While the graphics card decodes: the packets since the last key picture, for software to go on with.
    group: Vec<Packet>,
    /// Errors of the graphics card since its last picture.
    failures: u32,
    /// Time of the last picture given out since the last seek.
    given: Option<i64>,
    waiting: VecDeque<Packet>,
    tracks: Vec<Track>,
    /// The number of each of these among all audio tracks of the file.
    numbers: Vec<usize>,
    /// The names of all audio tracks.
    names: Vec<String>,
    mix: Mix,
    /// Time of the file's first packet.
    origin: i64,
    duration: i64,
    /// How long one picture is shown.
    interval: i64,
    /// How far the file was read.
    read: i64,
    at_end: bool,
    flushed: bool,
}

impl Media {
    fn open(path: &Path) -> Result<Self, String> {
        let input = open_shared(path).map_err(|error| {
            format!("This file cannot be played. It is damaged, missing or not a video. ({error})")
        })?;
        let stream = input
            .streams()
            .best(media::Type::Video)
            .ok_or("This file has no video.")?;
        let (video_stream, video_base) = (stream.index(), stream.time_base());
        let interval = picture_interval(stream.avg_frame_rate());
        let format = match stream.parameters().id() {
            _ if !convertible(&stream) => "",
            codec::Id::HEVC => "HEVC",
            _ => "AV1",
        };
        let hdr = is_hdr(&stream.parameters());
        let hardware = hardware_decoder(&stream);
        let on_card = hardware.is_some();
        let video = match hardware {
            Some(decoder) => decoder,
            None => software_decoder(&stream)?,
        };
        let (mut tracks, mut numbers, mut names) = (Vec::new(), Vec::new(), Vec::new());
        for stream in input.streams() {
            if stream.parameters().medium() != media::Type::Audio {
                continue;
            }
            // One undecodable track must not stop the rest.
            if let Ok(track) = Track::open(&stream) {
                tracks.push(track);
                numbers.push(names.len());
            }
            names.push(track_title(&stream));
        }
        let start = unsafe { (*input.as_ptr()).start_time };
        Ok(Self {
            video_stream,
            video_base,
            video,
            format,
            hdr,
            on_card,
            group: Vec::new(),
            failures: 0,
            given: None,
            waiting: VecDeque::new(),
            mix: Mix::new(tracks.len()),
            tracks,
            numbers,
            names,
            // Also covers "unknown", which is negative.
            origin: start.max(0),
            duration: input.duration().max(0),
            interval,
            read: 0,
            at_end: false,
            flushed: false,
            input,
        })
    }

    fn read_packet(&mut self) {
        let mut packet = Packet::empty();
        match packet.read(&mut self.input) {
            Ok(()) => {}
            // The reader continues after damaged data.
            Err(ffmpeg::Error::InvalidData) => return,
            Err(_) => {
                self.at_end = true;
                return;
            }
        }
        let stream = packet.stream();
        let track = self.tracks.iter().position(|track| track.stream == stream);
        let base = match track {
            Some(index) => self.tracks[index].time_base,
            None if stream == self.video_stream => self.video_base,
            None => return,
        };
        if let Some(time) = packet.pts().or(packet.dts()) {
            let end = micros(time + packet.duration(), base) - self.origin;
            self.read = self.read.max(end);
        }
        match track {
            Some(index) => {
                self.tracks[index].decode(&packet, self.origin, &mut self.mix, index);
            }
            None => self.waiting.push_back(packet),
        }
    }

    /// The next picture and its time; `None` at the end of the file.
    fn next_picture(&mut self) -> Option<(i64, frame::Video)> {
        loop {
            let mut picture = frame::Video::empty();
            match self.video.receive_frame(&mut picture) {
                Ok(()) => {
                    self.failures = 0;
                    let time = picture.timestamp().unwrap_or_default();
                    // Software decodes some again after a failure of the graphics card.
                    if self.given.is_some_and(|given| time <= given) {
                        continue;
                    }
                    self.given = Some(time);
                    return Some((micros(time, self.video_base) - self.origin, picture));
                }
                Err(ffmpeg::Error::Eof) => {}
                Err(ffmpeg::Error::Other { errno }) if errno == ffmpeg::error::EAGAIN => {}
                Err(_) => self.failures += 1,
            }
            if self.on_card && self.failures >= CARD_FAILURES && self.use_software().is_ok() {
                continue;
            }
            if let Some(packet) = self.waiting.pop_front() {
                // A damaged picture is skipped.
                if self.video.send_packet(&packet).is_err() {
                    self.failures += 1;
                }
                if self.on_card {
                    if packet.is_key() {
                        self.group.clear();
                    }
                    self.group.push(packet);
                }
            } else if !self.at_end {
                self.read_packet();
            } else if !self.flushed {
                self.flushed = true;
                let _ = self.video.send_eof();
            } else {
                return None;
            }
        }
    }

    /// Goes on in software after the last picture. The sound is not disturbed.
    fn use_software(&mut self) -> Result<(), String> {
        let stream = self.input.stream(self.video_stream);
        self.video = software_decoder(&stream.ok_or("This file has no video.")?)?;
        (self.on_card, self.flushed) = (false, false);
        for packet in self.group.drain(..).rev() {
            self.waiting.push_front(packet);
        }
        Ok(())
    }

    fn set_levels(&mut self, levels: &[f32]) {
        let numbers = self.numbers.iter();
        self.mix.levels = numbers.map(|&number| level(levels, number)).collect();
    }

    fn sound_ready(&self) -> i64 {
        self.mix.ready(to_samples(self.read), self.at_end)
    }

    /// Reads on until `count` samples can be taken, or the file ends.
    fn load_sound(&mut self, count: i64) {
        while !self.at_end && self.sound_ready() < self.mix.start + count {
            self.read_packet();
        }
    }

    /// Goes to the picture shown at `time` and returns it.
    fn seek(&mut self, time: i64) -> Result<Option<(i64, frame::Video)>, String> {
        let picture = self.decode_to(time)?;
        if picture.is_some() || !self.on_card {
            return Ok(picture);
        }
        // The graphics card gave neither pictures nor errors.
        self.use_software()?;
        self.decode_to(time)
    }

    fn decode_to(&mut self, time: i64) -> Result<Option<(i64, frame::Video)>, String> {
        let target = time + self.origin;
        self.input
            .seek(target, ..target)
            .or_else(|_| self.input.seek(target, ..))
            .map_err(|error| format!("Cannot go to this position: {error}"))?;
        self.video.flush();
        for track in &mut self.tracks {
            track.flush();
        }
        self.waiting.clear();
        self.group.clear();
        (self.failures, self.given) = (0, None);
        self.mix.reset(to_samples(time));
        (self.read, self.at_end, self.flushed) = (0, false, false);
        // Decoding starts at the key picture before. Times are rounded to milliseconds in MKV.
        let mut last = None;
        while let Some(picture) = self.next_picture() {
            let reached = picture.0 + SECOND / 1000 >= time;
            last = Some(picture);
            if reached {
                break;
            }
        }
        Ok(last)
    }
}

/// H.264 takes about 1 core for 1440p60 and 2.6 for 4K60.
fn software_decoder(stream: &format::stream::Stream) -> Result<codec::decoder::Video, String> {
    let mut context =
        codec::context::Context::from_parameters(stream.parameters()).map_err(text)?;
    context.set_threading(codec::threading::Config {
        kind: codec::threading::Type::Frame,
        count: worker_threads(),
    });
    context.decoder().video().map_err(text)
}

/// The graphics card's decoder, which gives pictures in normal memory.
fn hardware_decoder(stream: &format::stream::Stream) -> Option<codec::decoder::Video> {
    let parameters = stream.parameters();
    // SAFETY: the parameters belong to the open input.
    let format = unsafe { (*parameters.as_ptr()).format };
    let known = [
        ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
        ffi::AVPixelFormat::AV_PIX_FMT_YUV420P10LE,
    ];
    // The card cannot decode every other format, and says so only later.
    if !known.iter().any(|known| *known as i32 == format) {
        return None;
    }
    let name = match parameters.id() {
        codec::Id::HEVC => "hevc_cuvid",
        codec::Id::AV1 => "av1_cuvid",
        _ => return None,
    };
    let codec = codec::decoder::find_by_name(name)?;
    let context = codec::context::Context::from_parameters(parameters).ok()?;
    let mut decoder = context.decoder();
    decoder.set_packet_time_base(stream.time_base());
    decoder.open_as(codec).ok()?.video().ok()
}

struct Playback<'a> {
    media: Media,
    speaker: Speaker,
    output_failures: u32,
    /// Position (in samples) at which the speaker counts zero.
    speaker_origin: i64,
    playing: bool,
    ended: bool,
    repeat: Option<(i64, i64)>,
    position: i64,
    ahead: VecDeque<(i64, frame::Video)>,
    shown: Option<frame::Video>,
    shown_at: i64,
    view: (u32, u32),
    volume: f32,
    /// The speaker holds sound with other levels than those chosen while paused.
    outdated: bool,
    scaler: Option<Scaler>,
    /// Instead of `scaler` for HDR.
    tone: Option<ToneMap>,
    shared: Arc<Mutex<Shared>>,
    events: &'a dyn Fn(Event),
}

impl<'a> Playback<'a> {
    fn new(media: Media, shared: Arc<Mutex<Shared>>, events: &'a dyn Fn(Event)) -> Self {
        Self {
            media,
            speaker: Speaker::open(),
            output_failures: 0,
            speaker_origin: 0,
            playing: true,
            ended: false,
            repeat: None,
            position: 0,
            ahead: VecDeque::new(),
            shown: None,
            shown_at: 0,
            view: (0, 0),
            volume: 1.0,
            outdated: false,
            scaler: None,
            tone: None,
            shared,
            events,
        }
    }

    /// Returns when the player was dropped.
    fn run(mut self, commands: &Receiver<Command>) -> Result<(), String> {
        (self.events)(Event::Opened {
            duration: self.media.duration,
            tracks: self.media.names.clone(),
            size: (self.media.video.width(), self.media.video.height()),
            format: self.media.format,
            hdr: self.media.hdr,
            interval: self.media.interval,
        });
        self.go_to(0)?;
        let mut reported = Instant::now();
        loop {
            // Paused: nothing to do until the next command.
            let mut next = if self.playing {
                commands.try_recv()
            } else {
                commands.recv().map_err(|_| TryRecvError::Disconnected)
            };
            // While dragging only the newest position matters.
            let mut seek = None;
            loop {
                match next {
                    Ok(Command::Seek(time)) => seek = Some(time),
                    Ok(command) => self.apply(command, &mut seek)?,
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Ok(()),
                }
                next = commands.try_recv();
            }
            if let Some(time) = seek {
                self.go_to(time)?;
            }
            if !self.playing {
                continue;
            }
            match self.step() {
                Ok(()) => {}
                Err(_) => self.replace_speaker()?,
            }
            if let Some((first, last)) = self.repeat
                && (self.position >= last + self.media.interval || self.finished())
            {
                self.go_to(first)?;
            }
            if self.playing && reported.elapsed() >= Duration::from_millis(100) {
                reported = Instant::now();
                self.report();
            }
            let due = self.ahead.front().map_or(SECOND, |(time, _)| *time);
            let wait = (due - self.position).clamp(500, 5_000);
            std::thread::sleep(Duration::from_micros(wait as u64));
        }
    }

    fn apply(&mut self, command: Command, seek: &mut Option<i64>) -> Result<(), String> {
        match command {
            Command::Seek(_) => {}
            Command::Step(forward) => {
                if self.playing {
                    self.playing = false;
                    let _ = self.speaker.stop();
                }
                self.step_picture(forward)?;
            }
            Command::Toggle | Command::Pause => {
                self.playing = !self.playing && matches!(command, Command::Toggle);
                if self.playing && self.ended {
                    seek.get_or_insert(0);
                }
                if self.playing && self.outdated {
                    seek.get_or_insert(self.position);
                }
                let switched = if self.playing && self.outdated {
                    // Started by the seek, without the sound it still holds.
                    Ok(())
                } else if self.playing {
                    self.speaker.start()
                } else {
                    self.speaker.stop()
                };
                if switched.is_err() {
                    self.replace_speaker()?;
                }
                self.report();
            }
            Command::Size(width, height) => {
                self.view = (width, height);
                self.show()?;
            }
            Command::Volume(volume) => self.volume = volume.clamp(0.0, 1.0),
            Command::Levels(levels) => {
                self.media.set_levels(&levels);
                self.outdated |= !self.playing;
            }
            Command::Loop(range) => self.repeat = range,
        }
        Ok(())
    }

    fn report(&self) {
        (self.events)(Event::State {
            playing: self.playing,
            position: self.position,
            picture: self.shown_at,
        });
    }

    fn step_picture(&mut self, forward: bool) -> Result<(), String> {
        let from = self.shown_at;
        if forward {
            // Past the rounding of its own time, so the next one is found.
            return self.go_to(from + 2 * SECOND / 1000);
        }
        let mut back = self.media.interval;
        loop {
            self.go_to(from - back)?;
            // In a gap in the recording the picture before is further away.
            if self.shown_at < from || back > from {
                return Ok(());
            }
            back *= 2;
        }
    }

    fn go_to(&mut self, time: i64) -> Result<(), String> {
        let time = time.clamp(0, self.media.duration.max(0));
        self.ahead.clear();
        if let Some((at, picture)) = self.media.seek(time)? {
            (self.shown, self.shown_at) = (Some(picture), at);
        }
        self.show()?;
        self.position = time;
        self.speaker_origin = to_samples(time);
        (self.ended, self.outdated) = (false, false);
        if self.restart_speaker().is_err() {
            self.speaker = Speaker::silent();
            let _ = self.restart_speaker();
        }
        self.report();
        Ok(())
    }

    fn restart_speaker(&mut self) -> windows::core::Result<()> {
        self.speaker.reset()?;
        if self.playing {
            self.feed_speaker()?;
            self.speaker.start()?;
        }
        Ok(())
    }

    /// The output went away: continue at the same position on the new default one.
    fn replace_speaker(&mut self) -> Result<(), String> {
        self.output_failures += 1;
        self.speaker = if self.output_failures < OUTPUT_FAILURES {
            Speaker::open()
        } else {
            Speaker::silent()
        };
        self.go_to(self.position)
    }

    fn feed_speaker(&mut self) -> windows::core::Result<()> {
        let free = self.speaker.free()?;
        self.media.load_sound(free as i64);
        let ready = self.media.sound_ready();
        let samples = self.media.mix.take(free, ready);
        self.speaker.write(&samples, self.volume)
    }

    fn step(&mut self) -> windows::core::Result<()> {
        self.feed_speaker()?;
        self.position = to_time(self.speaker_origin + self.speaker.played()?);
        // Pictures that are late are decoded but never drawn, so the picture cannot fall behind the
        // sound however slow drawing is.
        let mut due = None;
        loop {
            while self
                .ahead
                .front()
                .is_some_and(|(time, _)| *time <= self.position)
            {
                due = self.ahead.pop_front();
            }
            if self.ahead.len() >= FRAMES_AHEAD {
                break;
            }
            let Some(picture) = self.media.next_picture() else {
                break;
            };
            let in_time = picture.0 > self.position;
            self.ahead.push_back(picture);
            // One at a time, so sound and commands are not kept waiting.
            if in_time {
                break;
            }
        }
        if let Some((at, picture)) = due {
            (self.shown, self.shown_at) = (Some(picture), at);
            // Only fails for a picture format FFmpeg cannot convert; `go_to` reported that.
            let _ = self.show();
        }
        if self.finished() && self.repeat.is_none() {
            self.speaker.stop()?;
            (self.playing, self.ended) = (false, true);
            self.position = self.position.max(self.media.duration);
            self.report();
        }
        Ok(())
    }

    /// Everything was shown and heard.
    fn finished(&self) -> bool {
        let heard = self.position >= to_time(self.media.mix.start);
        self.media.flushed && self.ahead.is_empty() && heard
    }

    /// Hands the current picture to the UI at the size of the view.
    fn show(&mut self) -> Result<(), String> {
        let Some(picture) = &self.shown else {
            return Ok(());
        };
        let (width, height) = fit((picture.width(), picture.height()), self.view);
        if width == 0 {
            return Ok(());
        }
        let scaled = if self.media.hdr {
            let tone = match self.tone.take() {
                Some(tone) if tone.size() == (width, height) => tone,
                _ => ToneMap::new((width, height), format::Pixel::RGB24, worker_threads())?,
            };
            self.tone.insert(tone).run(picture)?
        } else {
            let conversion = Conversion {
                from: (picture.format(), picture.width(), picture.height()),
                to: (format::Pixel::RGB24, width, height),
                colors: (picture.color_space(), picture.color_range()),
            };
            let scaler = match self.scaler.take() {
                Some(scaler) if scaler.conversion == conversion => scaler,
                _ => Scaler::new(conversion, ffi::SWS_BILINEAR, worker_threads())?,
            };
            self.scaler.insert(scaler).run(picture)?
        };
        let mut pixels = self.shared.lock().unwrap().reuse(width, height);
        let row = width as usize * 3;
        for (target, source) in pixels
            .make_mut_bytes()
            .chunks_exact_mut(row)
            .zip(scaled.data(0).chunks(scaled.stride(0)))
        {
            target.copy_from_slice(&source[..row]);
        }
        // A UI that is behind gets only the newest picture.
        let mut shared = self.shared.lock().unwrap();
        let unseen = shared.latest.replace(pixels);
        let waiting = unseen.is_some();
        shared.used.extend(unseen);
        drop(shared);
        if !waiting {
            (self.events)(Event::Picture);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq)]
pub struct Conversion {
    pub from: (format::Pixel, u32, u32),
    pub to: (format::Pixel, u32, u32),
    /// Of `from`. YUV is made in the same space, limited range.
    pub colors: (color::Space, color::Range),
}

/// FFmpeg's scaler on several threads, which `ffmpeg_next::software::scaling` cannot do. One thread
/// needs 33 ms for a 4K picture in a large window, two pictures' time at 60 fps.
pub struct Scaler {
    context: *mut ffi::SwsContext,
    conversion: Conversion,
    output: frame::Video,
}

impl Scaler {
    pub fn new(conversion: Conversion, flags: i32, threads: usize) -> Result<Self, String> {
        let context = unsafe { ffi::sws_alloc_context() };
        if context.is_null() {
            return Err("Out of memory.".into());
        }
        let (to_format, width, height) = conversion.to;
        let scaler = Self {
            context,
            conversion,
            output: frame::Video::new(to_format, width, height),
        };
        let (format, from_width, from_height) = conversion.from;
        let pixel = |format: format::Pixel| ffi::AVPixelFormat::from(format) as i64;
        for (name, value) in [
            (c"srcw", i64::from(from_width)),
            (c"srch", i64::from(from_height)),
            (c"src_format", pixel(format)),
            (c"dstw", i64::from(width)),
            (c"dsth", i64::from(height)),
            (c"dst_format", pixel(to_format)),
            (c"sws_flags", i64::from(flags)),
            (c"threads", threads as i64),
        ] {
            check(unsafe { ffi::av_opt_set_int(context.cast(), name.as_ptr(), value, 0) })?;
        }
        // Latch records BT.709 without tagging it; FFmpeg would assume BT.601 and shift the colours.
        let (space, range) = conversion.colors;
        let matrix = match space {
            color::Space::BT470BG | color::Space::SMPTE170M => ffi::SWS_CS_ITU601,
            color::Space::BT2020NCL | color::Space::BT2020CL => ffi::SWS_CS_BT2020,
            _ => ffi::SWS_CS_ITU709,
        };
        let full_range = i32::from(range == color::Range::JPEG);
        let to_full = i32::from(to_format == format::Pixel::RGB24);
        unsafe {
            check(ffi::sws_init_context(
                context,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            ))?;
            let matrix = ffi::sws_getCoefficients(matrix as i32);
            let one = 1 << 16;
            ffi::sws_setColorspaceDetails(
                context, matrix, full_range, matrix, to_full, 0, one, one,
            );
        }
        Ok(scaler)
    }

    /// `picture` must have the format and size of the conversion. The result is overwritten by the next call
    /// unless something else still refers to it.
    pub fn run(&mut self, picture: &frame::Video) -> Result<&mut frame::Video, String> {
        own(&mut self.output, self.conversion.to);
        check(unsafe {
            ffi::sws_scale_frame(self.context, self.output.as_mut_ptr(), picture.as_ptr())
        })?;
        Ok(&mut self.output)
    }
}

impl Drop for Scaler {
    fn drop(&mut self) {
        unsafe { ffi::sws_freeContext(self.context) };
    }
}

/// New memory for a frame that something else took or still refers to.
pub fn own(picture: &mut frame::Video, (format, width, height): (format::Pixel, u32, u32)) {
    // SAFETY: the frame is alive.
    if unsafe { ffi::av_frame_is_writable(picture.as_mut_ptr()) } <= 0 {
        *picture = frame::Video::new(format, width, height);
    }
}

fn check(code: i32) -> Result<(), String> {
    if code < 0 {
        return Err(ffmpeg::Error::from(code).to_string());
    }
    Ok(())
}

/// Half the processors, so a game or the desktop keeps the rest.
pub fn worker_threads() -> usize {
    std::thread::available_parallelism()
        .map_or(4, |count| count.get() / 2)
        .clamp(2, 8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_keep_their_shape() {
        assert_eq!(fit((3840, 2160), (1000, 1000)), (1000, 563));
        assert_eq!(fit((3440, 1440), (640, 200)), (478, 200));
        assert_eq!(fit((1920, 1080), (0, 500)), (0, 0));
    }

    #[test]
    fn tracks_are_summed_and_wait_for_each_other() {
        let mut mix = Mix::new(2);
        mix.add(0, 0, &[[0.25; 2]; 1000]);
        assert_eq!(mix.ready(1000, false), 1000 - TRACK_LAG);
        mix.add(1, 0, &[[0.5; 2]; 600]);
        assert_eq!(mix.ready(1000, false), 600);
        assert_eq!(mix.take(5000, 600), vec![[0.75; 2]; 600]);
        // Rounded container times neither overlap nor leave holes.
        mix.add(1, 612, &[[0.5; 2]; 400]);
        assert_eq!(mix.take(5000, mix.ready(1000, false)), vec![[0.75; 2]; 400]);
        // The second track is lost: the first goes on alone, then silence to the end.
        mix.add(0, 1000, &[[0.25; 2]; 10]);
        assert_eq!(mix.ready(1020, true), 1020);
        let end = mix.take(5000, 1020);
        assert_eq!((end[9], end[10], end.len()), ([0.25; 2], [0.0; 2], 20));
    }

    #[test]
    fn a_seek_drops_earlier_sound_and_a_gap_stays_silent() {
        let mut mix = Mix::new(1);
        mix.reset(100);
        mix.add(0, 0, &[[1.0; 2]; 50]);
        mix.add(0, 50, &[[1.0; 2]; 100]);
        mix.add(0, 5150, &[[1.0; 2]; 10]);
        let taken = mix.take(10_000, mix.ready(5160, true));
        assert_eq!(taken.len(), 5060);
        assert_eq!(taken.iter().filter(|s| s[0] == 1.0).count(), 60);
        assert_eq!(
            (taken[49], taken[50], taken[5050]),
            ([1.0; 2], [0.0; 2], [1.0; 2])
        );
    }

    #[test]
    fn a_new_level_applies_to_sound_that_was_already_read() {
        let mut mix = Mix::new(2);
        mix.add(0, 0, &[[0.25; 2]; 1000]);
        mix.add(1, 0, &[[0.5; 2]; 1000]);
        assert_eq!(mix.take(100, 1000), vec![[0.75; 2]; 100]);
        mix.levels = vec![2.0, 0.0];
        assert_eq!(mix.take(100, 1000), vec![[0.5; 2]; 100]);
        // Kept when playback goes on elsewhere; a muted track still keeps its place.
        mix.reset(5000);
        mix.add(0, 5000, &[[0.25; 2]; 10]);
        assert_eq!(mix.ready(5010, false), 5010 - TRACK_LAG);
        mix.add(1, 5000, &[[0.5; 2]; 10]);
        assert_eq!(mix.take(100, 5010), vec![[0.5; 2]; 10]);
    }

    #[test]
    fn levels_follow_the_order_of_the_file_and_last_over_seeks() {
        let path = sample("levels");
        let media = Media::open(&path).unwrap();
        assert_eq!(media.names, ["Game", ""]);
        let mut playback = Playback::new(media, Arc::default(), &|_| {});
        playback.speaker = Speaker::silent();
        let mut seek = None;
        playback.apply(Command::Pause, &mut seek).unwrap();
        playback.go_to(500_000).unwrap();
        let mut peaks = |playback: &mut Playback, levels: Option<&[f32]>| {
            if let Some(levels) = levels {
                let levels = Command::Levels(levels.to_vec());
                playback.apply(levels, &mut seek).unwrap();
            }
            playback.media.load_sound(RATE / 10);
            let ready = playback.media.sound_ready();
            let sound = playback.media.mix.take(RATE as usize / 10, ready);
            [0, 1].map(|side| sound.iter().fold(0.0f32, |peak, s| peak.max(s[side].abs())))
        };
        let [left, right] = peaks(&mut playback, None);
        let near = |peak: f32, wanted: f32| (peak - wanted).abs() < 0.01;
        assert!(near(left, right) && left > 0.2, "{left} {right}");
        let [quiet, silent] = peaks(&mut playback, Some(&[0.5, 0.0]));
        assert!(near(quiet, left / 2.0) && silent == 0.0, "{quiet} {silent}");
        playback.go_to(1_000_000).unwrap();
        let [quiet, silent] = peaks(&mut playback, None);
        assert!(near(quiet, left / 2.0) && silent == 0.0, "{quiet} {silent}");
        // A track that is not in the list is unchanged.
        let [loud, same] = peaks(&mut playback, Some(&[2.0]));
        assert!(near(loud, left * 2.0) && near(same, right), "{loud} {same}");
        // The sound that waits in the speaker is replaced when playback goes on.
        assert_eq!(seek, None);
        playback.apply(Command::Toggle, &mut seek).unwrap();
        assert_eq!(seek, Some(1_000_000));
        drop(playback);
        std::fs::remove_file(path).unwrap();
    }

    /// Red for one second, then blue, BT.709 without tags, with a left and a right tone as two tracks.
    fn sample(name: &str) -> PathBuf {
        sample_as(name, "libx264")
    }

    fn sample_as(name: &str, encoder: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!("latch-{name}-{}.mkv", std::process::id()));
        let made = std::process::Command::new("ffmpeg")
            .args("-v error -y -f lavfi -i color=red:s=320x180:r=60:d=1 -f lavfi -i color=blue:s=320x180:r=60:d=1".split(' '))
            .args("-f lavfi -i aevalsrc=0.3*sin(2764*t)|0:s=48000:d=2 -f lavfi -i aevalsrc=0|0.3*sin(2764*t):s=48000:d=2".split(' '))
            .args(["-filter_complex", "[0][1]concat,scale=out_color_matrix=bt709:out_range=tv,format=yuv420p,setparams=colorspace=unknown:range=unknown[v]"])
            .args(["-c:v", encoder])
            .args("-map [v] -map 2 -map 3 -g 120 -bf 0 -c:a aac -metadata:s:a:0 title=Game".split(' '))
            .arg(&path)
            .status()
            .expect("ffmpeg.exe is on PATH after `. tools\\env.ps1`");
        assert!(made.success());
        path
    }

    #[test]
    fn hevc_and_av1_give_the_same_pictures_from_the_card_and_in_software() {
        use crate::trim::tests;
        for encoder in ["hevc_nvenc", "av1_nvenc"] {
            let encoder_options = format!("-c:v {encoder} -preset p4 -tune ll -b:v 4M");
            let path = tests::sample(&format!("play-{encoder}"), &encoder_options);
            // Times in ms and luma, in the order of the file.
            let expected = tests::pictures(&path);
            assert_eq!(expected.len(), 360);
            let same = |(time, picture): &(i64, frame::Video), index: usize| {
                let width = picture.width() as usize;
                let rows = picture.data(0).chunks(picture.stride(0)).take(360);
                let luma: Vec<u8> = rows.flat_map(|row| &row[..width]).copied().collect();
                assert_eq!(time / 1000, expected[index].0, "{encoder}");
                assert!(luma == expected[index].1, "{encoder}: picture {index}");
            };
            let mut media = Media::open(&path).unwrap();
            assert!(media.on_card);
            // Forwards, backwards, on and beside key pictures, and the last ones.
            for index in [0, 119, 120, 121, 300, 60, 359, 358, 1] {
                let found = media.seek(expected[index].0 * 1000).unwrap().unwrap();
                same(&found, index);
                if let Some(next) = expected.get(index + 1) {
                    assert_eq!(media.next_picture().unwrap().0 / 1000, next.0);
                }
            }
            let mut picture = media.seek(0).unwrap();
            for index in 0..expected.len() {
                same(&picture.expect("a picture is missing"), index);
                picture = media.next_picture();
            }
            assert!(picture.is_none());
            // The card fails while it plays: software goes on with the next picture.
            let other = tests::sample(&format!("play-{encoder}-other"), tests::NVENC);
            same(&media.seek(expected[150].0 * 1000).unwrap().unwrap(), 150);
            media.video = Media::open(&other).unwrap().video;
            for index in 151..250 {
                same(&media.next_picture().unwrap(), index);
            }
            assert!(!media.on_card);
            // At a seek too, without reading the rest of the file.
            media = Media::open(&path).unwrap();
            media.video = Media::open(&other).unwrap().video;
            same(&media.seek(0).unwrap().unwrap(), 0);
            assert!(!media.on_card && !media.at_end);
            let found = media.seek(expected[200].0 * 1000).unwrap().unwrap();
            assert!(!media.on_card);
            same(&found, 200);
            drop(media);
            for file in [path, other] {
                std::fs::remove_dir_all(file.parent().unwrap()).unwrap();
            }
        }
    }

    #[test]
    fn hdr_is_shown_as_sdr_from_the_card_and_in_software() {
        use crate::tonemap::tests::{COLORS, HDR10, PATCH, assert_shown, file};
        for encoder in ["hevc_nvenc", "av1_nvenc"] {
            let path = file(&format!("play-hdr-{encoder}"), encoder, HDR10);
            let mut shown = Vec::new();
            for software in [false, true] {
                let mut media = Media::open(&path).unwrap();
                assert!(media.hdr && media.on_card, "{encoder}");
                if software {
                    media.use_software().unwrap();
                }
                let mut playback = Playback::new(media, Arc::default(), &|_| {});
                playback.speaker = Speaker::silent();
                playback.go_to(1_500_000).unwrap();
                for scale in [1, 2] {
                    let width = COLORS.len() * PATCH / scale;
                    let size = Command::Size(width as u32, 1000);
                    playback.apply(size, &mut None).unwrap();
                    let picture = playback.shared.lock().unwrap().latest.take().unwrap();
                    let what = format!("{encoder}, software {software}");
                    assert_shown(picture.as_bytes(), width, scale, 3.0, &what);
                    shown.push(picture);
                }
                assert_eq!(playback.media.on_card, !software);
            }
            for scale in 0..2 {
                assert!(
                    shown[scale].as_bytes() == shown[scale + 2].as_bytes(),
                    "{encoder}"
                );
            }
            std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn ten_bits_without_pq_are_shown_unchanged() {
        use crate::tonemap::tests::{COLORS, PATCH, file};
        for (name, tags) in [
            (
                "sdr",
                "range=tv:color_primaries=bt2020:color_trc=bt2020-10:colorspace=bt2020nc",
            ),
            (
                "hlg",
                "range=tv:color_primaries=bt2020:color_trc=arib-std-b67:colorspace=bt2020nc",
            ),
        ] {
            let path = file(&format!("play-10-{name}"), "hevc_nvenc", tags);
            let media = Media::open(&path).unwrap();
            assert!(!media.hdr && media.on_card);
            let mut playback = Playback::new(media, Arc::default(), &|_| {});
            playback.speaker = Speaker::silent();
            playback.go_to(0).unwrap();
            let width = COLORS.len() * PATCH;
            let size = Command::Size(width as u32, 1000);
            playback.apply(size, &mut None).unwrap();
            let picture = playback.shared.lock().unwrap().latest.take().unwrap();
            for (index, color) in COLORS.iter().enumerate() {
                let found = picture.as_slice()[(PATCH * 3) * width + index * PATCH + PATCH / 2];
                let near = [found.r, found.g, found.b]
                    .iter()
                    .zip(color)
                    .all(|(a, b)| (f32::from(*a) - b * 255.0).abs() <= 4.0);
                assert!(near, "{name}, {color:?}: {found:?}");
            }
            drop(playback);
            std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }
    }

    /// Prints how fast recordings are decoded, and the processor's work for it: `LATCH_PLAY=file;file`.
    #[test]
    #[ignore = "needs recordings"]
    fn measure() {
        use windows::Win32::Foundation::FILETIME;
        use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};
        let used = || {
            let mut times = [FILETIME::default(); 4];
            let [created, ended, kernel, user] = &mut times;
            unsafe { GetProcessTimes(GetCurrentProcess(), created, ended, kernel, user) }.unwrap();
            let seconds = |time: FILETIME| {
                ((u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime)) as f64
                    / 1e7
            };
            seconds(times[2]) + seconds(times[3])
        };
        for path in std::env::var("LATCH_PLAY").unwrap().split(';') {
            for software in [true, false] {
                let opening = Instant::now();
                let mut media = Media::open(Path::new(path)).unwrap();
                if software {
                    let stream = media.input.stream(media.video_stream).unwrap();
                    media.video = software_decoder(&stream).unwrap();
                    media.on_card = false;
                } else if !media.on_card {
                    continue;
                }
                let mut picture = media.seek(0).unwrap();
                let opened = opening.elapsed();
                for size in [None, Some((2560, 1440)), Some((3840, 2160))] {
                    let shared = Arc::<Mutex<Shared>>::default();
                    let mut playback = Playback::new(media, shared.clone(), &|_| {});
                    playback.view = size.unwrap_or_default();
                    let (start, before, mut count) = (Instant::now(), used(), 0);
                    while let Some((_, decoded)) = picture {
                        count += 1;
                        playback.shown = Some(decoded);
                        playback.show().unwrap();
                        let mut shared = shared.lock().unwrap();
                        let shown = shared.latest.take();
                        shared.used.extend(shown);
                        drop(shared);
                        picture = playback.media.next_picture();
                    }
                    let (took, work) = (start.elapsed().as_secs_f64(), used() - before);
                    println!(
                        "{path} software {software} shown {size:?}: {count} pictures, {:.0} per second, {:.2} cores at 60 fps",
                        f64::from(count) / took,
                        work / f64::from(count) * 60.0
                    );
                    media = playback.media;
                    picture = media.seek(0).unwrap();
                }
                let seeking = Instant::now();
                media.seek(3_950_000).unwrap();
                println!(
                    "  opened in {opened:.0?}, longest seek {:.0?}",
                    seeking.elapsed()
                );
            }
        }
    }

    #[test]
    fn a_file_is_decoded_with_both_tracks_and_exact_seeks() {
        let path = sample("decode");
        let mut media = Media::open(&path).unwrap();
        assert_eq!(media.tracks.len(), 2);
        assert!((media.duration - 2 * SECOND).abs() < SECOND / 10);
        let (time, _) = media.seek(1_500_000).unwrap().unwrap();
        assert!((time - 1_500_000).abs() < 9_000, "{time}");
        media.load_sound(RATE / 4);
        let ready = media.sound_ready();
        let sound = media.mix.take(RATE as usize / 4, ready);
        assert_eq!(sound.len(), RATE as usize / 4);
        for side in 0..2 {
            let peak = sound.iter().fold(0.0f32, |peak, s| peak.max(s[side].abs()));
            assert!((0.2..0.4).contains(&peak), "side {side}: {peak}");
        }
        // The end is the last picture, not an error.
        let (time, _) = media.seek(media.duration).unwrap().unwrap();
        assert!(time > 1_900_000, "{time}");
        let mut count = 0;
        let mut picture = media.seek(0).unwrap();
        while picture.is_some() {
            count += 1;
            picture = media.next_picture();
        }
        assert_eq!(count, 120);
        drop(media);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn stepping_shows_every_picture_in_both_directions() {
        for encoder in ["libx264", "hevc_nvenc", "av1_nvenc"] {
            let path = sample_as("step", encoder);
            let media = Media::open(&path).unwrap();
            let mut playback = Playback::new(media, Arc::default(), &|_| {});
            playback.speaker = Speaker::silent();
            let mut step = |forward| {
                playback.apply(Command::Step(forward), &mut None).unwrap();
                assert!(!playback.playing);
                playback.shown_at / 1000
            };
            // 60 fps in the milliseconds of MKV.
            let forward: Vec<_> = (0..5).map(|_| step(true)).collect();
            assert_eq!(forward, [17, 33, 50, 67, 83], "{encoder}");
            let back: Vec<_> = (0..6).map(|_| step(false)).collect();
            assert_eq!(back, [67, 50, 33, 17, 0, 0], "{encoder}");
            // The colours change after one second.
            playback.apply(Command::Size(160, 90), &mut None).unwrap();
            for (time, colour) in [(983_000, [255, 0, 0]), (1_000_000, [0, 0, 255])] {
                playback.go_to(time).unwrap();
                let shown = playback.shared.lock().unwrap().latest.take().unwrap();
                let middle = shown.as_slice()[45 * 160 + 80];
                let found = [middle.r, middle.g, middle.b];
                let near = found.iter().zip(colour).all(|(a, b)| a.abs_diff(b) < 6);
                assert!(near, "{encoder} at {time}: {found:?}");
            }
            drop(playback);
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn slow_drawing_skips_pictures_instead_of_falling_behind_the_sound() {
        let path = sample("slow");
        let media = Media::open(&path).unwrap();
        let mut playback = Playback::new(media, Arc::default(), &|_| {});
        playback.speaker = Speaker::silent();
        playback.go_to(0).unwrap();
        for _ in 0..10 {
            // As long as six pictures last.
            std::thread::sleep(Duration::from_millis(100));
            playback.step().unwrap();
            let next = playback.ahead.front().unwrap().0;
            assert!(next > playback.position, "{next} {}", playback.position);
        }
        assert!(playback.position > 900_000, "{}", playback.position);
        drop(playback);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn a_loop_plays_only_its_part_until_it_is_ended() {
        let path = sample("loop");
        // In the middle, and up to the end of the file.
        for (first, last) in [(500_000, 800_000), (1_700_000, 2_000_000)] {
            let media = Media::open(&path).unwrap();
            let shown = Mutex::new(Vec::new());
            let events = |event| {
                if let Event::State { position, .. } = event {
                    shown.lock().unwrap().push(position);
                }
            };
            let mut playback = Playback::new(media, Arc::default(), &events);
            playback.speaker = Speaker::silent();
            let (sender, commands) = channel();
            sender.send(Command::Loop(Some((first, last)))).unwrap();
            sender.send(Command::Seek(first)).unwrap();
            let end = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(1_500));
                drop(sender);
            });
            playback.run(&commands).unwrap();
            end.join().unwrap();
            let mut shown = shown.into_inner().unwrap();
            // On a busy machine a position can be reported twice.
            shown.dedup();
            // The first is the start of the file.
            let starts = shown.iter().filter(|position| **position == first).count();
            assert!((3..=5).contains(&starts), "{shown:?}");
            assert!(
                shown[1..]
                    .iter()
                    .all(|at| (first..last + 40_000).contains(at)),
                "{shown:?}"
            );
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn playback_runs_in_real_time_with_true_colours_and_can_restart() {
        let path = sample("play");
        let (sender, events) = channel();
        let player = Player::open(path.clone(), move |event| {
            let _ = sender.send(event);
        });
        player.send(Command::Volume(0.0));
        player.send(Command::Size(160, 160));
        let started = Instant::now();
        let mut colours = Vec::new();
        let wait_for_end = |colours: &mut Vec<[u8; 3]>| loop {
            match events.recv_timeout(Duration::from_secs(10)).unwrap() {
                Event::Picture => {
                    let picture = player.picture().unwrap();
                    assert_eq!((picture.width(), picture.height()), (160, 90));
                    let middle = picture.as_slice()[45 * 160 + 80];
                    colours.push([middle.r, middle.g, middle.b]);
                }
                Event::State {
                    playing: false,
                    position,
                    ..
                } => return position,
                Event::Failed(error) => panic!("{error}"),
                _ => {}
            }
        };
        let end = wait_for_end(&mut colours);
        let took = started.elapsed().as_secs_f64();
        assert!((1.8..3.0).contains(&took), "{took} s");
        assert!(end >= 1_900_000, "{end}");
        assert!(colours.len() > 60, "{} pictures", colours.len());
        let near = |a: [u8; 3], b: [u8; 3]| a.iter().zip(b).all(|(a, b)| a.abs_diff(b) < 6);
        assert!(near(colours[0], [255, 0, 0]), "{:?}", colours[0]);
        let last = *colours.last().unwrap();
        assert!(near(last, [0, 0, 255]), "{last:?}");
        // Playing again after the end starts over.
        colours.clear();
        player.send(Command::Toggle);
        assert!(wait_for_end(&mut colours) >= 1_900_000);
        assert!(near(colours[0], [255, 0, 0]));
        drop(player);
        while !matches!(
            events.recv_timeout(Duration::from_secs(5)).unwrap(),
            Event::Closed
        ) {}
        std::fs::remove_file(path).unwrap();
    }
}
