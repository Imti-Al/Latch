//! Saves an MP4 that keeps a size limit or has another picture size (ARCHITECTURE s8), and says before
//! what it will be like. If a copy is small enough it is used. Else
//! the pictures are decoded, made smaller and encoded again without leaving the graphics card, and once
//! more with a corrected quality level or picture size when the result shows that it is needed. HDR
//! recordings become SDR on the way (`tonemap.rs`), in normal memory.

use std::path::Path;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicBool, Ordering};

use ffmpeg_next as ffmpeg;
use ffmpeg_next::{
    Dictionary, Packet, Rational, codec, color, decoder, encoder, ffi, filter, format, frame, media,
};

use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};

use crate::player::{Track, micros, text, worker_threads};
use crate::preview::{SharedInput, open_shared};
use crate::speaker::RATE;
use crate::tonemap::{ToneMaps, is_hdr};
use crate::trim::{
    CANCELLED, MERGED_BIT_RATE, Merge, Mp4, NO_END, ROUNDING, SECOND, TOO_LARGE, Target, audible,
    cannot_write, picture_interval, tags, write,
};

/// Up to this average quantiser a picture with this short side looks better than the next smaller one;
/// above it blocks cost more than the lost detail. The smallest size has no limit. From
/// a study of 20 scenes at 0.2 to 65 Mbps, VMAF as seen on 1080p and 4K screens; 1080 is one higher than the fit after blind pairs.
/// Pictures over 1440 use its limit: 4K was measured, and any limit from 23 to 36 is equally good there.
const MAX_QP: [(u32, f64); 3] = [(1440, 33.0), (1080, 38.0), (720, 43.0)];
/// Above this blocks are plain to see at any size.
const POOR_QP: f64 = 41.0;
/// The encoder is aimed at a file size by its constant quality level, which takes fractions. Asked for a
/// bit rate it makes the same file for a wide range of rates and then one that is 30 % larger.
/// Better levels than the first are not visible, so the file may stay smaller than the limit; the
/// second is the encoder's last.
const LEVELS: (f64, f64) = (20.0, 51.0);
/// The files get smaller by this factor (its logarithm) for every level: 0.10 to 0.13 in the median,
/// 0.06 to 0.21 in single scenes.
const PER_LEVEL: f64 = 0.12;
/// How much the level and the quantiser rise for the same file size when the number of pixels doubles.
const PIXELS: f64 = 4.5;
/// The average quantiser of pictures that are only made smaller, without a size limit, by their short side.
/// Four below the values at which one of 20 scenes lost more than 6 VMAF points in its worst 5 % (`quality` in
/// the study): there a viewer saw the loss in every blind pair. A quantiser fits calm and fast scenes alike;
/// the constant quality level for the same loss differs by 15.
/// shortcut: smaller pictures use the last one, measure 480 if someone shares files of that size.
const GOOD_QP: [(u32, f64); 3] = [(1440, 22.0), (1080, 20.0), (720, 19.0)];
/// The best constant quality level used for that; fast scenes need it.
const GOOD_LEVEL: f64 = 17.0;
/// Without a size limit the pictures get at most this share of the recording's bit rate, so that the file with its
/// sound stays smaller than the recording.
const SMALLER: f64 = 0.9;
/// The same for H.264 in the recording's own size, made from a format that needs fewer bits.
const CONVERTED: f64 = 1.5;
/// NVENC takes no larger H.264 pictures.
const H264_LARGEST: i32 = 4096;
/// `PIXELS` is wrong by up to this for calm scenes: a larger size this close to its limit is tried.
const NEARLY: f64 = 3.0;
/// Latch records this for every audio track.
const RECORDED_BIT_RATE: f64 = 128e3;
/// The expected result is found by encoding pieces of a second: one for every 15 s, within these.
const PIECES: (i64, i64) = (8, 16);
/// Time between key pictures.
const KEY_INTERVAL: i64 = 5 * SECOND;
/// Share of the room to aim for: a corrected pass misses it by a few percent.
const AIM: f64 = 0.96;
/// A result with less than this share of the limit is made again with more bits.
const FULL_ENOUGH: f64 = 0.9;
const PASSES: u32 = 6;
/// A pass over this many times the limit stops. Below that it is finished, as only a whole pass shows its
/// real size: the scenes at the start can be much calmer than the rest.
const HOPELESS: f64 = 1.5;
/// Short side of the pictures; the recording's own size comes first.
const SIZES: [u32; 4] = [1440, 1080, 720, 480];

pub struct Shrink<'a> {
    pub source: &'a Path,
    pub part: &'a Path,
    /// The parts to save, or none for the whole recording. `run` takes at most one: several are joined
    /// before.
    pub ranges: &'a [(i64, i64)],
    /// With a size limit, a fixed picture size or both.
    pub options: Mp4,
    /// How loud each audio track is, see `player::level`. Muted ones are left out.
    pub levels: &'a [f32],
    pub cancelled: &'a AtomicBool,
}

/// What an export will be like.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Expected {
    /// An estimate, or the limit if that decides.
    pub bytes: u64,
    pub picture: (u32, u32),
    /// The pictures are not encoded again.
    pub copied: bool,
    /// Blocks will be visible.
    pub poor: bool,
}

/// What a few pieces of the recording showed.
struct Sample {
    /// Bytes per picture, as in the whole file with its fewer first pictures.
    bytes: f64,
    qp: f64,
}

/// What to encode with.
struct Aim {
    /// Index of the picture size.
    size: usize,
    level: f64,
    /// The average quantiser and bytes per picture to expect.
    qp: f64,
    bytes: f64,
}

/// What one pass showed.
struct Pass {
    /// Bytes of the file; if it was given up for being too large, what it would have been.
    size: f64,
    complete: bool,
    qp: f64,
}

/// An audio track of the new file, ready to be written.
struct Sound {
    /// `None` for a copied track.
    merge: Option<Merge>,
    parameters: codec::Parameters,
    metadata: Dictionary<'static>,
    disposition: i32,
    packets: Vec<Packet>,
    base: Rational,
}

/// The part to save.
struct Part {
    /// Time of the first picture, and of the last with some tolerance, as in the file.
    begin: i64,
    last: i64,
    /// How long it is shown.
    length: i64,
    pictures: usize,
    sound: Vec<Sound>,
}

/// Whether an export can turn it into H.264: the formats Latch records besides it, 10 bits only as HDR.
pub fn convertible(video: &format::stream::Stream) -> bool {
    let parameters = video.parameters();
    let format = match is_hdr(&parameters) {
        true => ffi::AVPixelFormat::AV_PIX_FMT_YUV420P10LE,
        false => ffi::AVPixelFormat::AV_PIX_FMT_YUV420P,
    };
    // SAFETY: the parameters belong to the open input.
    let raw = unsafe { &*parameters.as_ptr() };
    matches!(parameters.id(), codec::Id::HEVC | codec::Id::AV1)
        && raw.format == format as i32
        && raw.width.max(raw.height) <= H264_LARGEST
}

/// Whether a copy will not do, however small, because the pictures become H.264 or HDR becomes SDR. SDR that
/// cannot be converted is copied; HDR would show wrong colours.
pub fn converts(source: &Path, options: &Mp4) -> Result<bool, String> {
    let input = open(source)?;
    let video = best_video(&input)?;
    let hdr = is_hdr(&video.parameters());
    // Whether HDR becomes SDR must not depend on how large the file happens to be.
    if !options.h264 && !(hdr && (options.limit.is_some() || options.picture.is_some())) {
        return Ok(false);
    }
    let possible = convertible(&video) && decoder(&video).is_ok();
    if hdr && !possible {
        return Err(
            "This HDR recording cannot be converted here. Choose the original instead.".into(),
        );
    }
    Ok(possible)
}

