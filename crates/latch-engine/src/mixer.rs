//! Sums the captured sources into one AAC track (`audio.tracks: mixed`).
//!
//! Every device runs on its own clock, so samples are placed by their QPC capture time on one shared
//! 48 kHz timeline, and the mixed track is continuous whatever the devices do. Sources are added as
//! they are: no gain, no levelling; only sums beyond full scale are clipped.

use windows::Win32::Media::Audio::{
    AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY, AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR,
};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

use crate::aac::AacEncoder;
use crate::audio::{AudioPacket, capture_format};
use crate::replay::EncodedPacket;

/// Samples per second and channel. Positions and lengths below count such stereo frames.
const RATE: i64 = 48_000;
/// Frames of one AAC packet; the mix leaves in multiples of it.
const BLOCK: i64 = 1024;
/// How long a connected source that delivers nothing holds the mix back (0.5 s).
const LATENCY: i64 = RATE / 2;
/// A capture time this far off (20 ms) is a real gap or overlap, not clock drift.
const JUMP: i64 = RATE / 50;
/// Average drift (1 ms) from which a source is moved by single samples.
const DRIFT: f64 = 48.0;
/// Packets (about 10 ms each) the drift is averaged over; single capture times jitter.
const SMOOTHING: f64 = 100.0;

pub struct Mixer {
    timeline: Timeline,
    encoder: AacEncoder,
}

impl Mixer {
    pub fn new(track: u16) -> Result<Self, String> {
        Ok(Self {
            timeline: Timeline::default(),
            encoder: AacEncoder::new(track, &capture_format())?,
        })
    }

    pub fn parameters(&self) -> ffmpeg_next::codec::Parameters {
        self.encoder.parameters()
    }

    pub fn push(&mut self, source: usize, packet: &AudioPacket) {
        let samples: Vec<f32> = packet
            .data
            .chunks_exact(4)
            .map(|s| f32::from_le_bytes([s[0], s[1], s[2], s[3]]))
            .collect();
        let flagged = |flag: i32| packet.flags & flag as u32 != 0;
        let captured = (!flagged(AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0))
            .then(|| position(packet.qpc_100ns as i64));
        let gap = flagged(AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0);
        self.timeline.push(source, &samples, captured, gap, now());
    }

    /// The source has no device at the moment; the mix goes on without it.
    pub fn disconnect(&mut self, source: usize) {
        self.timeline.sources[source] = Source::default();
    }

    /// Encodes what every connected source has delivered. Also to be called while nothing arrives,
    /// so that the track continues (with silence).
    pub fn encode(&mut self) -> Result<Vec<EncodedPacket>, String> {
        match self.timeline.take(now()) {
            Some((at, samples)) => self.encoder.encode_samples(&samples, micros(at)),
            None => Ok(Vec::new()),
        }
    }

    pub fn flush(&mut self) -> Result<Vec<EncodedPacket>, String> {
        let mut packets = Vec::new();
        if let Some((at, samples)) = self.timeline.take_rest() {
            packets = self.encoder.encode_samples(&samples, micros(at))?;
        }
        packets.extend(self.encoder.flush()?);
        Ok(packets)
    }
}

/// QPC time in 100 ns units, as WASAPI reports it, to a position on the timeline.
fn position(qpc_100ns: i64) -> i64 {
    qpc_100ns * 3 / 625
}

fn micros(position: i64) -> i64 {
    position * 125 / 6
}

fn now() -> i64 {
    let (mut counter, mut frequency) = (0, 0);
    // Cannot fail on any supported Windows version.
    unsafe {
        let _ = QueryPerformanceCounter(&mut counter);
        let _ = QueryPerformanceFrequency(&mut frequency);
    }
    (i128::from(counter) * i128::from(RATE) / i128::from(frequency.max(1))) as i64
}

#[derive(Default)]
struct Source {
    /// Where its next sample goes; `None` until it delivers.
    next: Option<i64>,
    drift: f64,
}

#[derive(Default)]
struct Timeline {
    sources: [Source; 2],
    /// Position of `sum[0]`; `None` before the first packet. Everything earlier has left.
    start: Option<i64>,
    /// Interleaved stereo sum of what has arrived since `start`.
    sum: Vec<f32>,
}

