//! Saves a recording or a part of it as a new file (ARCHITECTURE s8). Packets are copied; only the
//! pictures between an exact start and the next key picture, and audio tracks that are merged or made
//! louder or quieter, are encoded again. A file with a size limit is made by `shrink.rs`. The original
//! is only read.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use ffmpeg_next as ffmpeg;
use ffmpeg_next::software::scaling;
use ffmpeg_next::{
    ChannelLayout, Dictionary, Packet, Rational, codec, encoder, format, frame, media, picture,
};
use latch_shared::matching::{
    hevc_parameter_sets, matching_encoder, same_decoding, stored_picture, without_parameter_sets,
};
use latch_shared::{VideoCodec, latch_name};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS};
use windows::Win32::Storage::FileSystem::{MOVE_FILE_FLAGS, MoveFileExW};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};
use windows::core::HSTRING;

use crate::player::{Mix, Track, level, micros, text, to_samples, worker_threads};
use crate::shrink::{self, Shrink};
use crate::speaker::RATE;

/// Times are microseconds. MKV rounds them to milliseconds.
pub const ROUNDING: i64 = 1_000;
pub const SECOND: i64 = 1_000_000;
/// Later than any recording ends (over 11 days).
pub const NO_END: i64 = 1_000_000 * SECOND;
/// Higher than recordings use, because the sound is encoded a second time.
pub const MERGED_BIT_RATE: usize = 256_000;
/// A track that has no sound for this long is filled with silence while the pictures go on. FFmpeg
/// stores sound at most 10 s away from its pictures, and usually less than one.
const SILENT: i64 = 8 * SECOND;
/// Share of the progress for joining parts before they are encoded.
const JOINING: f32 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Target {
    /// Like the recording, with all its tracks.
    Mkv,
    /// For sharing: the index is at the front, so that sites can play it while it loads.
    Mp4(Mp4),
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Mp4 {
    pub merge_audio: bool,
    /// The largest size in bytes. If a copy would be larger, the pictures are encoded again.
    pub limit: Option<u64>,
    /// A fixed picture size; else the recording's own, or with a limit the one that looks best.
    pub picture: Option<(u32, u32)>,
    /// HEVC and AV1 are encoded as H.264, which every player and site takes.
    pub h264: bool,
    /// The picture size that `Shrink::expect` found: where to begin.
    pub expected: Option<(u32, u32)>,
}

impl Target {
    fn extension(self) -> &'static str {
        match self {
            Self::Mkv => "mkv",
            Self::Mp4(_) => "mp4",
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Saved {
    pub path: PathBuf,
    /// The file starts this much before the mark, and why.
    pub early: Option<(i64, String)>,
    /// The picture size, if everything was encoded again to keep the size limit.
    pub shrunk: Option<(u32, u32)>,
}

/// Saves parts of a recording joined in one file or, without any, the whole recording. A part is the
/// times of its first and last picture from the start of the file, both included. The file appears
/// under its name only when it is complete. `levels` are explained at `player::level`; tracks with level
/// 0 are left out. Without a `name` (no extension) it is named after the recording.
pub fn save(
    source: &Path,
    ranges: &[(i64, i64)],
    levels: &[f32],
    target: Target,
    name: Option<&str>,
    mut progress: impl FnMut(f32),
    cancelled: &AtomicBool,
) -> Result<Saved, String> {
    // A game may be running; copying needs little processor time anyway.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    let new = NewFile {
        source,
        clip: !ranges.is_empty(),
        target,
        name,
    };
    let mut part = new.path(1).into_os_string();
    part.push(".part");
    let part = PathBuf::from(part);
    let encoded = match target {
        Target::Mp4(options) => {
            shrink::converts(source, &options)?
                || options.limit.is_some()
                || options.picture.is_some()
        }
        Target::Mkv => false,
    };
    let written = match target {
        Target::Mp4(options) if encoded => {
            let encode = |source: &Path, ranges: &[_], progress: &mut dyn FnMut(f32)| {
                let job = Shrink {
                    source,
                    part: &part,
                    ranges,
                    options,
                    levels,
                    cancelled,
                };
                job.run(progress)
            };
            if ranges.len() > 1 {
                // Joined as they are first, which is quick, so that all passes read one plain file and the
                // sound is encoded only once.
                let joined = part.with_extension("joined.part");
                let join = |share: f32| progress(share * JOINING);
                let made = write(source, &joined, ranges, &[], Target::Mkv, join, cancelled);
                let made = made.and_then(|early| {
                    let mut rest = |share: f32| progress(JOINING + share * (1.0 - JOINING));
                    encode(&joined, &[], &mut rest).map(|size| (early, size))
                });
                let _ = std::fs::remove_file(&joined);
                made
            } else {
                encode(source, ranges, &mut progress).map(|size| (None, size))
            }
        }
        _ => write(source, &part, ranges, levels, target, progress, cancelled)
            .map(|early| (early, None)),
    };
    let saved = written.and_then(|(early, shrunk)| {
        let path = new.publish(&part)?;
        Ok(Saved {
            path,
            early,
            shrunk,
        })
    });
    if saved.is_err() {
        let _ = std::fs::remove_file(&part);
    }
    saved
}

/// Where a new file goes.
pub struct NewFile<'a> {
    pub source: &'a Path,
    pub clip: bool,
    pub target: Target,
    pub name: Option<&'a str>,
}

impl NewFile<'_> {
    /// `<name>_Clip.mkv`, then `<name>_Clip_02.mkv`; a whole recording keeps its name as an MP4. The
    /// storage limit leaves clips and MP4 files alone.
    fn path(&self, number: u32) -> PathBuf {
        let stem = self.source.file_stem().unwrap_or_default();
        let stem = stem.to_string_lossy();
        let (base, kind) = match (self.name, self.clip || self.target == Target::Mkv) {
            (Some(name), _) => (name, ""),
            (None, true) => (clip_source(&stem).unwrap_or(&stem), "_Clip"),
            (None, false) => (&*stem, ""),
        };
        let extension = self.target.extension();
        self.source.with_file_name(match number {
            1 => format!("{base}{kind}.{extension}"),
            _ => format!("{base}{kind}_{number:02}.{extension}"),
        })
    }

    /// An MKV and an MP4 share a name only if they show the same.
    fn shares_a_name(&self, path: &Path) -> bool {
        let other = path.with_extension(match self.target {
            Target::Mkv => "mp4",
            Target::Mp4(_) => "mkv",
        });
        other.exists() && (self.clip || other != self.source)
    }

    /// The first name that is free now, without the extension, and none of `taken` (in lower case).
    pub fn suggestion(&self, taken: &[String]) -> String {
        let free = |path: &PathBuf| {
            let name = path.file_stem().unwrap_or_default().to_string_lossy();
            !taken.contains(&name.to_lowercase()) && !path.exists() && !self.shares_a_name(path)
        };
        let path = (1..1000).map(|number| self.path(number)).find(free);
        let path = path.unwrap_or_else(|| self.path(1));
        path.file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }

    /// What is wrong with the chosen name.
    pub fn check(&self) -> Result<(), String> {
        check_name(self.name.unwrap_or_default())?;
        let path = self.path(1);
        if path.exists() || self.shares_a_name(&path) {
            return Err("There is already a file with this name.".into());
        }
        let folder = self.source.parent().and_then(Path::file_name);
        let folder = folder.unwrap_or_default().to_string_lossy();
        if self.target == Target::Mkv
            && latch_name(&folder, self.name.unwrap_or_default()).is_some()
        {
            // The storage limit would delete it like one.
            return Err("Latch gives names like this to recordings. Choose another one.".into());
        }
        Ok(())
    }

    /// Gives the finished file the first free name. Never replaces a file.
    fn publish(&self, part: &Path) -> Result<PathBuf, String> {
        let from = HSTRING::from(part.as_os_str());
        for path in (1..1000).map(|number| self.path(number)) {
            if self.shares_a_name(&path) {
                continue;
            }
            let to = HSTRING::from(path.as_os_str());
            match unsafe { MoveFileExW(&from, &to, MOVE_FILE_FLAGS(0)) } {
                Ok(()) => return Ok(path),
                Err(error)
                    if [ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS]
                        .iter()
                        .any(|exists| error.code() == exists.to_hresult()) => {}
                Err(error) => {
                    return Err(format!("The file could not be saved: {}", error.message()));
                }
            }
        }
        Err("There are too many files made from this recording.".into())
    }
}

/// What is wrong with a name (without extension) that the user chose for a file.
pub fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("Enter a file name.".into());
    }
    if name.contains(|c: char| c.is_control() || r#"<>:"/\|?*"#.contains(c)) {
        return Err(r#"A file name cannot contain < > : " / \ | ? *"#.into());
    }
    // Windows would drop it.
    if name.ends_with('.') {
        return Err("A file name cannot end with a dot.".into());
    }
    let device = name.split('.').next().unwrap_or_default().trim_end();
    let device = device.to_ascii_uppercase();
    let numbered = ["COM", "LPT"].iter().any(|port| {
        let number = device.strip_prefix(port);
        number.is_some_and(|n| n.len() == 1 && n.as_bytes()[0].is_ascii_digit())
    });
    if numbered || ["CON", "PRN", "AUX", "NUL"].contains(&&*device) {
        return Err("Windows does not allow this file name.".into());
    }
    if name.encode_utf16().count() > 200 {
        return Err("This file name is too long.".into());
    }
    Ok(())
}