impl Shrink<'_> {
    /// Returns the picture size, or `None` if a copy was small enough.
    pub fn run(&self, progress: &mut dyn FnMut(f32)) -> Result<Option<(u32, u32)>, String> {
        let limit = self.options.limit;
        // Every pass opens the file again, so nobody may rename or delete it meanwhile.
        let _kept = format::input(self.source).map_err(text)?;
        let input = open(self.source)?;
        let sizes = self.sizes(&input)?;
        let may_copy = self.may_copy(&input)?;
        if let Some(limit) = limit
            && may_copy
            && self.fits_as_a_copy(limit)?
        {
            return Ok(None);
        }
        let most = self.recorded_rate(&input)?;
        let part = self.part(input)?;
        let sound: usize = part.sound.iter().flat_map(|s| &s.packets).map(cost).sum();
        // The rest of the file: its index.
        let fixed = (sound + part.pictures * 20 + 8192) as f64;
        let Some(limit) = limit else {
            let most = most * self.share();
            let level = self.good_level(sizes[0], most)?.level;
            self.pass(&part, sizes[0], (level, most), fixed, progress)?;
            return Ok(Some(sizes[0]));
        };
        let room = limit as f64 - fixed;
        let seconds = part.length as f64 / SECOND as f64;
        let wanted = aim(limit, fixed, seconds)? / 8.0 * seconds / part.pictures as f64;
        let expected = self.options.expected;
        let expected = sizes.iter().position(|size| Some(*size) == expected);
        let first = expected.unwrap_or_else(|| first_size(&sizes, wanted * 8.0));
        let Aim {
            mut size,
            mut level,
            ..
        } = self.search(&sizes, first, wanted, most)?;
        let mut raised = false;
        // Level and size of the last whole pass with this picture size.
        let mut before: Option<(f64, f64)> = None;
        for number in 0..PASSES {
            let done = 1.0 - 0.5f32.powi(number as i32);
            let mut share = |share: f32| progress(done + share * (1.0 - done) / 2.0);
            let pass = self.pass(&part, sizes[size], (level, most), fixed, &mut share)?;
            let used = (pass.size - fixed).max(1.0) / room;
            if pass.complete && pass.size <= limit as f64 {
                let full = pass.size >= FULL_ENOUGH * limit as f64;
                if full || raised || level <= LEVELS.0 || number + 1 == PASSES {
                    return Ok(Some(sizes[size]));
                }
                raised = true;
            }
            let per_level = match before {
                Some((other, size)) if pass.complete && (other - level).abs() > 0.1 => {
                    ((size / used).ln() / (level - other)).clamp(0.05, 0.25)
                }
                _ => PER_LEVEL,
            };
            let missing = (used / AIM).ln() / per_level;
            before = pass.complete.then_some((level, used));
            // The samples chose the size. It is only made smaller, if they were too optimistic.
            let smaller = better_size(&sizes, size, pass.qp + missing).max(size);
            let least = level >= LEVELS.1 && missing > 0.0;
            if smaller > size || least && size + 1 < sizes.len() {
                let next = smaller.max(size + 1);
                level += missing - PIXELS * doublings(sizes[next], sizes[size]).abs();
                (size, raised, before) = (next, false, None);
            } else if least {
                break;
            } else {
                level += missing;
            }
            level = level.clamp(LEVELS.0, LEVELS.1);
        }
        Err(too_long(limit))
    }

    /// Says what `run`, or a plain copy without a limit and a picture size, will give. Reads little of
    /// the file and writes nothing.
    pub fn expect(&self) -> Result<Expected, String> {
        let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
        let input = open(self.source)?;
        let video = best_video(&input)?;
        let interval = picture_interval(video.avg_frame_rate());
        let length = self.length(&input, interval);
        let seconds = length as f64 / SECOND as f64;
        let pictures = length as f64 / interval.max(1) as f64;
        let audible = audible(&input, self.levels);
        let sizes = self.sizes(&input)?;
        let copy = self.copy_size(&input, seconds)?;
        let limit = self.options.limit;
        if self.may_copy(&input)? && limit.is_none_or(|limit| copy <= limit) {
            return Ok(Expected {
                bytes: copy,
                picture: sizes[0],
                copied: true,
                poor: false,
            });
        }
        let merged = self.options.merge_audio && audible.len() > 1;
        let tracks = if merged { 1 } else { audible.len() };
        let rate = self.sound_rate(length, tracks);
        let rates = audible.iter().take(tracks).map(|(_, level)| {
            // Then the track is copied.
            let copied = !merged && *level == 1.0;
            if copied {
                rate.min(RECORDED_BIT_RATE)
            } else {
                rate
            }
        });
        let sound = rates.sum::<f64>() / 8.0 * seconds;
        let fixed = sound + pictures * 20.0 + 8192.0;
        let Some(limit) = limit else {
            let most = self.recorded_rate(&input)? * self.share();
            let bytes = self.good_level(sizes[0], most)?.bytes;
            return Ok(Expected {
                bytes: (bytes * pictures + fixed) as u64,
                picture: sizes[0],
                copied: false,
                poor: false,
            });
        };
        let wanted = aim(limit, fixed, seconds)? / 8.0 * seconds / pictures;
        let first = first_size(&sizes, wanted * 8.0);
        let aim = self.search(&sizes, first, wanted, self.recorded_rate(&input)?)?;
        let bytes = match aim.level <= LEVELS.0 {
            true => limit.min((aim.bytes * pictures + fixed) as u64),
            false => limit,
        };
        Ok(Expected {
            bytes,
            picture: sizes[aim.size],
            copied: false,
            poor: aim.qp > POOR_QP,
        })
    }

    /// Finds the picture size and level for `wanted` bytes per picture with a few samples.
    fn search(
        &self,
        sizes: &[(u32, u32)],
        first: usize,
        wanted: f64,
        most: f64,
    ) -> Result<Aim, String> {
        let mut size = first;
        let mut level = 36.0;
        let mut resized = false;
        let mut tried = false;
        let mut samples = 0;
        loop {
            let sample = self.sample(sizes[size], level, most)?;
            samples += 1;
            let missing = (sample.bytes / wanted).ln() / PER_LEVEL;
            let next = (level + missing).clamp(LEVELS.0, LEVELS.1);
            let aim = Aim {
                size,
                level: next,
                qp: sample.qp + missing,
                bytes: sample.bytes * (PER_LEVEL * (level - next)).exp(),
            };
            let better = better_size(sizes, size, aim.qp);
            // A larger size only once, so that this ends.
            if samples < 6 && (better > size || better < size && !resized) {
                let change = PIXELS * doublings(sizes[better], sizes[size]);
                level = (level + missing + change).clamp(LEVELS.0, LEVELS.1);
                (size, resized) = (better, true);
            } else if samples < 6 && (next - level).abs() > 2.0 {
                level = next;
            } else if samples < 5 && !tried && nearly_fits_larger(sizes, size, aim.qp) {
                level = next + PIXELS * doublings(sizes[size - 1], sizes[size]);
                level = level.clamp(LEVELS.0, LEVELS.1);
                (size, resized, tried) = (size - 1, true, true);
            } else {
                return Ok(aim);
            }
        }
    }

    /// Finds the level that gives pictures of this size their `GOOD_QP`.
    fn good_level(&self, size: (u32, u32), most: f64) -> Result<Aim, String> {
        let good = for_size(&GOOD_QP, size);
        let mut level = good;
        let mut samples = 0;
        loop {
            let sample = self.sample(size, level, most)?;
            samples += 1;
            let next = (level + good - sample.qp).clamp(GOOD_LEVEL, LEVELS.1);
            if samples == 3 || (next - level).abs() < 1.0 {
                return Ok(Aim {
                    size: 0,
                    level: next,
                    qp: sample.qp + next - level,
                    bytes: sample.bytes * (PER_LEVEL * (level - next)).exp(),
                });
            }
            level = next;
        }
    }

    /// The picture sizes to choose from.
    fn sizes(&self, input: &format::context::Input) -> Result<Vec<(u32, u32)>, String> {
        Ok(match self.options.picture {
            Some(size) => vec![size],
            None => sizes(own_size(input)?),
        })
    }

    fn may_copy(&self, input: &format::context::Input) -> Result<bool, String> {
        let own = sizes(own_size(input)?)[0];
        let right = !converts(self.source, &self.options)?;
        Ok(right && self.options.picture.is_none_or(|size| size == own))
    }

    /// The largest bit rate without a size limit, as a share of the recording's.
    fn share(&self) -> f64 {
        match self.options.picture {
            Some(_) => SMALLER,
            None => CONVERTED,
        }
    }

    /// How long the parts are shown together.
    fn length(&self, input: &format::context::Input, interval: i64) -> i64 {
        match self.ranges {
            [] => input.duration().max(interval),
            ranges => ranges.iter().map(|(from, to)| to - from + interval).sum(),
        }
    }

    /// Bits per second of the whole recording.
    fn recorded_rate(&self, input: &format::context::Input) -> Result<f64, String> {
        let bytes = std::fs::metadata(self.source).map_err(text)?.len();
        let seconds = input.duration().max(ROUNDING) as f64 / SECOND as f64;
        Ok(bytes as f64 * 8.0 / seconds)
    }

    /// Bits per second for one audio track: together a tenth of the file, within what sounds good and
    /// what is worth it.
    fn sound_rate(&self, length: i64, tracks: usize) -> f64 {
        let limit = self
            .options
            .limit
            .map_or(f64::INFINITY, |limit| limit as f64);
        let share = limit * 8.0 * SECOND as f64 / length as f64 / 10.0;
        (share / tracks.max(1) as f64).clamp(64e3, 192e3)
    }

    /// About the size of a copy, from the places of its first and last picture in the file.
    fn copy_size(&self, input: &format::context::Input, seconds: f64) -> Result<u64, String> {
        let whole = std::fs::metadata(self.source).map_err(text)?.len();
        let mut size = whole as f64;
        if !self.ranges.is_empty() {
            let mut input = open(self.source)?;
            let video = best_video(&input)?;
            let (stream, base) = (video.index(), video.time_base());
            let bounds = self.bounds(&input);
            // Of the first picture from `time` on.
            let mut place = |time: i64| -> Result<f64, String> {
                go_to(&mut input, time)?;
                while let Some(packet) = read(&mut input)? {
                    self.check_cancelled()?;
                    let at = packet.dts().or(packet.pts()).unwrap_or(0);
                    if packet.stream() == stream && micros(at, base) >= time {
                        return Ok(packet.position().max(0) as f64);
                    }
                }
                Ok(whole as f64)
            };
            size = 0.0;
            for (first, last) in bounds {
                size += (-place(first)? + place(last)?).max(0.0);
            }
        }
        Ok((size + self.sound_change(input, seconds)).max(0.0) as u64)
    }

    /// By how many bytes the sound of a copy is larger than in the recording: tracks are left out, merged
    /// or encoded again with another level.
    fn sound_change(&self, input: &format::context::Input, seconds: f64) -> f64 {
        let audible = audible(input, self.levels);
        let encoded = match self.options.merge_audio && audible.len() > 1 {
            true => audible.len(),
            false => audible.iter().filter(|(_, level)| *level != 1.0).count(),
        };
        let new = match self.options.merge_audio {
            true => encoded.min(1),
            false => encoded,
        };
        let is_audio =
            |stream: &format::stream::Stream| stream.parameters().medium() == media::Type::Audio;
        let gone = input.streams().filter(is_audio).count() - audible.len() + encoded;
        let change = (new * MERGED_BIT_RATE) as f64 - gone as f64 * RECORDED_BIT_RATE;
        change / 8.0 * seconds
    }

    /// Encodes a few pieces from all over the part as if they were one short recording.
    fn sample(&self, size: (u32, u32), level: f64, most: f64) -> Result<Sample, String> {
        let mut input = open(self.source)?;
        let video = best_video(&input)?;
        let (stream, base) = (video.index(), video.time_base());
        let interval = picture_interval(video.avg_frame_rate());
        let mut decoder = decoder(&video)?;
        let mut parts = self.bounds(&input);
        for (first, last) in &mut parts {
            *last = (*last).min(*first + input.duration());
        }
        let length = parts.iter().map(|(first, last)| last - first).sum::<i64>();
        // A second around this place in the parts one after another, inside one of them.
        let piece = |mut place: i64| {
            for (first, last) in &parts {
                if place <= last - first {
                    let start = (first + place - SECOND / 2).min(last - SECOND).max(*first);
                    return (start, (start + SECOND).min(*last));
                }
                place -= last - first;
            }
            parts[parts.len() - 1]
        };
        let count = (length / (15 * SECOND)).clamp(PIECES.0, PIECES.1);
        let pieces: Vec<(i64, i64)> = match length > PIECES.0 * SECOND {
            true => (0..count)
                .map(|number| piece(length * (2 * number + 1) / (2 * count)))
                .collect(),
            false => parts.clone(),
        };
        let part = Part {
            begin: 0,
            last: 0,
            length,
            pictures: 0,
            sound: Vec::new(),
        };
        let mut encoding = Encoding {
            base,
            frame_rate: video.avg_frame_rate(),
            hdr: is_hdr(&video.parameters()),
            size,
            level,
            most,
            part: &part,
            path: None,
            stages: None,
            bytes: 0,
            sizes: Vec::new(),
            quantisers: 0.0,
            written: 0,
            sound: Vec::new(),
        };
        let mut picture = frame::Video::empty();
        let mut count = 0;
        let mut starts = Vec::new();
        for (from, to) in pieces {
            starts.push(from_micros(count * interval, base));
            go_to(&mut input, from)?;
            decoder.flush();
            'piece: loop {
                self.check_cancelled()?;
                let packet = read(&mut input)?;
                match &packet {
                    Some(packet) if packet.stream() != stream => continue,
                    Some(packet) => match decoder.send_packet(packet) {
                        Ok(()) | Err(ffmpeg::Error::InvalidData) => {}
                        Err(error) => {
                            return Err(format!("The recording cannot be decoded: {error}"));
                        }
                    },
                    None => decoder.send_eof().map_err(text)?,
                }
                while decoder.receive_frame(&mut picture).is_ok() {
                    let time = picture.timestamp().map_or(0, |time| micros(time, base));
                    if time > to {
                        break 'piece;
                    }
                    if time >= from {
                        encoding.add(&mut picture, from_micros(count * interval, base))?;
                        count += 1;
                    }
                }
                if packet.is_none() {
                    break;
                }
            }
        }
        encoding.finish()?;
        let written = encoding.written.max(1) as f64;
        // The first picture of a piece has no other to refer to and is large.
        let first = |(time, _): &&(i64, usize)| starts.contains(time);
        let large: usize = encoding.sizes.iter().filter(first).map(|s| s.1).sum();
        let others = (written - starts.len() as f64).max(1.0);
        let small = (encoding.bytes as f64 - large as f64) / others;
        let large = large as f64 / starts.len() as f64;
        Ok(Sample {
            bytes: small + (large - small) * interval as f64 / KEY_INTERVAL as f64,
            qp: encoding.quantisers / written,
        })
    }

    fn fits_as_a_copy(&self, limit: u64) -> Result<bool, String> {
        let whole = std::fs::metadata(self.source).map_err(text)?.len() as f64;
        let input = open(self.source)?;
        let duration = input.duration().max(1);
        let length = match self.ranges.first() {
            Some((first, last)) => (last - first).min(duration),
            None => duration,
        };
        let share = length as f64 / duration as f64;
        let change = self.sound_change(&input, length as f64 / SECOND as f64);
        // An estimate, as the bit rate varies; copying gives up at the limit, so trying costs little.
        if whole * share + change > 2.0 * limit as f64 {
            return Ok(false);
        }
        let target = Target::Mp4(self.options);
        match write(
            self.source,
            self.part,
            self.ranges,
            self.levels,
            target,
            |_| {},
            self.cancelled,
        ) {
            // Otherwise it would start before the mark.
            Ok(None) => {
                let size = std::fs::metadata(self.part).map_err(text)?.len();
                Ok(size <= limit)
            }
            Ok(Some(_)) => Ok(false),
            Err(error) if error == TOO_LARGE => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn check_cancelled(&self) -> Result<(), String> {
        match self.cancelled.load(Ordering::Relaxed) {
            true => Err(CANCELLED.into()),
            false => Ok(()),
        }
    }

    /// The first and last wanted picture of every part as times in the file.
    fn bounds(&self, input: &format::context::Input) -> Vec<(i64, i64)> {
        let origin = unsafe { (*input.as_ptr()).start_time }.max(0);
        let whole = [(0, NO_END)];
        let ranges = match self.ranges {
            [] => &whole,
            ranges => ranges,
        };
        let bounds =
            |(first, last): &(i64, i64)| (first + origin - ROUNDING, last + origin + ROUNDING);
        ranges.iter().map(bounds).collect()
    }

    /// Reads the part once: finds its first picture and prepares the sound, whose size is then known.
    fn part(&self, mut input: SharedInput) -> Result<Part, String> {
        let (first, last) = self.bounds(&input)[0];
        let video = best_video(&input)?;
        let (video_stream, video_base) = (video.index(), video.time_base());
        let interval = picture_interval(video.avg_frame_rate());
        let length = self.length(&input, interval);
        let audible = audible(&input, self.levels);
        let merged = self.options.merge_audio && audible.len() > 1;
        let tracks = if merged { 1 } else { audible.len() };
        let bit_rate = self.sound_rate(length, tracks) as usize;
        let mut sound: Vec<Sound> = Vec::new();
        // The input stream and the track it goes to.
        let mut routes = Vec::new();
        for (index, level) in audible {
            let stream = input.stream(index).ok_or("An audio track is missing.")?;
            routes.push((stream.index(), sound.len(), stream.time_base()));
            let disposition = unsafe { (*stream.as_ptr()).disposition };
            // Latch records 128 kbps.
            let small = bit_rate >= 128_000 && stream.parameters().id() == codec::Id::AAC;
            if !merged && level == 1.0 && small {
                sound.push(Sound {
                    merge: None,
                    parameters: stream.parameters(),
                    metadata: tags(&stream, true),
                    disposition,
                    packets: Vec::new(),
                    base: stream.time_base(),
                });
                continue;
            }
            let decoder = Track::open(&stream)
                .map_err(|error| format!("An audio track cannot be read: {error}"))?;
            if let (true, Some(Some(merge))) = (merged, sound.first_mut().map(|s| &mut s.merge)) {
                merge.add_track(decoder, level);
                routes.last_mut().unwrap().1 = 0;
                continue;
            }
            let mut merge = Merge::new(bit_rate)?;
            merge.add_track(decoder, level);
            sound.push(Sound {
                parameters: codec::Parameters::from(&merge.encoder),
                merge: Some(merge),
                metadata: match merged {
                    true => Dictionary::new(),
                    false => tags(&stream, true),
                },
                disposition: if merged { 0 } else { disposition },
                packets: Vec::new(),
                base: Rational(1, RATE as i32),
            });
        }

        go_to(&mut input, first)?;
        let sound_end = last - ROUNDING + interval;
        let mut begin = i64::MAX;
        let mut started = false;
        let mut end = 0;
        let mut pictures = 0;
        // Held back until it is known where the part starts.
        let mut early: Vec<(Packet, i64)> = Vec::new();
        loop {
            self.check_cancelled()?;
            let packet = read(&mut input)?;
            // At the end of the file.
            let mut at = i64::MAX;
            if let Some(packet) = &packet {
                let base = match routes.iter().find(|route| route.0 == packet.stream()) {
                    Some(route) => route.2,
                    None if packet.stream() == video_stream => video_base,
                    None => continue,
                };
                at = packet
                    .dts()
                    .or(packet.pts())
                    .map_or(0, |time| micros(time, base));
                if packet.stream() == video_stream {
                    let shown = packet.pts().map_or(at, |time| micros(time, base));
                    if (first..=last).contains(&shown) {
                        begin = begin.min(shown);
                        end = end.max(shown + interval);
                        pictures += 1;
                    }
                }
            }
            // Pictures may be stored in another order than shown.
            let known = begin != i64::MAX && at > first + SECOND;
            if !started && (known || at > last) {
                if begin == i64::MAX {
                    return Err("There is nothing to save between these points.".into());
                }
                started = true;
                for merge in sound.iter_mut().filter_map(|sound| sound.merge.as_mut()) {
                    merge.start(begin, sound_end);
                }
                for (packet, at) in early.drain(..) {
                    add(&mut sound, &routes, packet, at, (begin, sound_end))?;
                }
            }
            let Some(packet) = packet else { break };
            if packet.stream() != video_stream {
                match started {
                    true => add(&mut sound, &routes, packet, at, (begin, sound_end))?,
                    false => early.push((packet, at)),
                }
            }
            if at > last + 2 * SECOND {
                break;
            }
        }
        for sound in &mut sound {
            if let Some(merge) = &mut sound.merge {
                merge.finish()?;
                sound.packets = std::mem::take(&mut merge.packets);
            }
        }
        Ok(Part {
            begin,
            last,
            length: end - begin,
            pictures,
            sound,
        })
    }

    /// Encodes the part once.
    fn pass(
        &self,
        part: &Part,
        size: (u32, u32),
        (level, most): (f64, f64),
        fixed: f64,
        progress: &mut dyn FnMut(f32),
    ) -> Result<Pass, String> {
        let mut input = open(self.source)?;
        let video = best_video(&input)?;
        let (stream, base) = (video.index(), video.time_base());
        let mut decoder = decoder(&video)?;
        let mut encoding = Encoding {
            base,
            frame_rate: video.avg_frame_rate(),
            hdr: is_hdr(&video.parameters()),
            size,
            level,
            most,
            part,
            path: Some(self.part),
            stages: None,
            bytes: 0,
            sizes: Vec::new(),
            quantisers: 0.0,
            written: 0,
            sound: vec![0; part.sound.len()],
        };
        for mut other in input.streams_mut() {
            if other.index() != stream {
                unsafe { (*other.as_mut_ptr()).discard = ffi::AVDiscard::AVDISCARD_ALL };
            }
        }
        go_to(&mut input, part.begin)?;
        let wanted = part.begin..=part.last;
        let begin = from_micros(part.begin, base);
        let limit = self
            .options
            .limit
            .map_or(f64::INFINITY, |limit| limit as f64);
        let mut picture = frame::Video::empty();
        let mut shown = 0;
        loop {
            self.check_cancelled()?;
            let packet = read(&mut input)?.filter(|packet| {
                let time = packet.dts().or(packet.pts());
                time.is_none_or(|time| micros(time, base) <= part.last)
            });
            match &packet {
                Some(packet) if packet.stream() != stream => continue,
                Some(packet) => match decoder.send_packet(packet) {
                    // A damaged picture is skipped.
                    Ok(()) | Err(ffmpeg::Error::InvalidData) => {}
                    Err(error) => return Err(format!("The recording cannot be decoded: {error}")),
                },
                None => decoder.send_eof().map_err(text)?,
            }
            while decoder.receive_frame(&mut picture).is_ok() {
                let Some(time) = picture.timestamp() else {
                    continue;
                };
                if wanted.contains(&micros(time, base)) {
                    encoding.add(&mut picture, time - begin)?;
                }
            }
            let done = encoding.written as f64 / part.pictures as f64;
            let size = encoding.bytes as f64 + fixed;
            if packet.is_none() || size > HOPELESS * limit {
                let qp = encoding.quantisers / encoding.written.max(1) as f64;
                if packet.is_some() && done < 1.0 {
                    let size = encoding.bytes as f64 / done + fixed;
                    return Ok(Pass {
                        size,
                        complete: false,
                        qp,
                    });
                }
                break;
            }
            if (done * 100.0) as u32 > shown {
                shown = (done * 100.0) as u32;
                progress(done as f32);
            }
        }
        encoding.finish()?;
        Ok(Pass {
            size: std::fs::metadata(self.part).map_err(text)?.len() as f64,
            complete: true,
            qp: encoding.quantisers / encoding.written.max(1) as f64,
        })
    }
}

/// The way of the pictures into the file.
struct Encoding<'a> {
    base: Rational,
    frame_rate: Rational,
    /// The recording is; the new pictures never are.
    hdr: bool,
    size: (u32, u32),
    /// Constant quality, and at most this many bits per second.
    level: f64,
    most: f64,
    part: &'a Part,
    /// `None` only measures.
    path: Option<&'a Path>,
    /// Made for the first picture, which brings the graphics memory it is in.
    stages: Option<Stages>,
    /// Pictures only.
    bytes: u64,
    /// Time and bytes of every picture.
    sizes: Vec<(i64, usize)>,
    /// Sum over the pictures written.
    quantisers: f64,
    written: usize,
    /// Number of packets written of every audio track.
    sound: Vec<usize>,
}