impl Timeline {
    /// `captured` = position of the first sample by the device's timestamp, if it gave a valid one.
    fn push(
        &mut self,
        source: usize,
        mut samples: &[f32],
        captured: Option<i64>,
        gap: bool,
        now: i64,
    ) {
        let frames = samples.len() as i64 / 2;
        if frames == 0 {
            return;
        }
        // Some drivers report nonsense; then the time of arrival has to do.
        let captured = captured
            .filter(|at| (at - now).abs() < RATE)
            .unwrap_or(now - frames);
        let state = &mut self.sources[source];
        let mut repeat = None;
        let mut at = captured;
        if let Some(next) = state.next {
            let error = captured - next;
            if error.abs() > JUMP || (gap && error.abs() as f64 > DRIFT) {
                state.drift = 0.0;
                if at < next {
                    // The source already filled this time.
                    let overlap = (next - at).min(frames);
                    samples = &samples[overlap as usize * 2..];
                    at = next;
                }
            } else {
                at = next;
                state.drift += (error as f64 - state.drift) / SMOOTHING;
                // shortcut: drift is taken up by repeating or dropping single samples; resample if
                // that is ever audible.
                if state.drift > DRIFT {
                    state.drift -= 1.0;
                    repeat = Some(next);
                    at += 1;
                } else if state.drift < -DRIFT {
                    state.drift += 1.0;
                    samples = &samples[2..];
                }
            }
        }
        state.next = Some(at + samples.len() as i64 / 2);
        if let Some(position) = repeat {
            self.add(position, &samples[..2]);
        }
        self.add(at, samples);
    }

    fn add(&mut self, at: i64, samples: &[f32]) {
        let offset = at - *self.start.get_or_insert(at);
        // Too late for what has already left.
        let late = ((-offset).max(0) as usize * 2).min(samples.len());
        let samples = &samples[late..];
        if samples.is_empty() {
            return;
        }
        let from = offset.max(0) as usize * 2;
        if self.sum.len() < from + samples.len() {
            self.sum.resize(from + samples.len(), 0.0);
        }
        for (sum, sample) in self.sum[from..].iter_mut().zip(samples) {
            *sum += sample;
        }
    }

    /// Position and samples of the whole blocks that are complete.
    fn take(&mut self, now: i64) -> Option<(i64, Vec<f32>)> {
        let start = self.start?;
        let complete = self.sources.iter().filter_map(|source| source.next).min();
        let ready = complete.map_or(now - LATENCY, |next| next.max(now - LATENCY)) - start;
        let buffered = self.sum.len() as i64 / 2;
        let frames = if ready <= buffered + RATE {
            ready / BLOCK * BLOCK
        } else if buffered > 0 {
            (buffered + BLOCK - 1) / BLOCK * BLOCK
        } else {
            // Nothing ran for a while (such as standby): leave a gap instead of a burst of silence,
            // which would overflow the recording's queue.
            self.start = Some(start + ready / BLOCK * BLOCK);
            return None;
        };
        (frames > 0).then(|| self.leave(start, frames))
    }

    fn take_rest(&mut self) -> Option<(i64, Vec<f32>)> {
        let frames = self.sum.len() as i64 / 2;
        let start = self.start?;
        (frames > 0).then(|| self.leave(start, frames))
    }