/// The name of the recording that a clip was made from; `None` if it is not a clip's name.
pub fn clip_source(stem: &str) -> Option<&str> {
    let (base, number) = stem.rsplit_once("_Clip")?;
    let numbered = number.strip_prefix('_').is_some_and(|digits| {
        !digits.is_empty() && digits.bytes().all(|digit| digit.is_ascii_digit())
    });
    (number.is_empty() || numbered).then_some(base)
}

/// One stream that is kept.
struct Kept {
    stream: usize,
    /// Its track in the new file.
    track: usize,
    video: bool,
    /// Which one of the sounds that are encoded again it goes to; `None` if it is copied.
    merge: Option<usize>,
    from: Rational,
    to: Rational,
    finished: bool,
    /// Where its sound ends in the new file so far.
    end: Option<i64>,
    /// Moves the sound of a further part so that it follows the part before without a gap.
    shift: Option<i64>,
}

impl Kept {
    fn new(
        stream: &format::stream::Stream,
        track: usize,
        video: bool,
        merge: Option<usize>,
    ) -> Self {
        Self {
            stream: stream.index(),
            track,
            video,
            merge,
            from: stream.time_base(),
            to: stream.time_base(),
            finished: false,
            end: None,
            shift: None,
        }
    }

    /// When a block of a copied track that belongs at `at` in the new file starts there; `None` if it is
    /// left out. Blocks are whole (21 ms), so where parts meet the sound is moved by less than one, each
    /// time anew.
    fn place(&mut self, at: i64, length: i64, first_part: bool) -> Option<i64> {
        let shift = match (self.shift, self.end) {
            (Some(shift), _) => shift,
            (None, Some(end)) if !first_part => {
                if at < end - length / 2 {
                    return None;
                }
                // Further away there is no sound at the start of the part.
                Some(end - at)
                    .filter(|shift| shift.abs() <= length)
                    .unwrap_or(0)
            }
            _ => 0,
        };
        self.shift = Some(shift);
        self.end = Some(at + shift + length);
        Some(at + shift)
    }
}

/// The error of a copy that would be larger than the limit.
pub const TOO_LARGE: &str = "The file would be too large.";
pub const CANCELLED: &str = "Cancelled; nothing was saved.";

/// The audio streams that are not muted, with their levels.
pub fn audible(input: &format::context::Input, levels: &[f32]) -> Vec<(usize, f32)> {
    let audio = input
        .streams()
        .filter(|stream| stream.parameters().medium() == media::Type::Audio);
    audio
        .enumerate()
        .map(|(number, stream)| (stream.index(), level(levels, number)))
        .filter(|(_, level)| *level > 0.0)
        .collect()
}

/// The name and other details of a track for a new file.
pub fn tags(stream: &format::stream::Stream, mp4: bool) -> Dictionary<'static> {
    let mut tags = stream.metadata().to_owned();
    let title = tags.get("title").filter(|title| !title.is_empty());
    if let (true, Some(title)) = (mp4, title.map(str::to_owned)) {
        // Where most programs look for it in an MP4.
        tags.set("handler_name", &title);
    }
    tags
}

/// Returns by how much the file (or a part in it) starts too early, and why.
pub fn write(
    source: &Path,
    path: &Path,
    ranges: &[(i64, i64)],
    levels: &[f32],
    target: Target,
    mut progress: impl FnMut(f32),
    cancelled: &AtomicBool,
) -> Result<Option<(i64, String)>, String> {
    ffmpeg::init().map_err(text)?;
    let mut input =
        format::input(source).map_err(|error| format!("Cannot read this file: {error}"))?;
    let origin = unsafe { (*input.as_ptr()).start_time }.max(0);
    let length = match ranges {
        [] => input.duration(),
        ranges => ranges.iter().map(|(first, last)| last - first).sum(),
    };
    let video = input
        .streams()
        .best(media::Type::Video)
        .ok_or("This file has no video.")?;
    let (video_stream, rate) = (video.index(), video.avg_frame_rate());
    let interval = picture_interval(rate);
    let parameters = video.parameters();
    if ranges.len() > 1 && unsafe { (*parameters.as_ptr()).video_delay } > 0 {
        return Err("Parts of this file cannot be joined, because its pictures are stored in another order than shown. Save them separately.".into());
    }

    let mp4 = target != Target::Mkv;
    // Apple's players want HEVC as `hvc1`, which allows parameter sets only in the file's header.
    let hvc1 = mp4 && parameters.id() == codec::Id::HEVC;
    let sets = match hvc1 {
        true => hevc_parameter_sets(extradata(&parameters)),
        false => Vec::new(),
    };
    let muxer = if mp4 { "mp4" } else { "matroska" };
    let mut output = format::output_as(path, muxer).map_err(cannot_write)?;
    let audible = audible(&input, levels);
    // A single track needs no merging.
    let merged = audible.len() > 1
        && matches!(
            target,
            Target::Mp4(Mp4 {
                merge_audio: true,
                ..
            })
        );
    // The sounds that are encoded again, and their tracks in the new file.
    let mut merges: Vec<(Merge, usize)> = Vec::new();
    let limit = match target {
        Target::Mp4(options) => options.limit.unwrap_or(u64::MAX),
        Target::Mkv => u64::MAX,
    };
    let mut size = 0;
    let mut kept: Vec<Kept> = Vec::new();
    for stream in input.streams() {
        let video = stream.index() == video_stream;
        let level = audible.iter().find(|(index, _)| *index == stream.index());
        let level = match level {
            Some((_, level)) => *level,
            None if video => 1.0,
            None => continue,
        };
        let track = output.nb_streams() as usize;
        let encoded = !video && (merged || level != 1.0);
        if encoded {
            let decoder = Track::open(&stream)
                .map_err(|error| format!("An audio track cannot be decoded: {error}"))?;
            if let (true, Some((merge, track))) = (merged, merges.first_mut()) {
                merge.add_track(decoder, level);
                kept.push(Kept::new(&stream, *track, video, Some(0)));
                continue;
            }
            let mut merge = Merge::new(MERGED_BIT_RATE)?;
            merge.add_track(decoder, level);
            merges.push((merge, track));
        }
        let mut new = output
            .add_stream(encoder::find(codec::Id::None))
            .map_err(text)?;
        if let (true, Some((merge, _))) = (encoded, merges.last()) {
            new.set_parameters(&merge.encoder);
            new.set_time_base(Rational(1, RATE as i32));
        } else {
            new.set_parameters(stream.parameters());
            new.set_time_base(stream.time_base());
            new.set_avg_frame_rate(stream.avg_frame_rate());
            let tag = match video && hvc1 {
                true => u32::from_le_bytes(*b"hvc1"),
                false => 0,
            };
            unsafe { (*(*new.as_mut_ptr()).codecpar).codec_tag = tag };
        }
        // A merged track is none of the recording's.
        if video || !merged {
            new.set_metadata(tags(&stream, mp4));
            unsafe { (*new.as_mut_ptr()).disposition = (*stream.as_ptr()).disposition };
        }
        let merge = encoded.then(|| merges.len() - 1);
        kept.push(Kept::new(&stream, track, video, merge));
    }
    let mut options = Dictionary::new();
    if mp4 {
        // shortcut: FFmpeg moves the data once more at the end to make room for the index, which cannot
        // be cancelled; reserve the room (`moov_size`) if that takes too long for large files.
        options.set("movflags", "+faststart");
    }
    output.write_header_with(options).map_err(cannot_write)?;
    for kept in &mut kept {
        kept.to = output
            .stream(kept.track)
            .ok_or("A track is missing.")?
            .time_base();
    }

    let mut early = None;
    let mut shown = 0;
    // Where the current part starts in the new file.
    let mut offset = 0;
    let whole = [(0, NO_END)];
    let parts = if ranges.is_empty() { &whole } else { ranges };
    for (number, (first, last)) in parts.iter().enumerate() {
        let (first, last) = (first + origin, last + origin);
        for kept in &mut kept {
            (kept.finished, kept.shift) = (false, None);
        }
        // A little before, as the first block of sound needs the one before it.
        let from = (first - SECOND / 10).max(origin);
        input
            .seek(from, ..from)
            .or_else(|_| input.seek(from, ..))
            .map_err(|error| format!("Cannot go to the start: {error}"))?;

        // Held back until it is known where the clip starts.
        let mut pictures: Vec<Packet> = Vec::new();
        let mut sound: Vec<(usize, Packet)> = Vec::new();
        let mut start = None;
        loop {
            if cancelled.load(Ordering::Relaxed) {
                return Err(CANCELLED.into());
            }
            let mut packet = Packet::empty();
            let packet = match packet.read(&mut input) {
                Ok(()) => Some(packet),
                // The reader continues after damaged data.
                Err(ffmpeg::Error::InvalidData) => continue,
                Err(ffmpeg::Error::Eof) => None,
                Err(error) => return Err(format!("The recording could not be read: {error}")),
            };
            let index = packet
                .as_ref()
                .map(|packet| kept.iter().position(|kept| kept.stream == packet.stream()));
            if index == Some(None) {
                continue;
            }
            let mut current = packet.zip(index.flatten());
            if let Some((packet, index)) = &mut current
                && kept[*index].video
                && let Some(data) = without_parameter_sets(packet.data().unwrap_or_default(), &sets)
            {
                *packet = with_data(packet, &data);
            }
            let time =
                |packet: &Packet, base| packet.dts().or(packet.pts()).map(|t| micros(t, base));

            if start.is_none() {
                if let Some((packet, index)) = current.as_ref() {
                    let kept = &kept[*index];
                    let at = time(packet, kept.from).unwrap_or(0);
                    if !kept.video {
                        sound.push((*index, packet.clone()));
                        continue;
                    }
                    let key = packet.is_key();
                    if at <= last + ROUNDING && !(key && at >= first - ROUNDING) {
                        if key {
                            pictures.clear();
                        }
                        pictures.push(packet.clone());
                        continue;
                    }
                }
                // The next key picture, the end of the clip or the end of the file was reached.
                let video = kept.iter().position(|kept| kept.video).unwrap_or(0);
                let base = kept[video].from;
                let wanted = |packet: &Packet| {
                    time(packet, base).is_some_and(|time| time >= first - ROUNDING)
                };
                if pictures.iter().any(wanted) {
                    let head = Head {
                        base,
                        rate,
                        range: (first - ROUNDING, last + ROUNDING),
                    };
                    match head.encode(parameters.clone(), &pictures) {
                        Ok(encoded) => pictures = encoded,
                        Err(error) => {
                            let from = pictures[0].pts().map_or(first, |time| micros(time, base));
                            if early.as_ref().is_none_or(|(most, _)| *most < first - from) {
                                early = Some((first - from, error));
                            }
                        }
                    }
                } else {
                    pictures.clear();
                }
                let begin = pictures
                    .first()
                    .or(current
                        .as_ref()
                        .filter(|(packet, index)| {
                            kept[*index].video
                                && time(packet, base).is_some_and(|at| at <= last + ROUNDING)
                        })
                        .map(|(packet, _)| packet))
                    .and_then(|packet| packet.pts().or(packet.dts()))
                    .map(|time| micros(time, base))
                    .ok_or("There is nothing to save between these points.")?;
                start = Some(begin);
                for packet in pictures.drain(..) {
                    put(&mut output, packet, &kept[video], begin - offset)?;
                }
                for (merge, _) in &mut merges {
                    merge.start(begin, last + interval);
                }
                for (index, packet) in sound.drain(..) {
                    let at = time(&packet, kept[index].from).unwrap_or(0);
                    if let Some(merge) = kept[index].merge {
                        // Also the sound before the start: the decoder needs the block before.
                        merges[merge].0.add(&packet, at)?;
                    } else if at < last + interval && (at >= begin || number > 0) {
                        put_sound(
                            &mut output,
                            packet,
                            &mut kept[index],
                            begin - offset,
                            number,
                        )?;
                    }
                }
            }

            let (Some((packet, index)), Some(begin)) = (current, start) else {
                break;
            };
            let at = time(&packet, kept[index].from).unwrap_or(0);
            let end = if kept[index].video {
                last + ROUNDING + 1
            } else {
                last + interval
            };
            if at >= end {
                kept[index].finished = true;
                // A track without sound for a while does not keep the rest of the file being read.
                if kept.iter().all(|kept| kept.finished) || at > last + 2 * SECOND {
                    break;
                }
                continue;
            }
            // Reordered pictures are decoded before they are shown.
            let shown_at = packet
                .pts()
                .map_or(at, |time| micros(time, kept[index].from));
            if kept[index].video {
                for (merge, track) in &mut merges {
                    merge.fill(at - SILENT)?;
                    merge.put(&mut output, *track)?;
                }
            }
            if let Some(merge) = kept[index].merge {
                let (merge, track) = &mut merges[merge];
                merge.add(&packet, at)?;
                merge.put(&mut output, *track)?;
            } else if shown_at >= begin {
                size += packet.size() as u64;
                if size > limit {
                    return Err(TOO_LARGE.into());
                }
                match kept[index].video {
                    true => put(&mut output, packet, &kept[index], begin - offset)?,
                    false => put_sound(
                        &mut output,
                        packet,
                        &mut kept[index],
                        begin - offset,
                        number,
                    )?,
                }
                let percent = ((at - begin + offset) * 100 / length.max(1)).min(100);
                if percent > shown {
                    shown = percent;
                    progress(percent as f32 / 100.0);
                }
            }
        }
        let begin = start.ok_or("There is nothing to save between these points.")?;
        offset += last + interval - begin;
        for kept in &mut kept {
            // Also if its sound ended before the part did.
            kept.end = Some(kept.end.unwrap_or(0).max(offset));
        }
        if number + 1 < parts.len() {
            for (merge, track) in &mut merges {
                merge.finish_part()?;
                merge.put(&mut output, *track)?;
            }
        }
    }
    for (merge, track) in &mut merges {
        merge.finish()?;
        merge.put(&mut output, *track)?;
    }
    output.write_trailer().map_err(cannot_write)?;
    Ok(early)
}