struct Stages {
    scaler: Option<Scaler>,
    /// shortcut: maps on the processor, at 1440p 2.4 times as fast as 60 fps play, at 4K 1.1 times (SDR 1440p:
    /// 4.9); map on the graphics card if people export long HDR recordings.
    tone: Option<ToneMaps>,
    encoder: encoder::Video,
    output: Option<format::context::Output>,
}

impl Encoding<'_> {
    /// `time` counts from the start of the new file.
    fn add(&mut self, picture: &mut frame::Video, time: i64) -> Result<(), String> {
        if self.stages.is_none() {
            self.stages = Some(self.start(picture)?);
        }
        let stages = self.stages.as_mut().unwrap();
        let scaled = match &mut stages.scaler {
            Some(scaler) => &mut scaler.scale(picture)?,
            None => picture,
        };
        let Some(tone) = &mut stages.tone else {
            scaled.set_pts(Some(time));
            return self.encode(scaled);
        };
        let mut plain = frame::Video::empty();
        download(scaled, &mut plain)?;
        plain.set_pts(Some(time));
        match tone.add(plain)? {
            Some(mut mapped) => self.encode(&mut mapped),
            None => Ok(()),
        }
    }

    fn encode(&mut self, picture: &mut frame::Video) -> Result<(), String> {
        let stages = self.stages.as_mut().ok_or("There are no pictures.")?;
        // The encoder decides itself which pictures become key pictures.
        picture.set_kind(ffmpeg::picture::Type::None);
        stages.encoder.send_frame(picture).map_err(text)?;
        self.receive()
    }

    fn start(&self, picture: &frame::Video) -> Result<Stages, String> {
        let frames = unsafe { (*picture.as_ptr()).hw_frames_ctx };
        if frames.is_null() {
            return Err("The graphics card did not decode the recording.".into());
        }
        // SAFETY: the picture and the description of its memory are alive.
        let format = unsafe { (*(*frames).data.cast::<ffi::AVHWFramesContext>()).sw_format };
        // NVENC makes H.264 of 10 bits only on some cards, and few players take it.
        let deep = format == ffi::AVPixelFormat::AV_PIX_FMT_P010LE && !self.hdr;
        let scaler = (deep || (picture.width(), picture.height()) != self.size)
            .then(|| Scaler::new(picture, self.base, self.size, deep))
            .transpose()?;
        let tone = self.hdr.then(|| ToneMaps::new(self.size, worker_threads()));
        let codec = encoder::find_by_name("h264_nvenc").ok_or("FFmpeg has no NVIDIA encoder.")?;
        let mut encoder = codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()
            .map_err(text)?;
        encoder.set_width(self.size.0);
        encoder.set_height(self.size.1);
        encoder.set_format(match self.hdr {
            true => format::Pixel::NV12,
            false => format::Pixel::CUDA,
        });
        encoder.set_time_base(self.base);
        encoder.set_frame_rate(Some(self.frame_rate));
        encoder.set_bit_rate(0);
        encoder.set_max_bit_rate(self.most as usize);
        let interval = picture_interval(self.frame_rate).max(1);
        encoder.set_gop((KEY_INTERVAL / interval) as u32);
        encoder.set_flags(codec::Flags::GLOBAL_HEADER);
        // Latch records SDR as BT.709 without saying so. For smaller pictures players would guess BT.601.
        let (space, range) = match self.hdr {
            true => (color::Space::Unspecified, color::Range::MPEG),
            false => (picture.color_space(), picture.color_range()),
        };
        let known = space != color::Space::Unspecified;
        encoder.set_colorspace(if known { space } else { color::Space::BT709 });
        encoder.set_color_range(match range {
            color::Range::Unspecified => color::Range::MPEG,
            range => range,
        });
        unsafe {
            let (to, from) = (encoder.as_mut_ptr(), picture.as_ptr());
            (*to).rc_buffer_size = (2.0 * self.most).min(f64::from(i32::MAX)) as i32;
            (*to).color_primaries = (*from).color_primaries;
            (*to).color_trc = (*from).color_trc;
            if !known {
                (*to).color_primaries = ffi::AVColorPrimaries::AVCOL_PRI_BT709;
                (*to).color_trc = ffi::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
            }
            if !self.hdr {
                let frames = scaler.as_ref().map_or(frames, |scaler| scaler.frames());
                (*to).hw_frames_ctx = ffi::av_buffer_ref(frames);
            }
        }
        // Measured on 12 scenes: slower presets, lookahead, temporal AQ, more B-pictures and
        // other key picture distances gain nothing, faster presets and spatial AQ lose 2 to 7 VMAF points.
        let level = format!("{:.2}", self.level);
        let options = Dictionary::from_iter([
            ("preset", "p4"),
            ("tune", "hq"),
            ("profile", "high"),
            ("rc", "vbr"),
            ("multipass", "qres"),
            ("cq", &level),
        ]);
        let encoder = encoder
            .open_with(options)
            .map_err(|error| format!("The NVIDIA encoder did not start: {error}"))?;

        let output = self.path.map(|path| self.output(path, &encoder));
        Ok(Stages {
            scaler,
            tone,
            encoder,
            output: output.transpose()?,
        })
    }

    fn output(
        &self,
        path: &Path,
        encoder: &encoder::Video,
    ) -> Result<format::context::Output, String> {
        let mut output = format::output_as(path, "mp4").map_err(cannot_write)?;
        let none = || encoder::find(codec::Id::None);
        let mut stream = output.add_stream(none()).map_err(text)?;
        stream.set_parameters(encoder);
        stream.set_time_base(self.base);
        stream.set_avg_frame_rate(self.frame_rate);
        for sound in &self.part.sound {
            let mut stream = output.add_stream(none()).map_err(text)?;
            stream.set_parameters(sound.parameters.clone());
            stream.set_time_base(sound.base);
            stream.set_metadata(sound.metadata.clone());
            unsafe {
                let stream = stream.as_mut_ptr();
                (*(*stream).codecpar).codec_tag = 0;
                (*stream).disposition = sound.disposition;
            }
        }
        let options = Dictionary::from_iter([("movflags", "+faststart")]);
        output.write_header_with(options).map_err(cannot_write)?;
        Ok(output)
    }

    fn receive(&mut self) -> Result<(), String> {
        let stages = self.stages.as_mut().ok_or("There are no pictures.")?;
        let mut packet = Packet::empty();
        while stages.encoder.receive_packet(&mut packet).is_ok() {
            let quality = packet
                .side_data()
                .find(|data| data.kind() == codec::packet::side_data::Type::QualityStats)
                .and_then(|data| Some(u32::from_le_bytes(*data.data().first_chunk::<4>()?)));
            self.quantisers += f64::from(quality.unwrap_or(0)) / f64::from(ffi::FF_QP2LAMBDA);
            self.bytes += packet.size() as u64;
            self.sizes.push((packet.pts().unwrap_or(0), packet.size()));
            self.written += 1;
            let time = packet.dts().map_or(0, |time| micros(time, self.base));
            if let Some(output) = &mut stages.output {
                put_sound(output, self.part, &mut self.sound, time)?;
                put(output, &mut packet, 0, self.base)?;
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), String> {
        const NONE: &str = "The pictures cannot be decoded.";
        while let Some(tone) = &mut self.stages.as_mut().ok_or(NONE)?.tone
            && let Some(mut mapped) = tone.next()?
        {
            self.encode(&mut mapped)?;
        }
        let stages = self.stages.as_mut().ok_or(NONE)?;
        stages.encoder.send_eof().map_err(text)?;
        self.receive()?;
        if let Some(output) = &mut self.stages.as_mut().unwrap().output {
            put_sound(output, self.part, &mut self.sound, NO_END)?;
            output.write_trailer().map_err(cannot_write)?;
        }
        // Closes the file.
        self.stages = None;
        Ok(())
    }
}

/// Writes the sound up to `time`.
fn put_sound(
    output: &mut format::context::Output,
    part: &Part,
    written: &mut [usize],
    time: i64,
) -> Result<(), String> {
    for (index, (sound, written)) in part.sound.iter().zip(written).enumerate() {
        while let Some(packet) = sound.packets.get(*written) {
            if micros(packet.dts().unwrap_or(0), sound.base) > time {
                break;
            }
            put(output, &mut packet.clone(), index + 1, sound.base)?;
            *written += 1;
        }
    }
    Ok(())
}

fn put(
    output: &mut format::context::Output,
    packet: &mut Packet,
    track: usize,
    base: Rational,
) -> Result<(), String> {
    let to = output
        .stream(track)
        .ok_or("A track is missing.")?
        .time_base();
    packet.rescale_ts(base, to);
    packet.set_stream(track);
    packet.set_position(-1);
    packet.write_interleaved(output).map_err(cannot_write)
}

/// Lanczos on the graphics card. The decoder could scale too, but loses much more detail, most of all
/// below half the size.
struct Scaler {
    graph: filter::Graph,
}

impl Scaler {
    /// `shallow` makes 8 bits of 10; the depth stays otherwise.
    fn new(
        picture: &frame::Video,
        base: Rational,
        size: (u32, u32),
        shallow: bool,
    ) -> Result<Self, String> {
        let find = |name| filter::find(name).ok_or("FFmpeg cannot scale on the graphics card.");
        let mut graph = filter::Graph::new();
        unsafe {
            // The filter must know the graphics memory before it is initialised.
            let source = ffi::avfilter_graph_alloc_filter(
                graph.as_mut_ptr(),
                find("buffer")?.as_ptr(),
                c"in".as_ptr(),
            );
            let settings = ffi::av_buffersrc_parameters_alloc();
            if source.is_null() || settings.is_null() {
                return Err("Out of memory.".into());
            }
            let raw = picture.as_ptr();
            (*settings).format = (*raw).format;
            (*settings).width = (*raw).width;
            (*settings).height = (*raw).height;
            (*settings).time_base = base.into();
            (*settings).hw_frames_ctx = (*raw).hw_frames_ctx;
            (*settings).color_space = (*raw).colorspace;
            (*settings).color_range = (*raw).color_range;
            let set = ffi::av_buffersrc_parameters_set(source, settings);
            ffi::av_free(settings.cast());
            for result in [set, ffi::avfilter_init_str(source, null())] {
                if result < 0 {
                    return Err(text(ffmpeg::Error::from(result)));
                }
            }
        }
        let format = if shallow { ":format=nv12" } else { "" };
        let scale = format!("{}:{}:interp_algo=lanczos{format}", size.0, size.1);
        let mut source = graph.get("in").ok_or("The scaler has no input.")?;
        let mut scale = graph
            .add(&find("scale_cuda")?, "scale", &scale)
            .map_err(text)?;
        let mut sink = graph.add(&find("buffersink")?, "out", "").map_err(text)?;
        source.link(0, &mut scale, 0);
        scale.link(0, &mut sink, 0);
        graph
            .validate()
            .map_err(|error| format!("The graphics card cannot scale the pictures: {error}"))?;
        Ok(Self { graph })
    }

    fn frames(&self) -> *mut ffi::AVBufferRef {
        unsafe {
            let sink =
                ffi::avfilter_graph_get_filter(self.graph.as_ptr().cast_mut(), c"out".as_ptr());
            ffi::av_buffersink_get_hw_frames_ctx(sink)
        }
    }

    /// One picture in, one out.
    fn scale(&mut self, picture: &frame::Video) -> Result<frame::Video, String> {
        let mut scaled = frame::Video::empty();
        let mut source = self.graph.get("in").ok_or("The scaler has no input.")?;
        source.source().add(picture).map_err(text)?;
        let mut sink = self.graph.get("out").ok_or("The scaler has no output.")?;
        sink.sink().frame(&mut scaled).map_err(text)?;
        Ok(scaled)
    }
}

/// Brings a picture from the graphics card into normal memory.
fn download(picture: &frame::Video, plain: &mut frame::Video) -> Result<(), String> {
    // SAFETY: both frames are alive.
    let result = unsafe {
        let (to, from) = (plain.as_mut_ptr(), picture.as_ptr());
        match ffi::av_hwframe_transfer_data(to, from, 0) {
            0.. => ffi::av_frame_copy_props(to, from),
            error => error,
        }
    };
    match result {
        0.. => Ok(()),
        error => Err(text(ffmpeg::Error::from(error))),
    }
}

fn open(source: &Path) -> Result<SharedInput, String> {
    open_shared(source).map_err(|error| format!("Cannot read this file: {error}"))
}

fn own_size(input: &format::context::Input) -> Result<(u32, u32), String> {
    let parameters = best_video(input)?.parameters();
    let raw = unsafe { &*parameters.as_ptr() };
    Ok((raw.width as u32, raw.height as u32))
}

fn best_video(input: &format::context::Input) -> Result<format::stream::Stream<'_>, String> {
    let video = input.streams().best(media::Type::Video);
    video.ok_or_else(|| "This file has no video.".into())
}