    fn leave(&mut self, start: i64, frames: i64) -> (i64, Vec<f32>) {
        let count = frames as usize * 2;
        if self.sum.len() < count {
            self.sum.resize(count, 0.0);
        }
        self.start = Some(start + frames);
        let samples = self.sum.drain(..count);
        (start, samples.map(|s| s.clamp(-1.0, 1.0)).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKET: i64 = 480;
    const T: i64 = 1_000_000;

    fn tone(level: f32) -> Vec<f32> {
        vec![level; PACKET as usize * 2]
    }

    /// Everything taken so far as one run; panics if the blocks are not contiguous.
    #[derive(Default)]
    struct Output {
        start: Option<i64>,
        samples: Vec<f32>,
    }

    impl Output {
        fn take(&mut self, timeline: &mut Timeline, now: i64) {
            if let Some((at, samples)) = timeline.take(now) {
                let start = *self.start.get_or_insert(at);
                assert_eq!(at, start + self.samples.len() as i64 / 2);
                assert_eq!(samples.len() as i64 % (BLOCK * 2), 0);
                self.samples.extend(samples);
            }
        }

        fn at(&self, position: i64) -> f32 {
            self.samples[(position - self.start.unwrap()) as usize * 2]
        }
    }

    #[test]
    fn sources_are_summed_unscaled_at_their_capture_time() {
        let (mut timeline, mut out) = (Timeline::default(), Output::default());
        for i in 0..100 {
            let at = T + i * PACKET;
            timeline.push(0, &tone(0.25), Some(at), false, at + PACKET);
            // The second source starts 100 ms later, between two packets of the first.
            if i >= 10 {
                timeline.push(1, &tone(0.5), Some(at + 100), false, at + PACKET);
            }
            out.take(&mut timeline, at + PACKET);
        }
        let joined = T + 10 * PACKET + 100;
        assert_eq!(out.start, Some(T));
        assert_eq!((out.at(joined - 1), out.at(joined)), (0.25, 0.75));
        assert!(
            out.samples[(joined - T) as usize * 2..]
                .iter()
                .all(|s| *s == 0.75)
        );
        assert!(out.samples.len() as i64 / 2 >= 99 * PACKET - BLOCK);
    }

    #[test]
    fn sums_beyond_full_scale_are_clipped() {
        let mut timeline = Timeline::default();
        for source in 0..2 {
            for i in 0..3 {
                timeline.push(source, &tone(-0.8), Some(T + i * PACKET), false, T);
            }
        }
        let (_, samples) = timeline.take(T).unwrap();
        assert!(samples.iter().all(|s| *s == -1.0));
    }

    #[test]
    fn a_quiet_or_missing_source_delays_the_mix_at_most_by_the_latency() {
        let (mut timeline, mut out) = (Timeline::default(), Output::default());
        timeline.push(1, &tone(0.5), Some(T), false, T);
        for i in 0..200 {
            let at = T + i * PACKET;
            timeline.push(0, &tone(0.25), Some(at), false, at + PACKET);
            out.take(&mut timeline, at + PACKET);
        }
        let now = T + 200 * PACKET;
        let end = |out: &Output| T + out.samples.len() as i64 / 2;
        assert!((now - LATENCY - end(&out)) < BLOCK && end(&out) <= now - LATENCY);
        // Once it is known to be gone nothing waits for it.
        timeline.sources[1] = Source::default();
        out.take(&mut timeline, now);
        assert!(now - end(&out) < BLOCK);
        // Without any source the track goes on with silence.
        timeline.sources[0] = Source::default();
        for i in 1..=20 {
            out.take(&mut timeline, now + i * RATE / 10);
        }
        assert!(end(&out) > now + RATE);
        assert_eq!((out.at(now - 1), out.at(now + RATE / 2)), (0.25, 0.0));
    }

    #[test]
    fn drifting_clocks_and_jitter_stay_aligned_without_gaps() {
        // One device 300 ppm fast, one slow, both with jittering capture times, for 5 minutes.
        for ppm in [-300i64, 300] {
            let (mut timeline, mut out) = (Timeline::default(), Output::default());
            for i in 0..30_000 {
                let at = T + i * PACKET + i * PACKET * ppm / 1_000_000;
                let jitter = [0, 25, -30, 10][i as usize % 4];
                timeline.push(0, &tone(0.5), Some(at + jitter), false, at + PACKET);
                out.take(&mut timeline, at + PACKET);
                let next = timeline.sources[0].next.unwrap();
                assert!((next - at - PACKET).abs() < 100, "{ppm} {i}");
            }
            assert!(out.samples.iter().all(|s| *s == 0.5));
        }
    }

    #[test]
    fn gaps_become_silence_and_overlaps_are_not_added_twice() {
        let mut timeline = Timeline::default();
        let push = |timeline: &mut Timeline, at| {
            timeline.push(0, &tone(0.5), Some(at), false, at + PACKET);
        };
        push(&mut timeline, T);
        push(&mut timeline, T + 4 * PACKET);
        push(&mut timeline, T + PACKET);
        let (at, samples) = timeline.take_rest().unwrap();
        assert_eq!((at, samples.len() as i64 / 2), (T, 5 * PACKET));
        let level = |packet: i64| samples[(packet * PACKET) as usize * 2];
        assert_eq!(
            (level(0), level(1), level(3), level(4)),
            (0.5, 0.0, 0.0, 0.5)
        );
        assert!(samples.iter().all(|s| *s <= 0.5));
    }

    #[test]
    fn nonsense_capture_times_and_long_pauses_do_not_flood_the_track() {
        let mut timeline = Timeline::default();
        timeline.push(0, &tone(0.5), Some(0), false, T);
        timeline.push(0, &tone(0.5), Some(T * 100), false, T + PACKET);
        timeline.push(0, &tone(0.5), None, false, T + 2 * PACKET);
        assert_eq!(timeline.start, Some(T - PACKET));
        assert_eq!(timeline.sum.len() as i64, 3 * PACKET * 2);
        // An hour of standby: what was captured leaves, then the timeline skips ahead.
        let later = T + 3600 * RATE;
        let (_, samples) = timeline.take(later).unwrap();
        assert_eq!(samples.len() as i64, 2 * BLOCK * 2);
        assert!(timeline.take(later).is_none());
        timeline.push(0, &tone(0.5), Some(later), false, later);
        assert!(timeline.sum.len() as i64 / 2 <= LATENCY + BLOCK + PACKET);
    }
}