/// The header of a stream; empty if there is none.
fn extradata(parameters: &codec::Parameters) -> &[u8] {
    unsafe {
        let raw = parameters.as_ptr();
        match (*raw).extradata.is_null() {
            true => &[],
            false => std::slice::from_raw_parts((*raw).extradata, (*raw).extradata_size as usize),
        }
    }
}

/// The same packet with other data.
fn with_data(packet: &Packet, data: &[u8]) -> Packet {
    let mut new = Packet::copy(data);
    new.set_stream(packet.stream());
    new.set_pts(packet.pts());
    new.set_dts(packet.dts());
    new.set_duration(packet.duration());
    new.set_flags(packet.flags());
    new
}

pub fn cannot_write(error: ffmpeg::Error) -> String {
    format!("The file could not be written: {error}")
}

pub fn picture_interval(rate: Rational) -> i64 {
    if rate.numerator() <= 0 || rate.denominator() <= 0 {
        return SECOND / 60;
    }
    SECOND * i64::from(rate.denominator()) / i64::from(rate.numerator())
}

fn put(
    output: &mut format::context::Output,
    mut packet: Packet,
    kept: &Kept,
    begin: i64,
) -> Result<(), String> {
    use ffmpeg::Rescale;
    let begin = begin.rescale(Rational(1, SECOND as i32), kept.from);
    packet.set_pts(packet.pts().map(|time| time - begin));
    packet.set_dts(packet.dts().map(|time| time - begin));
    packet.rescale_ts(kept.from, kept.to);
    packet.set_stream(kept.track);
    packet.set_position(-1);
    packet.write_interleaved(output).map_err(cannot_write)
}

/// `put` for a block of a copied audio track.
fn put_sound(
    output: &mut format::context::Output,
    packet: Packet,
    kept: &mut Kept,
    begin: i64,
    part: usize,
) -> Result<(), String> {
    let at = micros(packet.pts().or(packet.dts()).unwrap_or(0), kept.from) - begin;
    let length = micros(packet.duration(), kept.from);
    match kept.place(at, length, part == 0) {
        Some(place) => put(output, packet, kept, begin + at - place),
        None => Ok(()),
    }
}

/// Audio tracks added up in one, or a single one, with the levels the user chose: no automatic levelling,
/// only what goes beyond full scale is clipped, like the engine's mixed track. Positions count samples from the start of the recording.
/// shortcut: the result is stereo, and mono becomes 3 dB quieter in it (Latch records stereo); keep the channels of the
/// recording if others are made.
pub struct Merge {
    tracks: Vec<Track>,
    levels: Vec<f32>,
    mix: Mix,
    pub encoder: encoder::Audio,
    /// Encoded blocks; times count samples from the start of the new file.
    pub packets: Vec<Packet>,
    end: i64,
    /// How far the recording was read.
    read: i64,
    waiting: Vec<[f32; 2]>,
    /// Samples given to the encoder.
    sent: i64,
}

impl Merge {
    pub fn new(bit_rate: usize) -> Result<Self, String> {
        let codec = encoder::find(codec::Id::AAC).ok_or("FFmpeg has no AAC encoder.")?;
        let mut encoder = codec::context::Context::new_with_codec(codec)
            .encoder()
            .audio()
            .map_err(text)?;
        encoder.set_rate(RATE as i32);
        encoder.set_channel_layout(ChannelLayout::STEREO);
        encoder.set_format(format::Sample::F32(format::sample::Type::Planar));
        encoder.set_bit_rate(bit_rate);
        encoder.set_time_base(Rational(1, RATE as i32));
        encoder.set_flags(codec::Flags::GLOBAL_HEADER);
        // At this rate twice as fast as the default (45 times real time) and closer to the original.
        let mut options = Dictionary::new();
        options.set("aac_coder", "fast");
        Ok(Self {
            tracks: Vec::new(),
            levels: Vec::new(),
            mix: Mix::default(),
            encoder: encoder.open_as_with(codec, options).map_err(text)?,
            packets: Vec::new(),
            end: 0,
            read: 0,
            waiting: Vec::new(),
            sent: 0,
        })
    }