fn decoder(video: &format::stream::Stream) -> Result<decoder::Video, String> {
    let codec = match video.parameters().id() {
        codec::Id::H264 => decoder::find_by_name("h264_cuvid"),
        codec::Id::HEVC => decoder::find_by_name("hevc_cuvid"),
        codec::Id::AV1 => decoder::find_by_name("av1_cuvid"),
        _ => None,
    };
    let codec = codec.ok_or("The graphics card cannot decode this file.")?;
    let mut context = codec::context::Context::from_parameters(video.parameters()).map_err(text)?;
    unsafe {
        // Released with the context.
        let result = ffi::av_hwdevice_ctx_create(
            &mut (*context.as_mut_ptr()).hw_device_ctx,
            ffi::AVHWDeviceType::AV_HWDEVICE_TYPE_CUDA,
            null(),
            null_mut(),
            0,
        );
        if result < 0 {
            return Err("An NVIDIA graphics card is needed to make a file smaller.".into());
        }
    }
    let mut decoder = context.decoder();
    decoder.set_packet_time_base(video.time_base());
    decoder
        .open_as(codec)
        .and_then(|decoder| decoder.video())
        .map_err(|error| format!("The graphics card cannot decode this file: {error}"))
}

fn go_to(input: &mut format::context::Input, time: i64) -> Result<(), String> {
    input
        .seek(time, ..time)
        .or_else(|_| input.seek(time, ..))
        .map_err(|error| format!("Cannot go to the start: {error}"))
}

