//! The sound of a recording as a picture for the timeline. The file is read once in the background,
//! while it is open in the player.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ffmpeg_next::{Packet, ffi, media};
use slint::{Rgb8Pixel, SharedPixelBuffer};
use windows::Win32::System::Threading::{
    GetCurrentThread, SetThreadPriority, THREAD_MODE_BACKGROUND_BEGIN,
};

use crate::player::{Mix, Track, micros, text};
use crate::preview::open_shared;
use crate::speaker::RATE;
use crate::trim::SECOND;

/// Samples behind one stored peak: 10 ms.
const BLOCK: usize = RATE as usize / 100;

/// How much of its lane sound at full scale fills at 100 %; at 200 % all of it.
const ROOM: f32 = std::f32::consts::FRAC_1_SQRT_2;

/// The loudest sample of every block, 0 to 1, for every audio track.
type Peaks = Vec<Vec<f32>>;

/// A lane of the picture: its tracks, each with its level.
pub type Lane = Vec<(usize, f32)>;

/// What the picture shows and how.
#[derive(Clone, Copy)]
pub struct View {
    /// Seconds.
    pub from: f64,
    pub span: f64,
    /// In physical pixels, like the others.
    pub size: (u32, u32),
    /// The width of a bar, and from one to the next.
    pub bar: (u32, u32),
}

#[derive(Clone, Copy)]
pub struct Colours {
    pub background: Rgb8Pixel,
    pub sound: Rgb8Pixel,
}

/// Dropping it ends the reading.
pub struct Waveform {
    peaks: Arc<Mutex<Peaks>>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for Waveform {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

impl Waveform {
    /// `changed` is told now and then that there is more, and with `true` that the file is closed.
    pub fn read(path: PathBuf, changed: impl Fn(bool) + Send + 'static) -> Self {
        let peaks = Arc::new(Mutex::new(Peaks::new()));
        let cancelled = Arc::new(AtomicBool::new(false));
        let waveform = Self {
            peaks: peaks.clone(),
            cancelled: cancelled.clone(),
        };
        std::thread::spawn(move || {
            // Also for the disk: a game may be running and recordings are large.
            let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_MODE_BACKGROUND_BEGIN) };
            // Without its sound the timeline still works, and the player reports a damaged file.
            let _ = read(&path, &peaks, &cancelled, &|| changed(false));
            changed(true);
        });
        waveform
    }

    /// Lanes below each other; the tracks of a lane are drawn over each other.
    pub fn draw(
        &self,
        view: View,
        lanes: &[Lane],
        colours: Colours,
    ) -> SharedPixelBuffer<Rgb8Pixel> {
        draw(&self.peaks.lock().unwrap(), view, lanes, colours)
    }
}

fn read(
    path: &Path,
    peaks: &Mutex<Peaks>,
    cancelled: &AtomicBool,
    changed: &dyn Fn(),
) -> Result<(), String> {
    let mut input = open_shared(path).map_err(text)?;
    let origin = unsafe { (*input.as_ptr()).start_time }.max(0);
    let mut tracks = Vec::new();
    let mut count = 0;
    for mut stream in input.streams_mut() {
        let audio = stream.parameters().medium() == media::Type::Audio;
        count += usize::from(audio);
        if audio && let Ok(track) = Track::open(&stream) {
            tracks.push((count - 1, track, stream.time_base(), Mix::new(1)));
        } else {
            unsafe { (*stream.as_mut_ptr()).discard = ffi::AVDiscard::AVDISCARD_ALL };
        }
    }
    if tracks.is_empty() {
        return Ok(());
    }
    *peaks.lock().unwrap() = vec![Vec::new(); count];
    let mut told = Instant::now();
    let mut packet = Packet::empty();
    loop {
        if cancelled.load(Ordering::Relaxed) {
            return Ok(());
        }
        let at_end = match packet.read(&mut input) {
            Ok(()) => false,
            // The reader continues after damaged data.
            Err(ffmpeg_next::Error::InvalidData) => continue,
            Err(_) => true,
        };
        for (index, track, base, mix) in &mut tracks {
            let mut read = 0;
            if !at_end {
                if track.stream != packet.stream() {
                    continue;
                }
                let time = packet.pts().or(packet.dts()).unwrap_or(0);
                // A gap in the sound is known to be silent once the sound after it was read.
                read = (micros(time, *base) - origin) * RATE / SECOND;
                track.decode(&packet, origin, mix, 0);
            }
            let ready = mix.ready(read, at_end);
            let blocks = (ready - mix.start).max(0) as usize / BLOCK + usize::from(at_end);
            let samples = mix.take(blocks * BLOCK, ready);
            let loudest = samples.chunks(BLOCK).map(|block| {
                let samples = block.iter().flatten();
                samples.fold(0.0, |peak: f32, sample| peak.max(sample.abs()))
            });
            peaks.lock().unwrap()[*index].extend(loudest);
        }
        if at_end {
            return Ok(());
        }
        if told.elapsed() >= Duration::from_millis(300) {
            told = Instant::now();
            changed();
        }
    }
}