    pub fn add_track(&mut self, track: Track, level: f32) {
        self.tracks.push(track);
        self.levels.push(level);
    }

    /// Can be used again for the next part, after `finish_part`.
    pub fn start(&mut self, begin: i64, end: i64) {
        for track in &mut self.tracks {
            track.flush();
        }
        self.read = 0;
        self.mix = Mix::new(self.tracks.len());
        self.mix.levels.clone_from(&self.levels);
        self.mix.reset(to_samples(begin));
        self.end = to_samples(end);
    }

    /// Decodes a packet that was read at the time `at`.
    pub fn add(&mut self, packet: &Packet, at: i64) -> Result<(), String> {
        let track = self.tracks.iter().position(|t| t.stream == packet.stream());
        let track = track.ok_or("An audio track is missing.")?;
        self.tracks[track].decode(packet, 0, &mut self.mix, track);
        self.read = self.read.max(to_samples(at));
        self.encode(self.mix.ready(self.read, false))
    }

    /// Encodes at least up to `time`, with silence where no sound was read.
    fn fill(&mut self, time: i64) -> Result<(), String> {
        self.encode(to_samples(time))
    }

    /// Encodes up to the end of the part, with silence if the sound is shorter.
    fn finish_part(&mut self) -> Result<(), String> {
        self.encode(self.end)
    }

    pub fn finish(&mut self) -> Result<(), String> {
        self.encode(self.mix.ready(self.read, true))?;
        let rest = std::mem::take(&mut self.waiting);
        if !rest.is_empty() {
            self.send(&rest)?;
        }
        self.encoder.send_eof().map_err(text)?;
        self.receive();
        Ok(())
    }

    /// Encodes the mix up to `ready`, in whole blocks.
    fn encode(&mut self, ready: i64) -> Result<(), String> {
        let ready = ready.min(self.end);
        let count = (ready - self.mix.start).max(0) as usize;
        self.waiting.extend(self.mix.take(count, ready));
        let mut waiting = std::mem::take(&mut self.waiting);
        let blocks = waiting.chunks_exact(self.encoder.frame_size() as usize);
        let rest = blocks.remainder().len();
        for block in blocks {
            self.send(block)?;
            self.receive();
        }
        waiting.drain(..waiting.len() - rest);
        self.waiting = waiting;
        Ok(())
    }

    fn send(&mut self, samples: &[[f32; 2]]) -> Result<(), String> {
        let planar = format::Sample::F32(format::sample::Type::Planar);
        let mut block = frame::Audio::new(planar, samples.len(), ChannelLayout::STEREO);
        block.set_rate(RATE as u32);
        block.set_pts(Some(self.sent));
        for channel in 0..2 {
            for (to, from) in block.plane_mut::<f32>(channel).iter_mut().zip(samples) {
                *to = from[channel].clamp(-1.0, 1.0);
            }
        }
        self.sent += samples.len() as i64;
        self.encoder.send_frame(&block).map_err(text)
    }

    fn receive(&mut self) {
        let mut packet = Packet::empty();
        while self.encoder.receive_packet(&mut packet).is_ok() {
            self.packets
                .push(std::mem::replace(&mut packet, Packet::empty()));
        }
    }

    /// Writes what is encoded so far.
    fn put(&mut self, output: &mut format::context::Output, track: usize) -> Result<(), String> {
        let base = output
            .stream(track)
            .ok_or("A track is missing.")?
            .time_base();
        for mut packet in self.packets.drain(..) {
            packet.rescale_ts(Rational(1, RATE as i32), base);
            packet.set_stream(track);
            packet.write_interleaved(output).map_err(cannot_write)?;
        }
        Ok(())
    }
}

/// The pictures from an exact start up to the next key picture, encoded again so that they need no
/// earlier ones. They are stored under the recording's own header, so the encoder has to work exactly
/// like the one that made the recording. Latch's does (the same NVENC settings); for other files the
/// headers differ and the clip starts at the key picture before instead.
struct Head {
    base: Rational,
    rate: Rational,
    /// Wanted times, both included.
    range: (i64, i64),
}

impl Head {
    fn encode(
        &self,
        parameters: codec::Parameters,
        packets: &[Packet],
    ) -> Result<Vec<Packet>, String> {
        let codec = match parameters.id() {
            codec::Id::H264 => VideoCodec::H264,
            codec::Id::HEVC => VideoCodec::Hevc,
            codec::Id::AV1 => VideoCodec::Av1,
            _ => return Err("it was not recorded by Latch".into()),
        };
        let config = extradata(&parameters).to_vec();
        let mut context = codec::context::Context::from_parameters(parameters).map_err(text)?;
        context.set_threading(codec::threading::Config {
            kind: codec::threading::Type::Frame,
            count: worker_threads(),
        });
        let mut decoder = context.decoder().video().map_err(text)?;
        let deep = match decoder.format() {
            format::Pixel::YUV420P => false,
            format::Pixel::YUV420P10LE => true,
            _ => return Err("it was not recorded by Latch".into()),
        };
        if decoder.has_b_frames() {
            return Err("it was not recorded by Latch".into());
        }
        // The encoder takes 10-bit pictures only in this order of the same values.
        let mut reorder = match deep {
            true => Some(reorder(&decoder)?),
            false => None,
        };
        let mut encoder = self.encoder(codec, &decoder, deep)?;
        let header = unsafe {
            let raw = encoder.as_ptr();
            if (*raw).extradata.is_null() {
                return Err("the encoder gave no header".into());
            }
            std::slice::from_raw_parts((*raw).extradata, (*raw).extradata_size as usize)
        };
        // Copied pictures of such a file would have another form than the new ones.
        let annex_b = config.starts_with(&[0, 0]);
        if annex_b || !same_decoding(codec, &config, header) {
            return Err("it was recorded with other encoder settings".into());
        }

        let inside = |time: Option<i64>| {
            time.is_some_and(|time| {
                (self.range.0..=self.range.1).contains(&micros(time, self.base))
            })
        };
        let store = |packet: &Packet| {
            let data = packet.data().unwrap_or_default();
            stored_picture(codec, &config, packet.is_key(), data)
        };
        let mut encoded = Vec::new();
        let mut count = 0;
        for packet in packets.iter().map(Some).chain([None]) {
            match packet {
                Some(packet) => decoder.send_packet(packet),
                None => decoder.send_eof(),
            }
            .map_err(text)?;
            let mut picture = frame::Video::empty();
            while decoder.receive_frame(&mut picture).is_ok() {
                if inside(picture.timestamp()) {
                    let time = picture.timestamp();
                    let mut reordered = frame::Video::empty();
                    let picture = match &mut reorder {
                        Some(reorder) => {
                            reorder.run(&picture, &mut reordered).map_err(text)?;
                            &mut reordered
                        }
                        None => &mut picture,
                    };
                    picture.set_pts(time);
                    picture.set_kind(picture::Type::None);
                    encoder.send_frame(picture).map_err(text)?;
                    count += 1;
                    receive(&mut encoder, packets, &store, &mut encoded)?;
                }
            }
        }
        encoder.send_eof().map_err(text)?;
        receive(&mut encoder, packets, &store, &mut encoded)?;
        let expected = packets.iter().filter(|packet| inside(packet.pts())).count();
        if count != expected || encoded.len() != expected {
            return Err("some of its pictures are damaged".into());
        }
        Ok(encoded)
    }

    fn encoder(
        &self,
        codec: VideoCodec,
        source: &codec::decoder::Video,
        deep: bool,
    ) -> Result<encoder::Video, String> {
        let (name, options) = matching_encoder(codec, deep);
        let codec = encoder::find_by_name(name).ok_or("there is no NVIDIA encoder")?;
        let mut encoder = codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()
            .map_err(text)?;
        encoder.set_width(source.width());
        encoder.set_height(source.height());
        encoder.set_format(match deep {
            true => format::Pixel::P010LE,
            false => source.format(),
        });
        encoder.set_time_base(self.base);
        encoder.set_frame_rate(Some(self.rate));
        encoder.set_max_b_frames(0);
        // As `nvenc.rs`: a key picture every two seconds.
        encoder.set_gop((2 * SECOND / picture_interval(self.rate).max(1)) as u32);
        encoder.set_flags(codec::Flags::GLOBAL_HEADER);
        // AV1 has the colours in its header.
        unsafe {
            let (to, from) = (encoder.as_mut_ptr(), source.as_ptr());
            (*to).color_primaries = (*from).color_primaries;
            (*to).color_trc = (*from).color_trc;
            (*to).colorspace = (*from).colorspace;
            (*to).color_range = (*from).color_range;
            (*to).chroma_sample_location = (*from).chroma_sample_location;
        }
        encoder
            .open_with(Dictionary::from_iter(options.iter().copied()))
            .map_err(|error| format!("the NVIDIA encoder did not start: {error}"))
    }
}

fn reorder(source: &codec::decoder::Video) -> Result<scaling::Context, String> {
    let (width, height) = (source.width(), source.height());
    scaling::Context::get(
        source.format(),
        width,
        height,
        format::Pixel::P010LE,
        width,
        height,
        scaling::Flags::POINT,
    )
    .map_err(text)
}