/// `None` at the end of the file.
fn read(input: &mut format::context::Input) -> Result<Option<Packet>, String> {
    let mut packet = Packet::empty();
    loop {
        match packet.read(input) {
            Ok(()) => return Ok(Some(packet)),
            // The reader continues after damaged data.
            Err(ffmpeg::Error::InvalidData) => {}
            Err(ffmpeg::Error::Eof) => return Ok(None),
            Err(error) => return Err(format!("The recording could not be read: {error}")),
        }
    }
}

/// Puts a block of sound, read at the time `at`, into its track.
fn add(
    sound: &mut [Sound],
    routes: &[(usize, usize, Rational)],
    mut packet: Packet,
    at: i64,
    range: (i64, i64),
) -> Result<(), String> {
    let route = routes.iter().find(|route| route.0 == packet.stream());
    let sound = &mut sound[route.ok_or("An audio track is missing.")?.1];
    if let Some(merge) = &mut sound.merge {
        // Also the sound before the start: the decoder needs the block before.
        return merge.add(&packet, at);
    }
    if (range.0..range.1).contains(&at) {
        let begin = from_micros(range.0, sound.base);
        packet.set_pts(packet.pts().map(|time| time - begin));
        packet.set_dts(packet.dts().map(|time| time - begin));
        sound.packets.push(packet);
    }
    Ok(())
}

