//! A silent preview of a recording in the library grid. A game may be running, so this is not
//! playback: a few key pictures spread over the file, decoded once and then shown from memory.

use std::ffi::CString;
use std::fs::File;
use std::ops::{Deref, DerefMut};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use ffmpeg_next::software::scaling;
use ffmpeg_next::{Packet, Rational, codec, color, ffi, format, frame, media};
use slint::{Rgb8Pixel, SharedPixelBuffer};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};

use crate::player::{micros, text};
use crate::tonemap::{ToneMap, is_hdr};

/// Places in the file that are looked at.
const POSITIONS: i64 = 12;
/// How a preview runs: the time each picture stays, and how often all are shown. A pointer left
/// lying on a tile costs nothing after that.
const PACE: (Duration, u32) = (Duration::from_millis(500), 3);
/// Packets read after a seek before the place is given up, so that a damaged file cannot spin.
const PACKETS: u32 = 10_000;

pub type Picture = SharedPixelBuffer<Rgb8Pixel>;

/// A media file that others can still rename or delete while it is read.
pub struct SharedInput(format::context::Input);

impl Deref for SharedInput {
    type Target = format::context::Input;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for SharedInput {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

/// Opens a media file for reading so that others can still rename or delete it meanwhile.
pub fn open_shared(path: &Path) -> Result<SharedInput, String> {
    ffmpeg_next::init().map_err(text)?;
    ffmpeg_next::log::set_level(ffmpeg_next::log::Level::Fatal);
    // FFmpeg's own file access would forbid both; the standard library shares them.
    let file = File::open(path).map_err(text)?;
    let custom = format::context::StreamIo::from_read_seek(file).map_err(text)?;
    // The name only helps to recognise the format.
    let name = path.file_name().map(|name| name.to_string_lossy());
    let input = format::input_from_stream(custom, name.as_deref(), None).map_err(text)?;
    Ok(SharedInput(input))
}

/// Whether the header of the file calls it HDR, as Latch's files do. Reads nothing else, so it is quick.
fn hdr_header(path: &Path) -> Option<bool> {
    ffmpeg_next::init().ok()?;
    ffmpeg_next::log::set_level(ffmpeg_next::log::Level::Fatal);
    let mut custom = format::context::StreamIo::from_read_seek(File::open(path).ok()?).ok()?;
    let name = CString::new(path.file_name()?.to_string_lossy().as_bytes()).ok()?;
    // SAFETY: as `format::input_from_stream`, which also looks into the pictures. A failed opening frees
    // the context; else the input owns it and `custom`.
    let input = unsafe {
        let mut context = ffi::avformat_alloc_context();
        if context.is_null() {
            return None;
        }
        (*context).pb = custom.as_mut_ptr();
        (*context).flags |= ffi::AVFMT_FLAG_CUSTOM_IO;
        if ffi::avformat_open_input(&mut context, name.as_ptr(), null(), null_mut()) < 0 {
            return None;
        }
        format::context::Input::wrap_with_custom_io(context, custom)
    };
    let mut parameters = input.streams().map(|stream| stream.parameters());
    let video = parameters.find(|parameters| parameters.medium() == media::Type::Video)?;
    Some(is_hdr(&video))
}

/// A picture from an HDR recording in the colours of the player. `None` for all other files.
pub fn hdr_picture(path: &Path, size: (u32, u32)) -> Option<Picture> {
    if !hdr_header(path)? {
        return None;
    }
    let mut pictures = Pictures::open(path, size).ok()?;
    // Not the start, which is often a black or loading screen.
    let found = pictures.at(POSITIONS / 3).or_else(|| pictures.at(0));
    found.map(|(picture, _)| picture)
}

/// Dropping it stops the preview.
pub struct Preview {
    /// Nothing is sent: the thread ends once this is gone.
    _stop: Sender<()>,
}

impl Preview {
    /// `show(picture, share)`: share 0..1 is the position in the file. Called on the preview's
    /// thread; returns false when nobody wants more. `show(None, 0.0)` is called exactly once at the
    /// end if it ended by itself (or could not read the file), not after a drop.
    pub fn start(
        path: PathBuf,
        size: (u32, u32),
        show: impl FnMut(Option<Picture>, f32) -> bool + Send + 'static,
    ) -> Self {
        Self::paced(path, size, PACE, show)
    }

    fn paced(
        path: PathBuf,
        size: (u32, u32),
        pace: (Duration, u32),
        mut show: impl FnMut(Option<Picture>, f32) -> bool + Send + 'static,
    ) -> Self {
        let (stop, stopped) = channel();
        std::thread::spawn(move || {
            let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
            if play(&path, size, pace, &stopped, &mut show).is_some() {
                show(None, 0.0);
            }
        });
        Self { _stop: stop }
    }
}

/// Waits until `until`; `None` as soon as the preview is dropped.
fn wait(stopped: &Receiver<()>, until: Instant) -> Option<()> {
    let left = until.saturating_duration_since(Instant::now());
    (stopped.recv_timeout(left) == Err(RecvTimeoutError::Timeout)).then_some(())
}

/// `None` if nobody wants more, otherwise the preview ended by itself.
fn play(
    path: &Path,
    size: (u32, u32),
    (interval, passes): (Duration, u32),
    stopped: &Receiver<()>,
    show: &mut dyn FnMut(Option<Picture>, f32) -> bool,
) -> Option<()> {
    let mut due = Instant::now();
    let mut next = |picture: &Picture, share: f32| {
        wait(stopped, due)?;
        show(Some(picture.clone()), share).then_some(())?;
        due = Instant::now() + interval;
        Some(())
    };
    let mut seen = Vec::new();
    // The file is closed again after the first pass. One that cannot be read just ends.
    if let Ok(mut pictures) = Pictures::open(path, size) {
        for index in 0..POSITIONS {
            wait(stopped, Instant::now())?;
            if let Some((picture, share)) = pictures.at(index) {
                next(&picture, share)?;
                seen.push((picture, share));
            }
        }
    }
    // One picture again and again would be no preview.
    if seen.len() > 1 {
        for _ in 1..passes {
            for (picture, share) in &seen {
                next(picture, *share)?;
            }
        }
    }
    // The last picture stays as long as the others.
    wait(stopped, due)
}

/// The open file during the first pass.
struct Pictures {
    input: SharedInput,
    stream: usize,
    base: Rational,
    decoder: codec::decoder::Video,
    size: (u32, u32),
    hdr: bool,
    /// Time of the file's first packet, and its length. 0 if unknown.
    origin: i64,
    duration: i64,
    /// Time of the last key picture used.
    last: Option<i64>,
}

impl Pictures {
    fn open(path: &Path, size: (u32, u32)) -> Result<Self, String> {
        let mut input = open_shared(path)?;
        let stream = input
            .streams()
            .best(media::Type::Video)
            .ok_or("This file has no video.")?;
        let (index, base) = (stream.index(), stream.time_base());
        let hdr = is_hdr(&stream.parameters());
        let mut context =
            codec::context::Context::from_parameters(stream.parameters()).map_err(text)?;
        context.set_threading(codec::threading::Config {
            kind: codec::threading::Type::Slice,
            count: 1,
        });
        let decoder = context.decoder().video().map_err(text)?;
        for mut stream in input.streams_mut() {
            let discard = if stream.index() == index {
                ffi::AVDiscard::AVDISCARD_NONKEY
            } else {
                ffi::AVDiscard::AVDISCARD_ALL
            };
            // SAFETY: the stream belongs to the open input, which nothing else is using.
            unsafe { (*stream.as_mut_ptr()).discard = discard };
        }
        // SAFETY: reads a field of the open input.
        let start = unsafe { (*input.as_ptr()).start_time };
        Ok(Self {
            stream: index,
            base,
            decoder,
            size,
            hdr,
            // Both also cover "unknown", which is negative.
            origin: start.max(0),
            duration: input.duration().max(0),
            last: None,
            input,
        })
    }

    /// The key picture at or before the `index`th place, unless it was already used.
    // shortcut: files with key pictures further apart than a twelfth of their length give fewer
    // than 12 pictures; decode on from the key picture if such files matter.
    fn at(&mut self, index: i64) -> Option<(Picture, f32)> {
        let target = self.origin + self.duration / POSITIONS * index;
        self.input
            .seek(target, ..target)
            .or_else(|_| self.input.seek(target, ..))
            .ok()?;
        let packet = self.key_packet()?;
        let time = micros(packet.pts().or(packet.dts())?, self.base) - self.origin;
        if self.last.is_some_and(|last| time <= last) {
            return None;
        }
        self.decoder.flush();
        self.decoder.send_packet(&packet).ok()?;
        // Or the decoder would wait for later pictures before giving this one.
        self.decoder.send_eof().ok()?;
        let mut decoded = frame::Video::empty();
        self.decoder.receive_frame(&mut decoded).ok()?;
        let picture = scale(&decoded, self.size, self.hdr).ok()?;
        self.last = Some(time);
        let share = time as f64 / self.duration.max(1) as f64;
        Some((picture, share.clamp(0.0, 1.0) as f32))
    }

    fn key_packet(&mut self) -> Option<Packet> {
        let mut packet = Packet::empty();
        for _ in 0..PACKETS {
            match packet.read(&mut self.input) {
                Ok(()) if packet.stream() == self.stream && packet.is_key() => return Some(packet),
                // The reader continues after damaged data.
                Ok(()) | Err(ffmpeg_next::Error::InvalidData) => {}
                Err(_) => break,
            }
        }
        None
    }
}

/// The picture as large as fits into `size` without changing its shape, centred on black.
fn scale(
    decoded: &frame::Video,
    (width, height): (u32, u32),
    hdr: bool,
) -> Result<Picture, String> {
    let (from_width, from_height) = (decoded.width(), decoded.height());
    let [fw, fh, w, h] = [from_width, from_height, width, height].map(u64::from);
    if fw * fh * w * h == 0 {
        return Err("No picture.".into());
    }
    let (to_width, to_height) = if fw * h > w * fh {
        (width, ((w * fh + fw / 2) / fw).max(1) as u32)
    } else {
        (((h * fw + fh / 2) / fh).max(1) as u32, height)
    };
    let scaled = if hdr {
        // This thread only: see the top of the file.
        let mut tone = ToneMap::new((to_width, to_height), format::Pixel::RGB24, 1)?;
        std::mem::replace(tone.run(decoded)?, frame::Video::empty())
    } else {
        to_rgb(decoded, (to_width, to_height))?
    };
    let mut picture = Picture::new(width, height);
    let row = to_width as usize * 3;
    let left = (width - to_width) as usize / 2 * 3;
    let above = (height - to_height) as usize / 2;
    for (target, source) in picture
        .make_mut_bytes()
        .chunks_exact_mut(width as usize * 3)
        .skip(above)
        .zip(scaled.data(0).chunks(scaled.stride(0)))
    {
        target[left..left + row].copy_from_slice(&source[..row]);
    }
    Ok(picture)
}

fn to_rgb(decoded: &frame::Video, (width, height): (u32, u32)) -> Result<frame::Video, String> {
    let mut scaler = scaling::Context::get(
        decoded.format(),
        decoded.width(),
        decoded.height(),
        format::Pixel::RGB24,
        width,
        height,
        scaling::Flags::BILINEAR,
    )
    .map_err(text)?;
    // Latch records BT.709 without tagging it; FFmpeg would assume BT.601 and shift the colours.
    let matrix = match decoded.color_space() {
        color::Space::BT470BG | color::Space::SMPTE170M => ffi::SWS_CS_ITU601,
        color::Space::BT2020NCL | color::Space::BT2020CL => ffi::SWS_CS_BT2020,
        _ => ffi::SWS_CS_ITU709,
    };
    let full_range = i32::from(decoded.color_range() == color::Range::JPEG);
    // SAFETY: the context is alive, and the coefficients are a static table of FFmpeg.
    unsafe {
        let matrix = ffi::sws_getCoefficients(matrix as i32);
        let one = 1 << 16;
        let context = scaler.as_mut_ptr();
        ffi::sws_setColorspaceDetails(context, matrix, full_range, matrix, 1, 0, one, one);
    }
    // Scaled into a frame of its own: the scaler may write past the end of a row.
    let mut scaled = frame::Video::empty();
    scaler.run(decoded, &mut scaled).map_err(text)?;
    Ok(scaled)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trim::tests::sample;

    /// A key picture every two seconds of six.
    const THREE_KEYS: &str = "-c:v libx264 -sc_threshold 0";

    type Shown = (Option<Picture>, f32);

    /// Runs a preview quickly to its end.
    fn all(path: &Path, size: (u32, u32)) -> Vec<Shown> {
        let (sender, shown) = channel();
        let pace = (Duration::from_millis(1), 3);
        let _preview = Preview::paced(path.to_owned(), size, pace, move |picture, share| {
            sender.send((picture, share)).is_ok()
        });
        // Ends when the thread drops the sender.
        std::iter::from_fn(|| shown.recv_timeout(Duration::from_secs(10)).ok()).collect()
    }

    #[test]
    fn key_pictures_are_shown_in_order_three_times_and_then_it_ends() {
        let source = sample("preview-passes", THREE_KEYS);
        let mut shown = all(&source, (320, 200));
        assert!(matches!(shown.pop(), Some((None, share)) if share == 0.0));
        assert_eq!(shown.len(), 9);
        let pictures: Vec<_> = shown
            .iter()
            .map(|(picture, share)| (picture.as_ref().expect("only one None"), *share))
            .collect();
        for pass in pictures.chunks(3) {
            for ((picture, share), expected) in pass.iter().zip([0.0, 1.0 / 3.0, 2.0 / 3.0]) {
                assert_eq!((picture.width(), picture.height()), (320, 200));
                assert!((share - expected).abs() < 0.01, "{share}");
            }
            assert!(pass[0].0.as_bytes() != pass[1].0.as_bytes());
            assert!(pass[1].0.as_bytes() != pass[2].0.as_bytes());
        }
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_single_key_picture_is_shown_once_in_true_colours() {
        let path = std::env::temp_dir().join(format!("latch-preview-{}.mkv", std::process::id()));
        // BT.709 limited range without tags, as Latch records.
        let made = std::process::Command::new("ffmpeg")
            .args("-v error -y -f lavfi -i color=red:s=320x180:r=60:d=2".split(' '))
            .args(["-vf", "scale=out_color_matrix=bt709:out_range=tv,format=yuv420p,setparams=colorspace=unknown:range=unknown"])
            .args("-c:v libx264 -g 1000".split(' '))
            .arg(&path)
            .status()
            .expect("ffmpeg.exe is on PATH after `. tools\\env.ps1`");
        assert!(made.success());
        let shown = all(&path, (100, 100));
        assert_eq!(shown.len(), 2);
        assert!(shown[1].0.is_none());
        let picture = shown[0].0.as_ref().unwrap();
        assert_eq!((picture.width(), picture.height()), (100, 100));
        let at = |x: usize, y: usize| picture.as_slice()[y * 100 + x];
        let red = at(50, 50);
        assert!(red.r > 245 && red.g < 6 && red.b < 6, "{red:?}");
        // 100x56 in the middle, black above and below.
        let black = Rgb8Pixel::new(0, 0, 0);
        assert!(at(50, 21) == black && at(50, 78) == black);
        assert!(at(0, 22) != black && at(99, 77) != black);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn hevc_and_av1_look_like_h264() {
        let mut first: Option<Vec<Shown>> = None;
        for encoder in ["h264_nvenc", "hevc_nvenc", "av1_nvenc"] {
            let options = format!("-c:v {encoder} -preset p4 -tune ll -b:v 12M");
            let source = sample(&format!("preview-{encoder}"), &options);
            let mut shown = all(&source, (320, 180));
            assert!(shown.pop().unwrap().0.is_none());
            assert_eq!(shown.len(), 9, "{encoder}");
            std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
            let Some(first) = &first else {
                first = Some(shown);
                continue;
            };
            for ((a, a_share), (b, b_share)) in first.iter().zip(&shown) {
                assert!((a_share - b_share).abs() < 0.001);
                let (a, b) = (
                    a.as_ref().unwrap().as_bytes(),
                    b.as_ref().unwrap().as_bytes(),
                );
                let sum: u64 = a
                    .iter()
                    .zip(b)
                    .map(|(a, b)| u64::from(a.abs_diff(*b)))
                    .sum();
                let difference = sum as f64 / a.len() as f64;
                assert!(difference < 4.0, "{encoder}: {difference}");
            }
        }
    }

    #[test]
    fn hdr_looks_as_in_the_player() {
        use crate::tonemap::tests::{COLORS, HDR10, PATCH, assert_shown, file};
        for encoder in ["hevc_nvenc", "av1_nvenc"] {
            let source = file(&format!("preview-hdr-{encoder}"), encoder, HDR10);
            let width = COLORS.len() * PATCH / 2;
            let shown = all(&source, (width as u32, PATCH as u32 * 3));
            // Two key pictures three times, and the end.
            assert_eq!(shown.len(), 7);
            for (picture, _) in &shown[..6] {
                let pixels = picture.as_ref().unwrap().as_bytes();
                assert_shown(pixels, width, 2, 3.0, encoder);
            }
            std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn a_drop_stops_it_at_once() {
        let source = sample("preview-drop", THREE_KEYS);
        let (sender, shown) = channel();
        let pace = (Duration::from_secs(60), 3);
        let preview = Preview::paced(source.clone(), (160, 90), pace, move |picture, _| {
            sender.send(picture.is_some()).is_ok()
        });
        assert_eq!(shown.recv_timeout(Duration::from_secs(10)), Ok(true));
        drop(preview);
        // The thread ends, without a final call.
        assert_eq!(
            shown.recv_timeout(Duration::from_secs(5)),
            Err(RecvTimeoutError::Disconnected)
        );
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
    }

    #[test]
    fn an_open_file_can_be_renamed_and_deleted() {
        let source = sample("preview-shared", THREE_KEYS);
        let mut input = open_shared(&source).unwrap();
        let renamed = source.with_file_name("renamed.mkv");
        std::fs::rename(&source, &renamed).unwrap();
        std::fs::remove_file(&renamed).unwrap();
        assert!(!renamed.exists());
        let video = input.streams().best(media::Type::Video).unwrap().index();
        let mut packet = Packet::empty();
        let mut pictures = 0;
        while packet.read(&mut input).is_ok() {
            pictures += u32::from(packet.stream() == video);
        }
        assert_eq!(pictures, 360);
        input.seek(0, ..).unwrap();
        packet.read(&mut input).unwrap();
        drop(input);
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_broken_or_missing_file_just_ends() {
        let path = std::env::temp_dir().join(format!("latch-broken-{}.mp4", std::process::id()));
        // Noise without a pattern that any format would recognise.
        let noise: Vec<u8> = (0u32..100_000)
            .map(|at| (at.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        std::fs::write(&path, noise).unwrap();
        for _ in 0..2 {
            let shown = all(&path, (160, 90));
            assert_eq!(shown.len(), 1);
            assert!(shown[0].0.is_none());
            let _ = std::fs::remove_file(&path);
        }
    }
}