/// Takes what the encoder has finished. `store` brings a packet into the form of the recording's.
fn receive(
    encoder: &mut encoder::Video,
    source: &[Packet],
    store: &impl Fn(&Packet) -> Result<Vec<u8>, String>,
    encoded: &mut Vec<Packet>,
) -> Result<(), String> {
    let mut packet = Packet::empty();
    while encoder.receive_packet(&mut packet).is_ok() {
        let mut copy = with_data(&packet, &store(&packet)?);
        copy.set_dts(packet.pts());
        let original = source.iter().find(|source| source.pts() == packet.pts());
        copy.set_duration(original.map_or(0, Packet::duration));
        encoded.push(copy);
    }
    Ok(())
}

#[cfg(test)]
pub mod tests {
    use ffmpeg_next::ffi;

    use super::*;

    /// Six seconds at 60 fps with a key picture every two and two audio tracks, 440 and 880 Hz.
    pub fn sample(name: &str, encoder: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("latch-trim-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join("game_2026-01-02_03-04-05_Replay.mkv");
        let made = std::process::Command::new("ffmpeg")
            .args("-v error -y -f lavfi -i testsrc2=s=640x360:r=60:d=6".split(' '))
            .args("-f lavfi -i sine=440:r=48000:d=6 -f lavfi -i sine=880:r=48000:d=6".split(' '))
            .args("-map 0 -map 1 -map 2 -pix_fmt yuv420p -g 120 -bf 0 -c:a aac".split(' '))
            .args(["-metadata:s:a:1", "title=Microphone"])
            .args(encoder.split(' '))
            .arg(&path)
            .status()
            .expect("ffmpeg.exe is on PATH after `. tools\\env.ps1`");
        assert!(made.success());
        path
    }

    /// Like Latch's encoder; needs an NVIDIA card, as Latch does.
    pub const NVENC: &str = "-c:v h264_nvenc -preset p4 -tune ll -profile:v high -b:v 4M";

    /// The same for the other codecs; AV1 needs an RTX 40 or newer. The headers are also in the pictures,
    /// as in the first one of a recording by Latch.
    pub const NVENC_HEVC: &str =
        "-c:v hevc_nvenc -preset p4 -tune ll -profile:v main -b:v 4M -bsf:v dump_extra=freq=k";
    pub const NVENC_AV1: &str = "-c:v av1_nvenc -preset p4 -tune ll -b:v 4M";

    /// The same as HDR10.
    pub const NVENC_HEVC_HDR: &str = "-c:v hevc_nvenc -preset p4 -tune ll -profile:v main10 -b:v 6M -pix_fmt p010le -vf setparams=range=tv:color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc -bsf:v dump_extra=freq=k";
    pub const NVENC_AV1_HDR: &str = "-c:v av1_nvenc -preset p4 -tune ll -b:v 6M -pix_fmt p010le -vf setparams=range=tv:color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc";
    const CODECS: [(&str, &str); 5] = [
        ("h264", NVENC),
        ("hevc", NVENC_HEVC),
        ("av1", NVENC_AV1),
        ("hevc-hdr", NVENC_HEVC_HDR),
        ("av1-hdr", NVENC_AV1_HDR),
    ];

    /// Primaries, curve, matrix and range of the pictures, and their format.
    pub fn colours(path: &Path) -> [i32; 5] {
        let input = format::input(path).unwrap();
        let parameters = input
            .streams()
            .best(media::Type::Video)
            .unwrap()
            .parameters();
        let raw = unsafe { &*parameters.as_ptr() };
        [
            raw.color_primaries as i32,
            raw.color_trc as i32,
            raw.color_space as i32,
            raw.color_range as i32,
            raw.format,
        ]
    }

    /// What the container itself says about the colours: primaries, curve, matrix, full range.
    pub fn colr(path: &Path) -> Option<[u8; 7]> {
        let data = std::fs::read(path).unwrap();
        let at = data.windows(8).position(|bytes| bytes == b"colrnclx")?;
        data[at + 8..].first_chunk().copied()
    }
    pub const HDR10: [u8; 7] = [0, 9, 0, 16, 0, 9, 0];

    /// Decodes everything with FFmpeg's own program, which must have nothing to complain about.
    fn assert_clean(path: &Path) {
        let run = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(path)
            .args(["-map", "0", "-f", "null", "-"])
            .output()
            .unwrap();
        let messages = String::from_utf8_lossy(&run.stderr);
        assert!(run.status.success() && messages.is_empty(), "{messages}");
    }

    /// Times in ms and luma of all pictures; two bytes each if they have 10 bits.
    pub fn pictures(path: &Path) -> Vec<(i64, Vec<u8>)> {
        let mut input = format::input(path).unwrap();
        let stream = input.streams().best(media::Type::Video).unwrap();
        let (index, base) = (stream.index(), stream.time_base());
        let context = codec::context::Context::from_parameters(stream.parameters()).unwrap();
        let mut decoder = context.decoder().video().unwrap();
        let mut found = Vec::new();
        let mut take = |decoder: &mut codec::decoder::Video| {
            let mut picture = frame::Video::empty();
            while decoder.receive_frame(&mut picture).is_ok() {
                let deep = picture.format() == format::Pixel::YUV420P10LE;
                let width = picture.width() as usize * if deep { 2 } else { 1 };
                let rows = picture.data(0).chunks(picture.stride(0));
                let luma = rows.flat_map(|row| &row[..width]).copied().collect();
                found.push((micros(picture.timestamp().unwrap(), base) / 1000, luma));
            }
        };
        let mut packet = Packet::empty();
        while packet.read(&mut input).is_ok() {
            if packet.stream() == index {
                decoder.send_packet(&packet).unwrap();
                take(&mut decoder);
            }
        }
        decoder.send_eof().unwrap();
        take(&mut decoder);
        found
    }

    /// First and last packet time in ms of every track.
    pub fn tracks(path: &Path) -> Vec<(i64, i64)> {
        let mut input = format::input(path).unwrap();
        let bases: Vec<_> = input.streams().map(|stream| stream.time_base()).collect();
        let mut found = vec![(i64::MAX, i64::MIN); bases.len()];
        let mut packet = Packet::empty();
        while packet.read(&mut input).is_ok() {
            let time = micros(packet.pts().unwrap(), bases[packet.stream()]) / 1000;
            let track = &mut found[packet.stream()];
            *track = (track.0.min(time), track.1.max(time));
        }
        found
    }

    /// In steps of 8 bits.
    fn difference(a: &[u8], b: &[u8], deep: bool) -> f64 {
        if deep {
            let values = |bytes: &[u8]| -> Vec<u16> {
                let pairs = bytes.chunks_exact(2);
                pairs.map(|v| u16::from_le_bytes([v[0], v[1]])).collect()
            };
            let (a, b) = (values(a), values(b));
            let sum: u64 = a
                .iter()
                .zip(&b)
                .map(|(a, b)| u64::from(a.abs_diff(*b)))
                .sum();
            return sum as f64 / 4.0 / a.len() as f64;
        }
        let sum: u64 = a
            .iter()
            .zip(b)
            .map(|(a, b)| u64::from(a.abs_diff(*b)))
            .sum();
        sum as f64 / a.len() as f64
    }

    fn cut(source: &Path, range: (i64, i64)) -> Result<Saved, String> {
        save(
            source,
            &[range],
            &[],
            Target::Mkv,
            None,
            |_| {},
            &AtomicBool::new(false),
        )
    }

    #[test]
    fn a_clip_starts_and_ends_at_the_marked_pictures() {
        for (codec, encoder) in CODECS {
            let source = sample(&format!("exact-{codec}"), encoder);
            let before = std::fs::read(&source).unwrap();
            let original = pictures(&source);
            assert_eq!(original.len(), 360);
            let deep = codec.ends_with("hdr");
            // (first, last) picture: in the middle, at a key picture, inside one group, one picture, to the end.
            for (first, last) in [(75, 299), (120, 300), (130, 200), (45, 45), (200, 359)] {
                let time = |index: usize| original[index].0 * 1000;
                let saved = cut(&source, (time(first), time(last))).unwrap();
                assert_eq!(saved.early, None, "{codec} {first}");
                assert_clean(&saved.path);
                let clip = pictures(&saved.path);
                assert_eq!(clip.len(), last - first + 1, "{first}");
                let key = first.next_multiple_of(120);
                for (index, (time, luma)) in clip.iter().enumerate() {
                    let (source_time, source_luma) = &original[first + index];
                    assert_eq!(*time, source_time - original[first].0);
                    if first + index >= key {
                        assert!(
                            luma == source_luma,
                            "{codec}: copied picture {index} from {first}"
                        );
                    } else {
                        let difference = difference(luma, source_luma, deep);
                        assert!(
                            difference < 2.0,
                            "{codec}: picture {index} from {first}: {difference}"
                        );
                    }
                }
                if deep {
                    assert_eq!(colours(&saved.path), colours(&source));
                }
                let end = clip.last().unwrap().0;
                let tracks = tracks(&saved.path);
                assert_eq!(tracks.len(), 3);
                // One picture is shorter than a block of sound.
                for (from, to) in tracks[1..].iter().filter(|_| last > first) {
                    assert!((0..=22).contains(from), "{from}");
                    assert!((end - 25..=end + 17).contains(to), "{to} {end}");
                }
                std::fs::remove_file(saved.path).unwrap();
            }
            assert!(std::fs::read(&source).unwrap() == before);
            std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn a_file_from_another_encoder_starts_at_its_key_picture() {
        let source = sample("foreign", "-c:v libx264 -preset ultrafast");
        let original = pictures(&source);
        let saved = cut(&source, (original[150].0 * 1000, original[250].0 * 1000)).unwrap();
        let (early, reason) = saved.early.unwrap();
        assert_eq!(early, 500_000, "{reason}");
        let clip = pictures(&saved.path);
        assert_eq!(clip.len(), 131);
        assert!((0..131).all(|index| clip[index].1 == original[120 + index].1));
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
    }

    #[test]
    fn clips_get_new_names_and_failures_leave_nothing_behind() {
        let source = sample("names", NVENC);
        let folder = source.parent().unwrap();
        let name = |path: &Path| path.file_name().unwrap().to_string_lossy().into_owned();
        let range = (2_000_000, 3_000_000);
        let first = cut(&source, range).unwrap().path;
        assert_eq!(name(&first), "game_2026-01-02_03-04-05_Replay_Clip.mkv");
        let second = cut(&source, range).unwrap().path;
        assert_eq!(name(&second), "game_2026-01-02_03-04-05_Replay_Clip_02.mkv");
        // A clip can be cut again.
        let third = cut(&second, (500_000, 800_000)).unwrap();
        assert_eq!(
            (name(&third.path).as_str(), third.early),
            ("game_2026-01-02_03-04-05_Replay_Clip_03.mkv", None)
        );
        let cancelled = save(
            &source,
            &[range],
            &[],
            Target::Mkv,
            None,
            |_| {},
            &AtomicBool::new(true),
        );
        assert!(cancelled.unwrap_err().contains("Cancelled"));
        assert!(cut(&source, (9_000_000, 9_500_000)).is_err());
        assert_eq!(std::fs::read_dir(folder).unwrap().count(), 4);
        std::fs::remove_dir_all(folder).unwrap();
    }

    fn export(source: &Path, ranges: &[(i64, i64)], merge_audio: bool) -> Saved {
        let target = Target::Mp4(Mp4 {
            merge_audio,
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
        .unwrap()
    }

    /// The top-level boxes of an MP4 in order.
    pub fn boxes(path: &Path) -> Vec<String> {
        let data = std::fs::read(path).unwrap();
        let (mut at, mut names) = (0, Vec::new());
        while at + 8 <= data.len() {
            let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
            names.push(String::from_utf8_lossy(&data[at + 4..at + 8]).into_owned());
            assert!(size >= 8);
            at += size;
        }
        names
    }

    /// Every audio track as 48 kHz samples of the left channel, by position in the file's time.
    pub fn sound(path: &Path) -> Vec<Vec<f32>> {
        let mut input = format::input(path).unwrap();
        let streams = input.streams();
        let mut tracks: Vec<_> = streams.filter_map(|s| Track::open(&s).ok()).collect();
        let mut mixes: Vec<_> = tracks.iter().map(|_| Mix::new(1)).collect();
        let mut packet = Packet::empty();
        while packet.read(&mut input).is_ok() {
            for (track, mix) in tracks.iter_mut().zip(&mut mixes) {
                if track.stream == packet.stream() {
                    track.decode(&packet, 0, mix, 0);
                }
            }
        }
        let all = |mix: &mut Mix| mix.take(usize::MAX, mix.ready(0, true));
        let left = |mix| all(mix).into_iter().map(|sample| sample[0]).collect();
        mixes.iter_mut().map(left).collect()
    }

    /// Amplitude of a tone, and its phase at the first sample.
    pub fn tone(samples: &[f32], frequency: f64) -> (f64, f64) {
        let (mut real, mut imaginary) = (0.0, 0.0);
        for (index, sample) in samples.iter().enumerate() {
            let angle = std::f64::consts::TAU * frequency * index as f64 / RATE as f64;
            real += f64::from(*sample) * angle.cos();
            imaginary += f64::from(*sample) * angle.sin();
        }
        let scale = 2.0 / samples.len() as f64;
        (real.hypot(imaginary) * scale, real.atan2(imaginary))
    }

    #[test]
    fn a_whole_recording_becomes_an_mp4_with_the_same_pictures_and_tracks() {
        for (codec, encoder) in CODECS {
            let source = sample(&format!("mp4-{codec}"), encoder);
            let name = |path: &Path| path.file_name().unwrap().to_string_lossy().into_owned();
            let saved = export(&source, &[], false);
            assert_eq!(saved.early, None);
            assert_eq!(name(&saved.path), "game_2026-01-02_03-04-05_Replay.mp4");
            assert!(pictures(&source) == pictures(&saved.path));
            assert_eq!(tracks(&saved.path).len(), 3);
            let order = boxes(&saved.path);
            let place = |name| order.iter().position(|found| found == name).unwrap();
            assert!(place("moov") < place("mdat"), "{order:?}");
            // A second one, a clip of the MP4, and a clip that must not share a name with another.
            let again = export(&saved.path, &[], true);
            assert_eq!(name(&again.path), "game_2026-01-02_03-04-05_Replay_02.mp4");
            let clip = cut(&saved.path, (1_250_000, 2_500_000)).unwrap();
            assert_eq!(clip.early, None);
            assert_eq!(name(&clip.path), "game_2026-01-02_03-04-05_Replay_Clip.mkv");
            assert_clean(&clip.path);
            let clip = export(&source, &[(1_250_000, 2_500_000)], false);
            assert_eq!(clip.early, None);
            assert_eq!(
                name(&clip.path),
                "game_2026-01-02_03-04-05_Replay_Clip_02.mp4"
            );
            // From 2 s on the pictures are copied.
            let (made, original) = (pictures(&clip.path), pictures(&source));
            assert_eq!(made.len(), 76);
            assert!((45..76).all(|index| made[index].1 == original[75 + index].1));
            for path in [&saved.path, &clip.path] {
                assert_clean(path);
                let input = format::input(path).unwrap();
                let video = input.streams().best(media::Type::Video).unwrap();
                let tag = unsafe { (*video.parameters().as_ptr()).codec_tag };
                let wanted = [("h264", b"avc1"), ("hevc", b"hvc1"), ("av1", b"av01")];
                let right = |(name, wanted): &(&str, &[u8; 4])| {
                    codec.starts_with(name) && **wanted == tag.to_le_bytes()
                };
                assert!(wanted.iter().any(right), "{codec}");
                if codec.ends_with("hdr") {
                    assert_eq!(colours(path), colours(&source));
                    assert_eq!(colr(path), Some(HDR10), "{codec}");
                }
                // `hvc1` allows no parameter sets among the pictures.
                let sets = hevc_parameter_sets(extradata(&video.parameters()));
                assert_eq!(sets.len(), if codec.starts_with("hevc") { 3 } else { 0 });
                let clean = |data: &Vec<u8>| without_parameter_sets(data, &sets).is_none();
                assert!(packets(path)[0].iter().all(clean));
            }
            std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn merged_tracks_are_added_unchanged_and_in_time() {
        let source = sample("merge", NVENC);
        let original = sound(&source);
        for ranges in [&[][..], &[(1_250_000, 4_100_000)]] {
            let saved = export(&source, ranges, true);
            let merged = sound(&saved.path);
            assert_eq!(merged.len(), 1);
            let shown = pictures(&saved.path);
            let length = merged[0].len() as i64 * 1000 / RATE;
            let end = shown.last().unwrap().0 + 17;
            assert!((length - end).abs() <= 25, "{length} {end}");
            let begin = ranges.first().map_or(0, |(first, _)| to_samples(*first)) as usize;
            for (track, frequency) in original.iter().zip([440.0, 880.0]) {
                // Away from the start, where the first block fades in.
                let (from, count) = (4_800, 48_000);
                let part = &track[begin + from..][..count];
                let (loud, phase) = tone(part, frequency);
                let (merged_loud, merged_phase) = tone(&merged[0][from..][..count], frequency);
                assert!(
                    (merged_loud / loud - 1.0).abs() < 0.02,
                    "{merged_loud} {loud}"
                );
                let turn = std::f64::consts::TAU;
                let shift = (merged_phase - phase + turn / 2.0).rem_euclid(turn) - turn / 2.0;
                let milliseconds = shift / turn / frequency * 1000.0;
                // Times in the source are rounded to milliseconds.
                assert!(milliseconds.abs() < 0.6, "{milliseconds} ms at {frequency}");
            }
        }
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
    }

    #[test]
    fn parts_are_joined_picture_by_picture_with_the_sound_in_time() {
        for (codec, encoder) in CODECS {
            let source = sample(&format!("join-{codec}"), encoder);
            let original = pictures(&source);
            let deep = codec.ends_with("hdr");
            let time = |index: usize| original[index].0 * 1000;
            // Exact and copied starts, halves of a split, and one near the end.
            let parts = [(10, 70), (120, 199), (200, 260), (263, 263), (300, 359)];
            let ranges = parts.map(|(first, last)| (time(first), time(last)));
            let wanted: Vec<usize> = parts.iter().flat_map(|(a, b)| *a..=*b).collect();
            let no = AtomicBool::new(false);
            for merge_audio in [None, Some(false), Some(true)] {
                let target = merge_audio.map_or(Target::Mkv, |merge_audio| {
                    Target::Mp4(Mp4 {
                        merge_audio,
                        ..Mp4::default()
                    })
                });
                let saved = save(&source, &ranges, &[], target, None, |_| {}, &no).unwrap();
                assert_eq!(saved.early, None);
                let joined = pictures(&saved.path);
                assert_eq!(joined.len(), wanted.len());
                assert_clean(&saved.path);
                for (index, (shown, luma)) in joined.iter().enumerate() {
                    let even = index as i64 * 1000 / 60;
                    assert!((shown - even).abs() <= 5, "{index}: {shown} {even}");
                    let from = wanted[index];
                    let difference = difference(luma, &original[from].1, deep);
                    assert!(difference < 2.0, "{codec}: picture {index}: {difference}");
                    // Copied: the part starts at a key picture or contains one before this.
                    let (first, _) = parts
                        .iter()
                        .find(|(a, b)| (*a..=*b).contains(&from))
                        .unwrap();
                    if from / 120 * 120 >= *first {
                        assert!(difference == 0.0, "{codec}: copied picture {index}");
                    }
                }
                let end = joined.last().unwrap().0;
                for track in sound(&saved.path) {
                    let length = track.len() as i64 * 1000 / RATE;
                    assert!((length - end - 17).abs() <= 26, "{length} {end}");
                    // No gap anywhere, also where parts meet.
                    let quiet = |block: &[f32]| block.iter().all(|sample| sample.abs() < 0.03);
                    let heard = &track[2_400..track.len() - 4_800];
                    assert!(!heard.chunks(240).any(quiet));
                }
                std::fs::remove_file(saved.path).unwrap();
            }
            // Encoded within a size: the same pictures; the joined file in between is gone.
            let target = Target::Mp4(Mp4 {
                limit: Some(1_000_000),
                ..Mp4::default()
            });
            let saved = save(&source, &ranges, &[], target, None, |_| {}, &no).unwrap();
            assert_eq!(pictures(&saved.path).len(), wanted.len());
            assert!(std::fs::metadata(&saved.path).unwrap().len() <= 1_000_000);
            let folder = source.parent().unwrap();
            assert_eq!(std::fs::read_dir(folder).unwrap().count(), 2);
            std::fs::remove_dir_all(folder).unwrap();
        }
    }

    /// Brightest nits of the display that the pictures were made for.
    fn mastering(path: &Path) -> Option<f64> {
        let input = format::input(path).unwrap();
        let parameters = input
            .streams()
            .best(media::Type::Video)
            .unwrap()
            .parameters();
        unsafe {
            let raw = &*parameters.as_ptr();
            let found = ffi::av_packet_side_data_get(
                raw.coded_side_data,
                raw.nb_coded_side_data,
                ffi::AVPacketSideDataType::AV_PKT_DATA_MASTERING_DISPLAY_METADATA,
            );
            // Primaries (3x2), white (2), darkest and brightest.
            let brightest = (*found.as_ref()?).data.cast::<ffi::AVRational>().add(9);
            let brightest = brightest.read_unaligned();
            Some(f64::from(brightest.num) / f64::from(brightest.den))
        }
    }

    #[test]
    fn what_hdr_says_about_the_display_is_kept() {
        for (codec, encoder) in [("hevc", NVENC_HEVC_HDR), ("av1", NVENC_AV1_HDR)] {
            let source = sample(&format!("mastering-{codec}"), encoder);
            let tagged = source.with_file_name("tagged.mkv");
            let mut input = format::input(&source).unwrap();
            let mut output = format::output(&tagged).unwrap();
            let video = input.stream(0).unwrap();
            let base = video.time_base();
            let mut new = output.add_stream(encoder::find(codec::Id::None)).unwrap();
            new.set_parameters(video.parameters());
            new.set_time_base(base);
            new.set_avg_frame_rate(video.avg_frame_rate());
            // `AVMasteringDisplayMetadata` in the units of SMPTE ST 2086, then what is known: both.
            let ratios: [(i32, i32); 10] = [
                (34_000, 50_000),
                (16_000, 50_000),
                (13_250, 50_000),
                (34_500, 50_000),
                (7_500, 50_000),
                (3_000, 50_000),
                (15_635, 50_000),
                (16_450, 50_000),
                (50, 10_000),
                (6_030_000, 10_000),
            ];
            let numbers = ratios.iter().flat_map(|(num, den)| [*num, *den]);
            let bytes: Vec<u8> = numbers.chain([1, 1]).flat_map(i32::to_ne_bytes).collect();
            unsafe {
                let raw = (*new.as_mut_ptr()).codecpar;
                let added = ffi::av_packet_side_data_new(
                    &mut (*raw).coded_side_data,
                    &mut (*raw).nb_coded_side_data,
                    ffi::AVPacketSideDataType::AV_PKT_DATA_MASTERING_DISPLAY_METADATA,
                    bytes.len(),
                    0,
                );
                assert!(!added.is_null());
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), (*added).data, bytes.len());
            }
            output.write_header().unwrap();
            let to = output.stream(0).unwrap().time_base();
            let mut packet = Packet::empty();
            while packet.read(&mut input).is_ok() {
                if packet.stream() == 0 {
                    packet.rescale_ts(base, to);
                    packet.write_interleaved(&mut output).unwrap();
                }
            }
            output.write_trailer().unwrap();
            drop((input, output));
            assert_eq!(mastering(&tagged), Some(603.0));

            let parts = [(1_250_000, 2_500_000), (3_000_000, 4_000_000)];
            for target in [Target::Mkv, Target::Mp4(Mp4::default())] {
                for ranges in [&[][..], &parts[..1], &parts[..]] {
                    let saved = save_levels(&tagged, ranges, &[], target);
                    let kept = mastering(&saved).unwrap_or_default();
                    assert!((kept - 603.0).abs() < 0.01, "{codec} {target:?}: {kept}");
                }
            }
            std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn parts_with_reordered_pictures_are_not_joined() {
        // Copied pictures that depend on later ones cannot be cut and joined.
        let source = sample("join-reordered", "-c:v libx264 -preset ultrafast -bf 2");
        let (ranges, no) = (
            [(0, 1_000_000), (2_500_000, 3_000_000)],
            AtomicBool::new(false),
        );
        let error = save(&source, &ranges, &[], Target::Mkv, None, |_| {}, &no).unwrap_err();
        assert!(error.contains("cannot be joined"), "{error}");
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_file_with_reordered_pictures_is_exported_completely() {
        let source = sample("reordered", "-c:v libx264 -preset ultrafast -bf 2");
        let original = pictures(&source);
        let saved = export(&source, &[], true);
        assert_eq!(saved.early, None);
        let copy = pictures(&saved.path);
        assert_eq!(copy.len(), original.len());
        assert!(copy.iter().zip(&original).all(|(a, b)| a.1 == b.1));
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_chosen_name_is_checked_and_never_replaces_a_file() {
        let source = sample("chosen", NVENC);
        let new = |name| NewFile {
            source: &source,
            clip: true,
            target: Target::Mp4(Mp4::default()),
            name,
        };
        assert_eq!(
            new(None).suggestion(&[]),
            "game_2026-01-02_03-04-05_Replay_Clip"
        );
        let chosen = Some("best v1.2");
        assert_eq!(new(chosen).check(), Ok(()));
        for _ in 0..2 {
            let (range, no) = ([(2_000_000, 2_500_000)], AtomicBool::new(false));
            save(&source, &range, &[], new(None).target, chosen, |_| {}, &no).unwrap();
        }
        assert!(source.with_file_name("best v1.2.mp4").exists());
        assert!(source.with_file_name("best v1.2_02.mp4").exists());
        let recording = "game_2026-01-02_03-04-05_Replay";
        for name in ["", "a/b", "a?", "con", "COM1.x", "best v1.2", recording] {
            assert!(new(Some(name)).check().is_err(), "{name}");
        }
        for name in ["console", "com10", "Ünï 1"] {
            assert_eq!(new(Some(name)).check(), Ok(()), "{name}");
        }
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
    }

    /// The data of all packets of every track.
    fn packets(path: &Path) -> Vec<Vec<Vec<u8>>> {
        let mut input = format::input(path).unwrap();
        let mut found = vec![Vec::new(); input.streams().count()];
        let mut packet = Packet::empty();
        while packet.read(&mut input).is_ok() {
            found[packet.stream()].push(packet.data().unwrap().to_vec());
        }
        found
    }

    /// Whether a track of a whole recording was copied: all but the block before its start.
    fn copied(new: &[Vec<u8>], old: &[Vec<u8>]) -> bool {
        old.ends_with(new) && old.len() - new.len() <= 1
    }

    /// `title` and `handler_name` of every audio track.
    fn names(path: &Path) -> Vec<[String; 2]> {
        let input = format::input(path).unwrap();
        let audio = input.streams().skip(1);
        let name = |stream: &format::stream::Stream, key| {
            stream.metadata().get(key).unwrap_or_default().to_owned()
        };
        audio
            .map(|stream| ["title", "handler_name"].map(|key| name(&stream, key)))
            .collect()
    }

    fn save_levels(
        source: &Path,
        ranges: &[(i64, i64)],
        levels: &[f32],
        target: Target,
    ) -> PathBuf {
        let no = AtomicBool::new(false);
        let saved = save(source, ranges, levels, target, None, |_| {}, &no).unwrap();
        assert_eq!(saved.early, None);
        saved.path
    }

    /// How much louder a tone is, and by how many ms it is moved.
    fn compare(before: &[f32], after: &[f32], frequency: f64) -> (f64, f64) {
        let (loud, phase) = tone(before, frequency);
        let (new_loud, new_phase) = tone(after, frequency);
        let turn = std::f64::consts::TAU;
        let shift = (new_phase - phase + turn / 2.0).rem_euclid(turn) - turn / 2.0;
        (new_loud / loud, shift / turn / frequency * 1000.0)
    }

    #[test]
    fn only_tracks_with_another_level_are_encoded_again() {
        let source = sample("levels", NVENC);
        let (original, heard) = (packets(&source), sound(&source));
        for target in [Target::Mkv, Target::Mp4(Mp4::default())] {
            let louder = save_levels(&source, &[], &[1.0, 2.0], target);
            let made = packets(&louder);
            assert_eq!(made.len(), 3);
            assert!(made[0] == original[0] && copied(&made[1], &original[1]));
            assert!(!copied(&made[2], &original[2]));
            let part = 48_000..96_000;
            let after = sound(&louder);
            let (change, shift) = compare(&heard[1][part.clone()], &after[1][part], 880.0);
            assert!((change - 2.0).abs() < 0.04, "{change}");
            assert!(shift.abs() < 0.55, "{shift}");
            // Muted tracks are left out.
            let one = save_levels(&source, &[], &[0.0], target);
            let made = packets(&one);
            assert!(made.len() == 2 && made[0] == original[0]);
            assert!(copied(&made[1], &original[2]));
            for (path, count) in [(&louder, 2), (&one, 1)] {
                let names = names(path);
                assert_eq!(names.len(), count);
                let [title, handler] = names.last().unwrap();
                // FFmpeg reads only the second one from an MP4.
                let name = if target == Target::Mkv {
                    title
                } else {
                    handler
                };
                assert_eq!(name, "Microphone");
            }
            let silent = save_levels(&source, &[], &[0.0, 0.0], target);
            assert!(packets(&silent) == original[..1]);
        }
        // A whole recording as an MKV must not look like a recording.
        let folder = source.parent().unwrap();
        assert!(
            folder
                .join("game_2026-01-02_03-04-05_Replay_Clip.mkv")
                .exists()
        );
        std::fs::remove_dir_all(folder).unwrap();
    }

    #[test]
    fn levels_apply_in_a_merged_track() {
        let source = sample("merged-levels", NVENC);
        let (original, heard) = (packets(&source), sound(&source));
        let target = Target::Mp4(Mp4 {
            merge_audio: true,
            ..Mp4::default()
        });
        let merged = save_levels(&source, &[], &[2.0, 0.5], target);
        let after = sound(&merged);
        assert_eq!(after.len(), 1);
        assert_eq!(names(&merged)[0], ["", "SoundHandler"]);
        let part = 48_000..96_000;
        for (track, frequency, wanted) in [(0, 440.0, 2.0), (1, 880.0, 0.5)] {
            let before = &heard[track][part.clone()];
            let (change, shift) = compare(before, &after[0][part.clone()], frequency);
            assert!((change / wanted - 1.0).abs() < 0.04, "{change}");
            assert!(shift.abs() < 0.55, "{shift}");
        }
        // With one track left there is nothing to merge.
        let single = save_levels(&source, &[], &[0.0, 1.0], target);
        assert!(copied(&packets(&single)[1], &original[2]));
        assert_eq!(names(&single)[0][1], "Microphone");
        let quieter = save_levels(&source, &[], &[0.0, 0.5], target);
        let after = sound(&quieter);
        assert_eq!(after.len(), 1);
        let (change, _) = compare(&heard[1][part.clone()], &after[0][part], 880.0);
        assert!((change - 0.5).abs() < 0.02, "{change}");
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
    }

    #[test]
    fn joined_parts_with_one_changed_track_stay_in_time() {
        let source = sample("join-levels", NVENC);
        let (original, heard) = (pictures(&source), sound(&source));
        let time = |index: usize| original[index].0;
        let parts = [
            (10, 50),
            (60, 101),
            (120, 163),
            (170, 208),
            (230, 290),
            (300, 359),
        ];
        let ranges = parts.map(|(first, last)| (time(first) * 1000, time(last) * 1000));
        for target in [Target::Mkv, Target::Mp4(Mp4::default())] {
            let saved = save_levels(&source, &ranges, &[0.5, 1.0], target);
            let (made, after) = (pictures(&saved), sound(&saved));
            let mut picture = 0;
            for (first, last) in parts {
                // Away from the joints; whole periods.
                let place = |time: i64| to_samples(time * 1000) as usize + 2_400;
                let before = &heard[0][place(time(first))..][..24_000];
                let now = &after[0][place(made[picture].0)..][..24_000];
                let (change, shift) = compare(before, now, 440.0);
                assert!((change - 0.5).abs() < 0.02, "{first}: {change}");
                assert!(shift.abs() < 1.1, "{first}: {shift}");
                picture += last - first + 1;
            }
            let end = made.last().unwrap().0 + 17;
            for track in &after {
                let length = track.len() as i64 * 1000 / RATE;
                assert!((length - end).abs() <= 26, "{length} {end}");
            }
        }
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
    }

    #[test]
    fn tracks_with_gaps_or_an_early_end_stay_in_time() {
        let source = sample("gaps", NVENC);
        // Sound from 0 to 2 s and from 13 s on, and one that ends after 2 s.
        let made = std::process::Command::new("ffmpeg")
            .args("-v error -y -f lavfi -i testsrc2=s=320x180:r=60:d=15".split(' '))
            .args("-f lavfi -i sine=440:r=48000:d=15 -f lavfi -i sine=880:r=48000:d=2".split(' '))
            .args(["-af:a:0", "aselect=not(between(t\\,2\\,13))"])
            .args("-map 0 -map 1 -map 2 -pix_fmt yuv420p -g 120 -bf 0 -c:a aac".split(' '))
            .args(NVENC.split(' '))
            .arg(&source)
            .status()
            .unwrap();
        assert!(made.success());
        let heard = sound(&source);
        let ranges = [(500_000, 1_500_000), (3_000_000, 14_500_000)];
        for target in [Target::Mkv, Target::Mp4(Mp4::default())] {
            for levels in [[0.5, 0.5], [0.5, 1.0]] {
                let whole = sound(&save_levels(&source, &[], &levels, target));
                let joined = sound(&save_levels(&source, &ranges, &levels, target));
                // From 13.5 s on; the second part begins 1.017 s after the start of the joined file.
                let before = &heard[0][648_000..][..24_000];
                let moved = 648_000 - 2_000_000 * RATE as usize / 1_000_000 + 800;
                for (after, place) in [(&whole, 648_000), (&joined, moved)] {
                    let (change, shift) = compare(before, &after[0][place..][..24_000], 440.0);
                    assert!((change - 0.5).abs() < 0.02, "{change}");
                    assert!(shift.abs() < 1.1, "{shift}");
                    let gap = &after[0][place - 6 * 48_000..][..4 * 48_000];
                    assert!(gap.iter().all(|sample| sample.abs() < 0.001));
                }
                let (change, _) = compare(
                    &heard[1][9_600..][..48_000],
                    &whole[1][9_600..][..48_000],
                    880.0,
                );
                assert!(
                    (change / f64::from(levels[1]) - 1.0).abs() < 0.04,
                    "{change}"
                );
            }
        }
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_whole_recording_as_an_mkv_is_named_like_a_clip() {
        let folder = std::env::temp_dir()
            .join("latch-no-such-folder")
            .join("game");
        let source = folder.join("game_2026-01-02_03-04-05.mkv");
        let new = |name| NewFile {
            source: &source,
            clip: false,
            target: Target::Mkv,
            name,
        };
        assert_eq!(new(None).suggestion(&[]), "game_2026-01-02_03-04-05_Clip");
        assert_eq!(new(Some("best")).check(), Ok(()));
        // The storage limit would take these for recordings.
        for name in [
            "game_2026-01-02_03-04-05_02",
            "game_2026-01-02_03-04-05_Replay",
        ] {
            assert!(new(Some(name)).check().is_err(), "{name}");
        }
    }

    #[test]
    fn only_names_given_to_clips_are_recognised() {
        assert_eq!(clip_source("a_Replay_Clip"), Some("a_Replay"));
        assert_eq!(clip_source("a_Clip_12"), Some("a"));
        for other in ["a_Clip_", "a_Clip_x", "a_Clips", "a"] {
            assert_eq!(clip_source(other), None, "{other}");
        }
    }
}