fn from_micros(time: i64, base: Rational) -> i64 {
    use ffmpeg::Rescale;
    time.rescale(Rational(1, SECOND as i32), base)
}

/// Bytes in the file, with the entry in its index.
fn cost(packet: &Packet) -> usize {
    packet.size() + 12
}

/// The recording's own size and the usual smaller ones, all even.
pub fn sizes((width, height): (u32, u32)) -> Vec<(u32, u32)> {
    let short = width.min(height).max(1);
    let scaled = |to: u32| {
        let side = |side: u32| (f64::from(side * to) / f64::from(short) / 2.0).round() as u32 * 2;
        (side(width), side(height))
    };
    let smaller = SIZES.into_iter().filter(|size| *size < short).map(scaled);
    std::iter::once((width & !1, height & !1))
        .chain(smaller)
        .collect()
}

/// A guess for the first pass from the bits there are for one picture.
fn first_size(sizes: &[(u32, u32)], bits: f64) -> usize {
    let enough = |size: &(u32, u32)| bits / f64::from(size.0 * size.1) >= 0.03;
    sizes.iter().position(enough).unwrap_or(sizes.len() - 1)
}

/// The largest size that should stay within its `MAX_QP`, given that `current` has `qp` on average at the
/// wanted file size.
fn better_size(sizes: &[(u32, u32)], current: usize, qp: f64) -> usize {
    let expected = |index: usize| {
        // A change must be worth it.
        let bonus = if index == current { 1.0 } else { 0.0 };
        qp + PIXELS * doublings(sizes[index], sizes[current]) - bonus
    };
    let fits = |index: &usize| expected(*index) <= for_size(&MAX_QP, sizes[*index]);
    (0..sizes.len()).find(fits).unwrap_or(sizes.len() - 1)
}

/// Whether the next larger size may be within its `MAX_QP` after all.
fn nearly_fits_larger(sizes: &[(u32, u32)], current: usize, qp: f64) -> bool {
    current > 0 && {
        let larger = sizes[current - 1];
        qp + PIXELS * doublings(larger, sizes[current]) <= for_size(&MAX_QP, larger) + NEARLY
    }
}

/// How often the number of pixels doubles from one size to another.
fn doublings(to: (u32, u32), from: (u32, u32)) -> f64 {
    (f64::from(to.0 * to.1) / f64::from(from.0 * from.1)).log2()
}

/// The quantiser of the nearest size in the table that is not smaller, or of the largest.
fn for_size(table: &[(u32, f64)], (width, height): (u32, u32)) -> f64 {
    let short = width.min(height);
    let larger = table.iter().rev().find(|(size, _)| *size >= short);
    larger.unwrap_or(&table[0]).1
}

/// Bits per second for the pictures, where `fixed` bytes are needed for the rest.
fn aim(limit: u64, fixed: f64, seconds: f64) -> Result<f64, String> {
    let aim = (limit as f64 - fixed) * AIM * 8.0 / seconds;
    (aim >= 50_000.0)
        .then_some(aim)
        .ok_or_else(|| too_long(limit))
}