fn draw(
    peaks: &Peaks,
    view: View,
    lanes: &[Lane],
    colours: Colours,
) -> SharedPixelBuffer<Rgb8Pixel> {
    let mut picture = SharedPixelBuffer::new(view.size.0, view.size.1);
    let pixels = picture.make_mut_slice();
    pixels.fill(colours.background);
    let [width, height, bar, step] =
        [view.size.0, view.size.1, view.bar.0, view.bar.1.max(1)].map(|size| size as usize);
    let height_of_lane = height / lanes.len().max(1);
    let block = |x: usize| {
        let time = view.from + view.span * x as f64 / width as f64;
        (time * RATE as f64 / BLOCK as f64) as usize
    };
    for (index, lane) in lanes.iter().enumerate() {
        let middle = index * height_of_lane + height_of_lane / 2;
        for x in (0..width).step_by(step) {
            // The loudest track; `None` where nothing was read yet.
            let peak = lane.iter().filter_map(|(track, level)| {
                let track = peaks.get(*track)?;
                let to = block(x + step).max(block(x) + 1).min(track.len());
                let blocks = track
                    .get(block(x)..to)
                    .filter(|blocks| !blocks.is_empty())?;
                Some(blocks.iter().copied().fold(0.0, f32::max) * level)
            });
            let Some(peak) = peak.reduce(f32::max) else {
                continue;
            };
            // The root makes speech visible next to loud game sound. Room is left for higher levels.
            let share = (peak.sqrt() * ROOM).min(1.0);
            let half = (share * (height_of_lane as f32 / 2.0 - 2.0))
                .round()
                .max(0.0) as usize;
            for y in middle.saturating_sub(half)..(middle + half + 1).min(height) {
                pixels[y * width + x..y * width + (x + bar).min(width)].fill(colours.sound);
            }
        }
    }
    picture
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trim::tests::{NVENC, sample};

    const COLOURS: Colours = Colours {
        background: Rgb8Pixel::new(0, 0, 0),
        sound: Rgb8Pixel::new(90, 160, 250),
    };

    #[test]
    fn peaks_follow_the_sound_of_every_track() {
        let source = sample("waveform", NVENC);
        let peaks = Mutex::new(Peaks::new());
        read(&source, &peaks, &AtomicBool::new(false), &|| {}).unwrap();
        let peaks = peaks.into_inner().unwrap();
        assert_eq!(peaks.len(), 2);
        for track in &peaks {
            assert!((600..=604).contains(&track.len()), "{}", track.len());
            // FFmpeg's tone has an amplitude of an eighth, and mono is spread over two channels.
            let steady = &track[10..590];
            assert!(steady.iter().all(|peak| (0.07..0.11).contains(peak)));
        }
        std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
    }

    /// Prints how long a real recording takes: `LATCH_WAVEFORM=file`.
    #[test]
    #[ignore = "needs a recording"]
    fn measure() {
        let source = PathBuf::from(std::env::var("LATCH_WAVEFORM").unwrap());
        let (told, closed) = std::sync::mpsc::channel();
        let start = Instant::now();
        let waveform = Waveform::read(source, move |done| told.send(done).unwrap());
        let updates = closed.iter().take_while(|done| !done).count();
        let took = start.elapsed();
        let peaks = waveform.peaks.lock().unwrap();
        let seconds = peaks.iter().map(|track| track.len() / 100);
        println!(
            "{:?} s, {updates} updates, {took:.1?}",
            seconds.collect::<Vec<_>>()
        );
        let start = Instant::now();
        let view = View {
            from: 0.0,
            span: peaks[0].len() as f64 / 100.0,
            size: (2000, 100),
            bar: (3, 5),
        };
        draw(&peaks, view, &[vec![(0, 1.0)], vec![(1, 1.0)]], COLOURS);
        println!("drawn in {:.1?}", start.elapsed());
    }

    /// Drawn rows of a column of 40 rows.
    fn rows(peaks: &Peaks, view: View, lanes: &[Lane], x: usize) -> Vec<bool> {
        let picture = draw(peaks, view, lanes, COLOURS);
        let column = picture.as_slice().iter().skip(x).step_by(30);
        column.map(|pixel| *pixel == COLOURS.sound).collect()
    }

    const VIEW: View = View {
        from: 0.0,
        span: 3.0,
        size: (30, 40),
        bar: (1, 1),
    };

    #[test]
    fn a_picture_shows_the_chosen_time_in_lanes() {
        // Silence, then full scale from 1 s to 2 s in the first track only.
        let loud = [vec![0.0; 100], vec![1.0; 100], vec![0.0; 100]].concat();
        let peaks = vec![loud, vec![0.0; 300]];
        let lanes = [vec![(0, 1.0)], vec![(1, 1.0)]];
        let count = |from, span, x: usize| {
            let rows = rows(&peaks, View { from, span, ..VIEW }, &lanes, x);
            let drawn = |lane: &[bool]| lane.iter().filter(|row| **row).count();
            (drawn(&rows[..20]), drawn(&rows[20..]))
        };
        assert_eq!(count(0.0, 3.0, 5), (1, 1));
        assert_eq!(count(0.0, 3.0, 15), (13, 1));
        assert_eq!(count(1.0, 0.5, 0), (13, 1));
        // Beyond what was read nothing is drawn.
        assert_eq!(count(0.0, 6.0, 20), (0, 0));
        assert_eq!(count(50.0, 1.0, 0), (0, 0));
        let nothing = View {
            size: (0, 0),
            ..VIEW
        };
        draw(&Vec::new(), nothing, &lanes, COLOURS);
        draw(&Vec::new(), VIEW, &[], COLOURS);
    }

    #[test]
    fn a_level_changes_the_height_and_tracks_can_share_a_lane() {
        let peaks = vec![vec![0.25; 300], vec![1.0; 300]];
        let drawn = |lanes: &[Lane]| {
            let rows = rows(&peaks, VIEW, lanes, 3);
            rows.iter().filter(|row| **row).count()
        };
        let quiet = drawn(&[vec![(0, 1.0)]]);
        assert!(drawn(&[vec![(0, 2.0)]]) > quiet && drawn(&[vec![(0, 0.5)]]) < quiet);
        assert_eq!(drawn(&[vec![(0, 0.0)]]), 1);
        // At 200 % full scale fills the lane, but for a row or two at its ends.
        assert_eq!(drawn(&[vec![(1, 2.0)]]), 37);
        assert_eq!(drawn(&[vec![(0, 1.0), (1, 1.0)]]), drawn(&[vec![(1, 1.0)]]));
    }

    #[test]
    fn bars_leave_gaps() {
        let bars = View {
            bar: (2, 3),
            ..VIEW
        };
        let peaks = vec![vec![1.0; 300]];
        let drawn = (0..6).map(|x| rows(&peaks, bars, &[vec![(0, 1.0)]], x)[20]);
        let expected = [true, true, false, true, true, false];
        assert_eq!(drawn.collect::<Vec<_>>(), expected);
    }
}