fn too_long(limit: u64) -> String {
    format!(
        "This is too long for {} MB. Mark a shorter part or choose a larger size.",
        limit / 1_000_000
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::{self, Conversion};
    use crate::tonemap::tests::{HDR10 as HDR10_TAGS, assert_shown, file};
    use crate::trim::tests::{
        HDR10, NVENC, NVENC_HEVC_HDR, boxes, colours, colr, pictures, sample, sound, tone, tracks,
    };
    use crate::trim::{Saved, save};

    fn export(
        source: &Path,
        ranges: &[(i64, i64)],
        merge_audio: bool,
        limit: u64,
    ) -> Result<Saved, String> {
        let target = Target::Mp4(Mp4 {
            merge_audio,
            limit: Some(limit),
            ..Mp4::default()
        });
        save(
            source,
            ranges,
            &[],
            target,
            None,
            |_| {},
            &AtomicBool::new(false),
        )
    }

    fn expect(source: &Path, ranges: &[(i64, i64)], options: Mp4) -> Result<Expected, String> {
        let shrink = Shrink {
            source,
            part: Path::new(""),
            ranges,
            options,
            levels: &[],
            cancelled: &AtomicBool::new(false),
        };
        shrink.expect()
    }

    /// Prints what an export of a real recording gives and what was expected:
    /// `LATCH_EXPORT=file;MB;from;to;from;to` (seconds; without a limit 0 MB
    /// is half the picture size and -1 MB is H.264 in its own).
    /// The last file stays if `LATCH_KEEP` is set.
    #[test]
    #[ignore = "needs a recording"]
    fn measure() {
        let job = std::env::var("LATCH_EXPORT").unwrap();
        let mut job = job.split(';');
        let source = Path::new(job.next().unwrap());
        let mut number = || job.next().map(|n| n.parse::<f64>().unwrap());
        let megabytes = number().unwrap();
        let limit = (megabytes.max(0.0) * 1e6) as u64;
        let mut ranges = Vec::new();
        while let Some(from) = number() {
            ranges.push(((from * 1e6) as i64, (number().unwrap() * 1e6) as i64));
        }
        let (width, height) = own_size(&open(source).unwrap()).unwrap();
        let mut options = Mp4 {
            merge_audio: true,
            limit: (limit > 0).then_some(limit),
            picture: (megabytes == 0.0).then_some((width / 4 * 2, height / 4 * 2)),
            h264: megabytes < 0.0,
            expected: None,
        };
        let start = std::time::Instant::now();
        let expected = expect(source, &ranges, options).unwrap();
        println!("{expected:?} {:.1?}", start.elapsed());
        for guess in [None, Some(expected.picture)] {
            options.expected = guess;
            let start = std::time::Instant::now();
            let no = AtomicBool::new(false);
            let saved = save(
                source,
                &ranges,
                &[],
                Target::Mp4(options),
                None,
                |_| {},
                &no,
            )
            .unwrap();
            let size = std::fs::metadata(&saved.path).unwrap().len();
            println!("{:?} {size} {:.1?}", saved.shrunk, start.elapsed());
            if guess.is_none() || std::env::var_os("LATCH_KEEP").is_none() {
                std::fs::remove_file(saved.path).unwrap();
            }
        }
    }

    #[test]
    fn the_expected_result_is_close_to_the_real_one() {
        let source = sample("expected", &format!("{NVENC} -b:v 12M"));
        let no = AtomicBool::new(false);
        let part = &[(1_250_000, 5_000_000)][..];
        let parts = &[(1_750_000, 2_500_000), (3_750_000, 5_500_000)][..];
        let whole = &[][..];
        let fixed = Mp4 {
            picture: Some((320, 180)),
            ..Mp4::default()
        };
        let merged = Mp4 {
            merge_audio: true,
            ..Mp4::default()
        };
        for (ranges, options, count) in [
            (whole, Mp4::default(), 360),
            (part, Mp4::default(), 226),
            (parts, Mp4::default(), 152),
            (part, merged, 226),
            (whole, fixed, 360),
            (part, fixed, 226),
            (parts, fixed, 152),
        ] {
            let expected = expect(&source, ranges, options).unwrap();
            let saved = save(
                &source,
                ranges,
                &[],
                Target::Mp4(options),
                None,
                |_| {},
                &no,
            )
            .unwrap();
            let real = std::fs::metadata(&saved.path).unwrap().len();
            let error = expected.bytes as f64 / real as f64 - 1.0;
            assert!(error.abs() < 0.2, "{expected:?} {real}");
            assert_eq!(expected.copied, options.picture.is_none());
            assert_eq!(saved.shrunk, options.picture);
            let made = pictures(&saved.path);
            assert_eq!(made.len(), count);
            let pixels = expected.picture.0 * expected.picture.1;
            assert_eq!(made[0].1.len(), pixels as usize);
            assert_eq!(
                tracks(&saved.path).len(),
                if options.merge_audio { 2 } else { 3 }
            );
            std::fs::remove_file(saved.path).unwrap();
        }
        // A limit with a fixed size: both are kept, and the poor quality is announced.
        let limited = |limit, picture| Mp4 {
            limit: Some(limit),
            picture: Some(picture),
            ..Mp4::default()
        };
        let options = limited(1_000_000, (640, 360));
        let expected = expect(&source, &[], options).unwrap();
        assert_eq!((expected.bytes, expected.copied), (1_000_000, false));
        let saved = save(&source, &[], &[], Target::Mp4(options), None, |_| {}, &no).unwrap();
        assert_eq!(saved.shrunk, Some((640, 360)));
        assert!(std::fs::metadata(&saved.path).unwrap().len() <= 1_000_000);
        assert!(
            expect(&source, &[], limited(250_000, (640, 360)))
                .unwrap()
                .poor
        );
        assert!(expect(&source, &[], limited(20_000, (320, 180))).is_err());
        let large = limited(100_000_000, (640, 360));
        assert!(expect(&source, &[], large).unwrap().copied);
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
    }

    #[test]
    fn an_export_keeps_its_limit_and_uses_it() {
        let source = sample("limit", &format!("{NVENC} -b:v 12M"));
        let original = pictures(&source);
        let turn = std::f64::consts::TAU;
        for (range, merge) in [(None, true), (Some((75, 299)), false)] {
            let times =
                range.map(|(a, b): (usize, usize)| (original[a].0 * 1000, original[b].0 * 1000));
            let limit = 1_000_000;
            let saved = export(&source, times.as_slice(), merge, limit).unwrap();
            let size = std::fs::metadata(&saved.path).unwrap().len();
            assert!((limit * 85 / 100..=limit).contains(&size), "{size}");
            assert_eq!(saved.early, None);
            let (first, last) = range.unwrap_or((0, 359));
            let made = pictures(&saved.path);
            assert_eq!(made.len(), last - first + 1);
            for (index, (time, _)) in made.iter().enumerate() {
                let wanted = original[first + index].0 - original[first].0;
                assert!((time - wanted).abs() <= 1, "{time} {wanted}");
            }
            if saved.shrunk == Some((640, 360)) {
                let difference = |index: usize| {
                    let (a, b) = (&made[index].1, &original[first + index].1);
                    let sum: u64 = a
                        .iter()
                        .zip(b)
                        .map(|(a, b)| u64::from(a.abs_diff(*b)))
                        .sum();
                    sum as f64 / a.len() as f64
                };
                assert!(
                    (0..made.len())
                        .step_by(20)
                        .all(|index| difference(index) < 6.0)
                );
            }
            assert_eq!(tracks(&saved.path).len(), if merge { 2 } else { 3 });
            let order = boxes(&saved.path);
            let place = |name| order.iter().position(|found| found == name).unwrap();
            assert!(place("moov") < place("mdat"), "{order:?}");
            // The sound is in time.
            let begin = (original[first].0 * RATE / 1000) as usize;
            let before = sound(&source);
            for (index, frequency) in [440.0, 880.0].into_iter().enumerate() {
                let after = &sound(&saved.path)[if merge { 0 } else { index }];
                let (loud, phase) = tone(&before[index][begin + 4_800..][..48_000], frequency);
                let (new_loud, new_phase) = tone(&after[4_800..][..48_000], frequency);
                assert!((new_loud / loud - 1.0).abs() < 0.05, "{new_loud} {loud}");
                let shift = (new_phase - phase + turn / 2.0).rem_euclid(turn) - turn / 2.0;
                let milliseconds = shift / turn / frequency * 1000.0;
                assert!(milliseconds.abs() < 1.0, "{milliseconds} ms at {frequency}");
            }
            std::fs::remove_file(saved.path).unwrap();
        }
        // Small enough already: copied.
        let saved = export(&source, &[], true, 100_000_000).unwrap();
        assert_eq!(saved.shrunk, None);
        assert!(pictures(&saved.path) == original);
        // Impossible, cancelled: nothing is left behind.
        assert!(
            export(&source, &[], true, 20_000)
                .unwrap_err()
                .contains("too long")
        );
        let target = Target::Mp4(Mp4 {
            merge_audio: true,
            limit: Some(1_000_000),
            ..Mp4::default()
        });
        let cancelled = save(
            &source,
            &[],
            &[],
            target,
            None,
            |_| {},
            &AtomicBool::new(true),
        );
        assert_eq!(cancelled.unwrap_err(), CANCELLED);
        assert_eq!(
            std::fs::read_dir(source.parent().unwrap()).unwrap().count(),
            2
        );
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
    }

    #[test]
    fn hevc_and_av1_are_made_smaller() {
        for encoder in ["hevc_nvenc", "av1_nvenc"] {
            let options = format!("-c:v {encoder} -preset p4 -tune ll -b:v 12M");
            let source = sample(&format!("limit-{encoder}"), &options);
            let original = pictures(&source);
            assert_eq!(original.len(), 360);
            for range in [None, Some((75, 299))] {
                let times = range
                    .map(|(a, b): (usize, usize)| (original[a].0 * 1000, original[b].0 * 1000));
                let limit = 1_000_000;
                let saved = export(&source, times.as_slice(), true, limit).unwrap();
                let size = std::fs::metadata(&saved.path).unwrap().len();
                assert!((limit * 85 / 100..=limit).contains(&size), "{size}");
                let (first, last) = range.unwrap_or((0, 359));
                let made = pictures(&saved.path);
                assert_eq!(made.len(), last - first + 1, "{encoder}");
                for (new, old) in made.iter().zip(&original[first..]) {
                    let wanted = old.0 - original[first].0;
                    assert!((new.0 - wanted).abs() <= 1, "{} {wanted}", new.0);
                    if saved.shrunk == Some((640, 360)) {
                        let both = new.1.iter().zip(&old.1);
                        let sum: u64 = both.map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
                        let difference = sum as f64 / new.1.len() as f64;
                        assert!(difference < 6.0, "{encoder} at {wanted}: {difference}");
                    }
                }
                std::fs::remove_file(saved.path).unwrap();
            }
            std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn other_formats_become_h264_when_asked() {
        for encoder in ["hevc_nvenc", "av1_nvenc"] {
            let options = format!("-c:v {encoder} -preset p4 -tune ll -b:v 4M");
            let source = sample(&format!("convert-{encoder}"), &options);
            let original = pictures(&source);
            let times =
                |first: usize, last: usize| (original[first].0 * 1000, original[last].0 * 1000);
            let parts = [times(75, 199), times(250, 299)];
            // Large enough for a copy.
            let limit = Some(20_000_000);
            for (limit, ranges, h264, count) in [
                (None, &[][..], true, 360),
                (None, &parts[..1], true, 125),
                (None, &parts[..], true, 175),
                (limit, &parts[..1], true, 125),
                (None, &[][..], false, 360),
            ] {
                let options = Mp4 {
                    merge_audio: true,
                    limit,
                    h264,
                    ..Default::default()
                };
                let expected = expect(&source, ranges, options).unwrap();
                assert_eq!((expected.copied, expected.picture), (!h264, (640, 360)));
                let target = Target::Mp4(options);
                let no = AtomicBool::new(false);
                let saved = crate::trim::save(&source, ranges, &[], target, None, |_| {}, &no);
                let saved = saved.unwrap();
                let wish = Mp4 {
                    h264: true,
                    ..Mp4::default()
                };
                assert_eq!(converts(&saved.path, &wish), Ok(!h264), "{encoder}");
                assert_eq!(saved.shrunk, h264.then_some((640, 360)));
                assert_eq!(pictures(&saved.path).len(), count, "{encoder}");
                std::fs::remove_file(saved.path).unwrap();
            }
            std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
        }
        // What cannot be converted is copied, as without the wish. 10 bits without PQ are not HDR.
        for (name, encoder) in [
            (
                "ten-bit",
                "-c:v hevc_nvenc -profile:v main10 -pix_fmt p010le",
            ),
            ("mpeg4", "-c:v mpeg4"),
        ] {
            let source = sample(&format!("convert-{name}"), encoder);
            let options = Mp4 {
                h264: true,
                ..Default::default()
            };
            assert!(expect(&source, &[], options).unwrap().copied, "{name}");
            let (target, no) = (Target::Mp4(options), AtomicBool::new(false));
            let saved = crate::trim::save(&source, &[], &[], target, None, |_| {}, &no).unwrap();
            assert_eq!(saved.shrunk, None, "{name}");
            std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
        }
    }

    /// A picture from the middle of the file as RGB with its width.
    fn rgb(path: &Path) -> (Vec<u8>, usize) {
        let mut input = open(path).unwrap();
        let video = best_video(&input).unwrap();
        let (stream, base) = (video.index(), video.time_base());
        let context = codec::context::Context::from_parameters(video.parameters()).unwrap();
        let mut decoder = context.decoder().video().unwrap();
        let mut picture = frame::Video::empty();
        loop {
            let packet = read(&mut input).unwrap().expect("no picture");
            if packet.stream() != stream {
                continue;
            }
            decoder.send_packet(&packet).unwrap();
            if decoder.receive_frame(&mut picture).is_ok()
                && micros(picture.timestamp().unwrap(), base) >= SECOND
            {
                break;
            }
        }
        let (width, height) = (picture.width(), picture.height());
        let conversion = Conversion {
            from: (picture.format(), width, height),
            to: (format::Pixel::RGB24, width, height),
            colors: (picture.color_space(), picture.color_range()),
        };
        let mut scaler = player::Scaler::new(conversion, ffi::SWS_BILINEAR as i32, 1).unwrap();
        let shown = scaler.run(&picture).unwrap();
        let rows = shown.data(0).chunks(shown.stride(0));
        let pixels = rows.flat_map(|row| &row[..width as usize * 3]).copied();
        (pixels.collect(), width as usize)
    }

    /// BT.709, limited range, 8 bits.
    const SDR: [i32; 5] = [1, 1, 1, 1, 0];

    #[test]
    fn hdr_becomes_sdr_in_the_colours_of_the_curve() {
        let no = AtomicBool::new(false);
        let h264 = Mp4 {
            h264: true,
            ..Mp4::default()
        };
        for encoder in ["hevc_nvenc", "av1_nvenc"] {
            let source = file(&format!("export-hdr-{encoder}"), encoder, HDR10_TAGS);
            assert_eq!(converts(&source, &h264), Ok(true));
            let half = Mp4 {
                picture: Some((192, 96)),
                ..Mp4::default()
            };
            // The recording would fit, but the colours must not depend on that.
            let fits = Mp4 {
                limit: Some(5_000_000),
                ..Mp4::default()
            };
            let part = &[(300_000, 1_500_000)][..];
            for (options, ranges, scale) in [(h264, &[][..], 1), (half, part, 2), (fits, part, 1)] {
                let expected = expect(&source, ranges, options).unwrap();
                let size = (384 / scale as u32, 192 / scale as u32);
                assert_eq!((expected.copied, expected.picture), (false, size));
                let target = Target::Mp4(options);
                let saved = save(&source, ranges, &[], target, None, |_| {}, &no).unwrap();
                assert_eq!(saved.shrunk, Some(size));
                let times = |path: &Path| -> Vec<i64> {
                    pictures(path).iter().map(|(time, _)| *time).collect()
                };
                let (first, last) = ranges.first().map_or((0, i64::MAX), |r| (r.0, r.1));
                let mut wanted = times(&source);
                wanted.retain(|time| (first / 1000..=last / 1000).contains(time));
                let made = times(&saved.path);
                assert_eq!(made.len(), wanted.len());
                let near = |(new, old): (&i64, &i64)| (new - (old - wanted[0])).abs() <= 1;
                assert!(made.iter().zip(&wanted).all(near), "{made:?}");
                assert_eq!(colours(&saved.path), SDR);
                assert_eq!(colr(&saved.path), Some([0, 1, 0, 1, 0, 1, 0]));
                // The encoder's best level under a limit moves the blue of the small patches by up to 6.
                if options.limit.is_none() {
                    let (pixels, width) = rgb(&saved.path);
                    let what = format!("{encoder} {options:?}");
                    // One step of blue-yellow in 8 bits is already two of blue.
                    assert_shown(&pixels, width, scale, 4.0, &what);
                }
                std::fs::remove_file(saved.path).unwrap();
            }
            // The original stays HDR.
            let options = Mp4::default();
            assert!(expect(&source, &[], options).unwrap().copied);
            let target = Target::Mp4(options);
            let saved = save(&source, &[], &[], target, None, |_| {}, &no).unwrap();
            assert_eq!(saved.shrunk, None);
            assert_eq!(colr(&saved.path), Some(HDR10));
            assert!(pictures(&saved.path) == pictures(&source));
            std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn hdr_exports_keep_their_limit_and_are_expected_right() {
        let no = AtomicBool::new(false);
        let source = sample("limit-hdr", &format!("{NVENC_HEVC_HDR} -b:v 12M"));
        let part = &[(1_250_000, 3_000_000)][..];
        let parts = &[(1_250_000, 2_000_000), (3_000_000, 4_000_000)][..];
        let fixed = Mp4 {
            picture: Some((320, 180)),
            ..Mp4::default()
        };
        let limited = Mp4 {
            limit: Some(700_000),
            h264: true,
            ..Mp4::default()
        };
        for (options, ranges, count) in [(fixed, part, 106), (limited, parts, 107)] {
            let expected = expect(&source, ranges, options).unwrap();
            let target = Target::Mp4(options);
            let saved = save(&source, ranges, &[], target, None, |_| {}, &no).unwrap();
            let size = std::fs::metadata(&saved.path).unwrap().len();
            let error = expected.bytes as f64 / size as f64 - 1.0;
            assert!(error.abs() < 0.2, "{expected:?} {size}");
            assert!(options.limit.is_none_or(|limit| size <= limit), "{size}");
            assert_eq!(saved.shrunk, Some(expected.picture));
            assert_eq!(pictures(&saved.path).len(), count);
            assert_eq!(colours(&saved.path), SDR);
        }
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
    }

    #[test]
    fn hdr_that_cannot_be_converted_is_refused_and_a_cancelled_export_ends() {
        let folder = |source: &Path| std::fs::read_dir(source.parent().unwrap()).unwrap().count();
        // Wider than H.264 can be.
        let wide = NVENC_HEVC_HDR.replace("-vf ", "-vf scale=4224:240,");
        let source = sample("wide-hdr", &wide);
        let parts = &[(1_250_000, 2_000_000), (3_000_000, 4_000_000)][..];
        let plain = Mp4::default();
        for options in [
            Mp4 {
                h264: true,
                ..plain
            },
            Mp4 {
                limit: Some(100_000_000),
                ..plain
            },
            Mp4 {
                picture: Some((1408, 80)),
                ..plain
            },
        ] {
            for ranges in [&[][..], parts] {
                let error = expect(&source, ranges, options).unwrap_err();
                assert!(error.contains("Choose the original"), "{error}");
                let (target, no) = (Target::Mp4(options), AtomicBool::new(false));
                let saved = save(&source, ranges, &[], target, None, |_| {}, &no);
                assert_eq!(saved, Err(error));
            }
        }
        assert_eq!(folder(&source), 1);
        assert!(expect(&source, &[], plain).unwrap().copied);
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();

        // In the middle of the pass, with pictures still being mapped.
        let source = file("cancel-hdr", "hevc_nvenc", HDR10_TAGS);
        let cancelled = AtomicBool::new(false);
        let target = Target::Mp4(Mp4 {
            h264: true,
            ..plain
        });
        let stop = |share: f32| cancelled.store(share > 0.3, Ordering::Relaxed);
        let before = folder(&source);
        let saved = save(&source, &[], &[], target, None, stop, &cancelled);
        assert_eq!(saved, Err(CANCELLED.into()));
        assert_eq!(folder(&source), before);
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
    }

    #[test]
    fn ten_bits_without_hdr_become_eight() {
        let encoder = "-c:v hevc_nvenc -profile:v main10 -b:v 12M -pix_fmt p010le";
        let source = sample("limit-ten-bit", encoder);
        let original = pictures(&source);
        let saved = export(&source, &[], true, 2_000_000).unwrap();
        assert!(std::fs::metadata(&saved.path).unwrap().len() <= 2_000_000);
        assert_eq!(
            (saved.shrunk, colours(&saved.path)),
            (Some((640, 360)), SDR)
        );
        for ((_, new), (_, old)) in pictures(&saved.path).iter().zip(&original).step_by(20) {
            let old = old
                .chunks_exact(2)
                .map(|v| u16::from_le_bytes([v[0], v[1]]) / 4);
            let sum: u64 = new
                .iter()
                .zip(old)
                .map(|(a, b)| u64::from(u16::from(*a).abs_diff(b)))
                .sum();
            let difference = sum as f64 / new.len() as f64;
            assert!(difference < 6.0, "{difference}");
        }
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
    }

    #[test]
    fn levels_apply_within_the_limit_and_in_the_expected_size() {
        let source = sample("limit-levels", &format!("{NVENC} -b:v 12M"));
        let before = sound(&source);
        let no = AtomicBool::new(false);
        let part = &[(1_250_000, 5_000_000)][..];
        let parts = &[(1_000_000, 2_500_000), (3_750_000, 5_500_000)][..];
        let merged = Mp4 {
            merge_audio: true,
            ..Mp4::default()
        };
        let limited = |options| Mp4 {
            limit: Some(1_000_000),
            ..options
        };
        for (ranges, levels, options, count) in [
            (&[][..], [0.0, 0.5], Mp4::default(), 1),
            (part, [2.0, 0.5], Mp4::default(), 2),
            (part, [2.0, 0.5], merged, 1),
            (part, [0.0, 0.0], merged, 0),
            (&[][..], [0.0, 0.5], limited(Mp4::default()), 1),
            (parts, [1.0, 0.5], limited(Mp4::default()), 2),
            (parts, [0.0, 0.5], limited(merged), 1),
            (part, [2.0, 0.5], limited(merged), 1),
            (part, [0.0, 0.0], limited(merged), 0),
        ] {
            let shrink = Shrink {
                source: &source,
                part: Path::new(""),
                ranges,
                options,
                levels: &levels,
                cancelled: &no,
            };
            let expected = shrink.expect().unwrap();
            let target = Target::Mp4(options);
            let saved = save(&source, ranges, &levels, target, None, |_| {}, &no).unwrap();
            let size = std::fs::metadata(&saved.path).unwrap().len();
            let error = expected.bytes as f64 / size as f64 - 1.0;
            assert!(error.abs() < 0.2, "{expected:?} {size} {levels:?}");
            assert!(options.limit.is_none_or(|limit| size <= limit), "{size}");
            assert_eq!(expected.copied, options.limit.is_none());
            let after = sound(&saved.path);
            assert_eq!(after.len(), count);
            if let Some(track) = after.last() {
                let begin = ranges.first().map_or(0, |part| part.0 * RATE / SECOND) as usize;
                let (loud, _) = tone(&before[1][begin + 4_800..][..48_000], 880.0);
                let (new_loud, _) = tone(&track[4_800..][..48_000], 880.0);
                assert!((new_loud / loud - 0.5).abs() < 0.03, "{new_loud} {loud}");
            }
            std::fs::remove_file(saved.path).unwrap();
        }
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
    }

    #[test]
    fn the_picture_size_follows_the_quantiser() {
        let all = sizes((3840, 2160));
        assert_eq!(
            all,
            [
                (3840, 2160),
                (2560, 1440),
                (1920, 1080),
                (1280, 720),
                (854, 480)
            ]
        );
        assert_eq!(sizes((3440, 1440))[1], (2580, 1080));
        assert_eq!(sizes((608, 1080))[1], (480, 852));
        assert_eq!(sizes((640, 360)), [(640, 360)]);
        // Averages as measured: blocks cost more in larger pictures, so a calm scene stays in full size and a
        // fast one ends at 720p, even with a higher quantiser than would be good enough at 1080p.
        assert_eq!(better_size(&all, 2, 23.0), 0);
        assert_eq!(better_size(&all, 2, 36.5), 2);
        assert_eq!(better_size(&all, 2, 41.0), 3);
        assert_eq!(better_size(&all, 4, 33.0), 3);
        assert_eq!(better_size(&all, 0, 66.0), 4);
        assert!(nearly_fits_larger(&all, 3, 35.0));
        assert!(!nearly_fits_larger(&all, 3, 37.0));
        assert!(!nearly_fits_larger(&all, 0, 20.0));
        let limits = [(3840, 2160), (1600, 900), (608, 1080), (854, 480)]
            .map(|size| for_size(&MAX_QP, size));
        assert_eq!(limits, [33.0, 38.0, 43.0, 43.0]);
    }
}
