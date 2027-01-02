//! What the monitor says about frames, from present times of any source, and the reader of the
//! present times a hooked game writes (`latch_hook::FrameRing`).

use std::collections::VecDeque;
use std::sync::atomic::Ordering::{Acquire, Relaxed, Release, SeqCst};

use latch_hook::{FRAME_SAMPLES, FRAMES_VERSION, FrameRing, frames_name};
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Memory::{
    FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW,
    UnmapViewOfFile,
};
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::core::HSTRING;

use super::dlss::Snapshot;
use super::values::FrameValues;

/// 100 ns, the unit of all times here.
const SECOND: i64 = 10_000_000;
const HISTORY: i64 = 60 * SECOND;
const GRAPH: i64 = 10 * SECOND;
/// More than this without a Present is a pause (loading, minimised), not a frame.
const PAUSE: i64 = SECOND;
pub const GRAPH_STEPS: usize = 150;
/// Below this a 1 % (0.1 %) low would be the one or two worst frames only.
const LOW_1_FRAMES: usize = 200;
const LOW_01_FRAMES: usize = 1000;
/// 60 s at over 2000 FPS.
const MAX_FRAMES: usize = 1 << 17;

struct Frame {
    at: i64,
    /// Since the Present before it; 0 = unknown (the first one, or after a pause).
    ms: f32,
}

#[derive(Default)]
pub struct FrameStats {
    frames: VecDeque<Frame>,
    broken: bool,
    slowest: Vec<f32>,
}

impl FrameStats {
    /// A Present at `at` (QPC in 100 ns). In order: an earlier time than the last is ignored.
    pub fn add(&mut self, at: i64) {
        let mut ms = 0.0;
        if let Some(last) = self.frames.back() {
            let since = at - last.at;
            if since < -PAUSE {
                // The clock jumped back; nothing before it can be compared.
                self.frames.clear();
            } else if since <= 0 {
                return;
            } else if since <= PAUSE && !self.broken {
                ms = since as f32 / 10_000.0;
            }
        }
        self.broken = false;
        self.frames.push_back(Frame { at, ms });
        while self.frames.len() > MAX_FRAMES
            || self.frames.front().is_some_and(|f| f.at <= at - HISTORY)
        {
            self.frames.pop_front();
        }
    }

    /// Presents were missed: the time to the next one is not a frame time.
    pub fn skip(&mut self) {
        self.broken = true;
    }

    /// Forgets everything, e.g. for another game or when the game comes back to the front.
    pub fn clear(&mut self) {
        self.frames.clear();
        self.broken = false;
    }

    /// `None` when nothing was presented in the last 10 s.
    pub fn values(&mut self, now: i64) -> Option<FrameValues> {
        let last = self.frames.back()?.at;
        if last <= now - GRAPH {
            return None;
        }
        // Whole steps of the clock, so that a frame stays in its step from one drawing to the next.
        const STEP: i64 = GRAPH / GRAPH_STEPS as i64;
        let graph_start = (now.div_euclid(STEP) - GRAPH_STEPS as i64) * STEP;
        let mut graph = vec![0.0f32; GRAPH_STEPS];
        let (mut second, mut second_ms) = (0u32, 0.0f32);
        let mut total_ms = 0.0f64;
        let mut longest = 0.0f32;
        let mut last_ms = 0.0;
        self.slowest.clear();
        for frame in &self.frames {
            if frame.ms <= 0.0 || frame.at <= now - HISTORY || frame.at > now {
                continue;
            }
            self.slowest.push(frame.ms);
            total_ms += f64::from(frame.ms);
            last_ms = frame.ms;
            if frame.at > now - SECOND {
                second += 1;
                second_ms += frame.ms;
            }
            if frame.at > now - GRAPH {
                longest = longest.max(frame.ms);
            }
            if frame.at >= graph_start {
                // A frame longer than a step also fills the steps in which nothing was presented.
                let end = (frame.at - graph_start) / STEP;
                let begin = frame.at - (f64::from(frame.ms) * 10_000.0) as i64 - graph_start;
                let begin = (begin.div_euclid(STEP) + 1).clamp(0, end);
                for step in begin..=end {
                    if let Some(value) = graph.get_mut(step as usize) {
                        *value = value.max(frame.ms);
                    }
                }
            }
        }
        // The frame that has not ended yet.
        let open = now - last;
        let open_ms = open as f32 / 10_000.0;
        if open <= PAUSE && last_ms > 0.0 {
            let begin = ((last - graph_start).div_euclid(STEP) + 1).max(0) as usize;
            for value in graph.iter_mut().skip(begin) {
                *value = last_ms.max(open_ms);
            }
        }
        if second > 0 && open_ms > 2.0 * second_ms / second as f32 {
            second_ms += open_ms;
        }
        let (fps, frame_ms) = if second > 0 {
            (
                second as f32 * 1000.0 / second_ms,
                second_ms / second as f32,
            )
        } else {
            (0.0, 0.0)
        };
        let count = self.slowest.len();
        let low_1 = (count >= LOW_1_FRAMES).then(|| low(&mut self.slowest, 0.01));
        let low_01 = (count >= LOW_01_FRAMES).then(|| low(&mut self.slowest, 0.001));
        Some(FrameValues {
            fps,
            frame_ms,
            average_fps: (count > 0).then(|| (count as f64 * 1000.0 / total_ms) as f32),
            low_1,
            low_01,
            longest_ms: (longest > 0.0).then_some(longest),
            graph,
        })
    }
}

/// FPS of the mean of the slowest `share` of `times`, which it reorders.
fn low(times: &mut [f32], share: f32) -> f32 {
    let count = ((times.len() as f32 * share).round() as usize).clamp(1, times.len());
    times.select_nth_unstable_by(count - 1, |a, b| b.total_cmp(a));
    1000.0 * count as f32 / times[..count].iter().sum::<f32>()
}

/// Reads the present times of a hooked game. The hook writes them only while this exists.
pub struct FrameReader {
    mapping: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    next: u64,
}

// The view is shared memory of atomics; the handle belongs to the process, not to a thread.
unsafe impl Send for FrameReader {}

impl FrameReader {
    /// `Err` also while the hook has not created the mapping yet: try again later.
    pub fn open(pid: u32) -> Result<Self, String> {
        Self::open_named(&frames_name(pid))
    }

    fn open_named(name: &str) -> Result<Self, String> {
        let access = FILE_MAP_READ | FILE_MAP_WRITE;
        let mapping = unsafe { OpenFileMappingW(access.0, false, &HSTRING::from(name)) }
            .map_err(|error| format!("no frame times from the hook: {error}"))?;
        let view =
            unsafe { MapViewOfFile(mapping, access, 0, 0, std::mem::size_of::<FrameRing>()) };
        if view.Value.is_null() {
            let error = windows::core::Error::from_thread();
            let _ = unsafe { CloseHandle(mapping) };
            return Err(format!("frame times of the hook: {error}"));
        }
        let version =
            unsafe { (&raw const (*view.Value.cast::<FrameRing>()).version).read_volatile() };
        if version != FRAMES_VERSION {
            unsafe {
                let _ = UnmapViewOfFile(view);
                let _ = CloseHandle(mapping);
            }
            return Err(format!(
                "frame times of the hook have version {version}, expected {FRAMES_VERSION}"
            ));
        }
        let mut reader = Self {
            mapping,
            view,
            next: 0,
        };
        let ring = reader.ring();
        ring.reader.store(unsafe { GetCurrentProcessId() }, SeqCst);
        ring.wanted.store(latch_hook::WANTED_FRAMES, SeqCst);
        // What is there now was written for an earlier reader.
        reader.next = ring.head.load(Acquire);
        Ok(reader)
    }

    fn ring(&self) -> &FrameRing {
        unsafe { &*self.view.Value.cast::<FrameRing>() }
    }

    /// Moves the new present times into `stats`.
    pub fn read(&mut self, stats: &mut FrameStats) {
        let ring = self.ring();
        let size = FRAME_SAMPLES as u64;
        let mut next = self.next;
        let head = ring.head.load(Acquire);
        if head < next {
            stats.skip();
            next = head;
        }
        // The oldest entry may be the one that is being written.
        let oldest = (head + 1).saturating_sub(size);
        if next < oldest {
            stats.skip();
            next = oldest;
        }
        while next < head {
            let at = ring.presents[(next % size) as usize].load(Acquire);
            if ring.head.load(Acquire) >= next + size {
                // Overwritten meanwhile; the next call goes on with what is left.
                break;
            }
            stats.add(at);
            next += 1;
        }
        self.next = next;
    }

    /// Of the back buffer; `None` before the first Present.
    pub fn size(&self) -> Option<(u32, u32)> {
        let ring = self.ring();
        let size = (ring.width.load(Relaxed), ring.height.load(Relaxed));
        (size.0 > 0 && size.1 > 0).then_some(size)
    }

    /// `WANTED_FRAMES`, or `WANTED_DLSS` for these and what the game asks DLSS for.
    pub fn want(&self, wanted: u32) {
        let ring = self.ring();
        if ring.wanted.load(Relaxed) != wanted {
            ring.wanted.store(wanted, SeqCst);
        }
    }

    pub fn dlss(&self) -> Snapshot {
        Snapshot::read(&self.ring().dlss)
    }
}

impl Drop for FrameReader {
    fn drop(&mut self) {
        let ring = self.ring();
        // Another engine may have taken over.
        if ring.reader.load(SeqCst) == unsafe { GetCurrentProcessId() } {
            ring.wanted.store(0, Release);
        }
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.mapping);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows::Win32::System::Memory::{CreateFileMappingW, PAGE_READWRITE};

    const START: i64 = 1_234_567_890_123;

    /// Presents every `ms` for `seconds`, the first at `from`; returns the time of the last.
    fn run(stats: &mut FrameStats, from: i64, ms: f64, seconds: f64) -> i64 {
        let count = (seconds * 1000.0 / ms).round() as i64;
        let at = |n: i64| from + (n as f64 * ms * 10_000.0) as i64;
        (0..=count).for_each(|n| stats.add(at(n)));
        at(count)
    }

    fn close(a: f32, b: f32) -> bool {
        (a - b).abs() <= b.abs() * 0.01
    }

    #[test]
    fn a_steady_game() {
        let mut stats = FrameStats::default();
        let end = run(&mut stats, START, 8.0, 70.0);
        let values = stats.values(end).unwrap();
        for fps in [
            Some(values.fps),
            values.average_fps,
            values.low_1,
            values.low_01,
        ] {
            assert!(close(fps.unwrap(), 125.0), "{fps:?}");
        }
        assert!(close(values.frame_ms, 8.0));
        assert!(close(values.longest_ms.unwrap(), 8.0));
        assert_eq!(values.graph.len(), GRAPH_STEPS);
        assert!(values.graph.iter().all(|ms| close(*ms, 8.0)));
        assert!(stats.frames.len() <= 7501);
    }

    #[test]
    fn lows_are_the_mean_of_the_slowest_frames() {
        let mut stats = FrameStats::default();
        let mut at = START;
        stats.add(at);
        // 1000 frames of 10 ms, 10 of them 20 ms and one of those 100 ms.
        for n in 0..1000 {
            at += match n {
                500 => 1_000_000,
                n if n % 100 == 0 => 200_000,
                _ => 100_000,
            };
            stats.add(at);
        }
        let values = stats.values(at).unwrap();
        assert!(close(values.low_1.unwrap(), 1000.0 / 28.0));
        assert!(close(values.low_01.unwrap(), 10.0));
        assert!(close(values.longest_ms.unwrap(), 100.0));
    }

    #[test]
    fn few_frames_give_no_lows() {
        let mut stats = FrameStats::default();
        assert_eq!(stats.values(START), None);
        stats.add(START);
        let values = stats.values(START).unwrap();
        assert_eq!((values.fps, values.average_fps), (0.0, None));
        assert_eq!(values.longest_ms, None);
        let end = run(&mut stats, START, 10.0, 1.5);
        assert_eq!(stats.values(end).unwrap().low_1, None);
        let end = run(&mut stats, end, 10.0, 3.0);
        let values = stats.values(end).unwrap();
        assert!(values.low_1.is_some() && values.low_01.is_none());
    }

    #[test]
    fn a_pause_is_not_a_frame() {
        let mut stats = FrameStats::default();
        let end = run(&mut stats, START, 10.0, 20.0);
        let end = run(&mut stats, end + 4 * SECOND, 10.0, 0.5);
        let values = stats.values(end).unwrap();
        assert!(close(values.fps, 100.0));
        assert!(close(values.average_fps.unwrap(), 100.0));
        assert!(close(values.low_01.unwrap(), 100.0));
        assert!(close(values.longest_ms.unwrap(), 10.0));
        // 0.5 s before the end back to 4.5 s before it: nothing.
        assert!(values.graph[90..140].iter().all(|ms| *ms == 0.0));
        assert!(close(values.graph[145], 10.0) && close(values.graph[70], 10.0));
    }

    #[test]
    fn a_game_that_stops_fades_out() {
        let mut stats = FrameStats::default();
        let end = run(&mut stats, START, 10.0, 5.0);
        let half = stats.values(end + SECOND / 2).unwrap();
        assert!(half.fps > 40.0 && half.fps < 60.0, "{}", half.fps);
        let stopped = stats.values(end + 2 * SECOND).unwrap();
        assert_eq!((stopped.fps, stopped.frame_ms), (0.0, 0.0));
        assert!(close(stopped.average_fps.unwrap(), 100.0));
        assert_eq!(stopped.graph[GRAPH_STEPS - 1], 0.0);
        assert_eq!(stats.values(end + 11 * SECOND), None);
    }

    #[test]
    fn long_frames_leave_no_holes_in_the_graph() {
        let mut stats = FrameStats::default();
        let end = run(&mut stats, START, 200.0, 12.0);
        let values = stats.values(end + SECOND / 10).unwrap();
        assert!(close(values.fps, 5.0));
        assert!(values.graph.iter().all(|ms| close(*ms, 200.0)));
    }

    #[test]
    fn one_long_frame_stays_in_its_place() {
        let mut stats = FrameStats::default();
        let end = run(&mut stats, START, 10.0, 5.0);
        let hitch = end + SECOND / 2;
        let end = run(&mut stats, hitch, 10.0, 2.0);
        let mut wide = |now| {
            let graph = stats.values(now).unwrap().graph;
            graph.iter().filter(|ms| **ms > 400.0).count()
        };
        let now = wide(end);
        assert!((7..=8).contains(&now) && now == wide(end + 30_000));
    }

    #[test]
    fn clock_jumps_and_repeated_times() {
        let mut stats = FrameStats::default();
        let end = run(&mut stats, START, 10.0, 5.0);
        stats.add(end);
        stats.add(end - 50_000);
        assert!(close(stats.values(end).unwrap().longest_ms.unwrap(), 10.0));
        let end = run(&mut stats, START - 3600 * SECOND, 20.0, 5.0);
        let values = stats.values(end).unwrap();
        assert!(close(values.average_fps.unwrap(), 50.0));
        // A time from the future is not shown, and the next real one starts again.
        stats.add(end + 3600 * SECOND);
        assert_eq!(stats.values(end).unwrap().average_fps, None);
        let end = run(&mut stats, end, 20.0, 2.0);
        assert!(close(stats.values(end).unwrap().fps, 50.0));
    }

    /// The hook's side of the mapping.
    struct Writer {
        mapping: HANDLE,
        view: MEMORY_MAPPED_VIEW_ADDRESS,
    }

    impl Writer {
        fn new(name: &str, version: u32) -> Self {
            unsafe {
                let size = std::mem::size_of::<FrameRing>();
                let mapping = CreateFileMappingW(
                    INVALID_HANDLE_VALUE,
                    None,
                    PAGE_READWRITE,
                    0,
                    size as u32,
                    &HSTRING::from(name),
                )
                .unwrap();
                let view = MapViewOfFile(mapping, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, size);
                (*view.Value.cast::<FrameRing>()).version = version;
                Self { mapping, view }
            }
        }

        fn ring(&self) -> &FrameRing {
            unsafe { &*self.view.Value.cast::<FrameRing>() }
        }

        fn present(&self, at: i64) {
            let head = self.ring().head.load(Relaxed);
            self.ring().presents[head as usize % FRAME_SAMPLES].store(at, Relaxed);
            self.ring().head.store(head + 1, Release);
        }
    }

    impl Drop for Writer {
        fn drop(&mut self) {
            unsafe {
                let _ = UnmapViewOfFile(self.view);
                let _ = CloseHandle(self.mapping);
            }
        }
    }

    #[test]
    fn the_reader_follows_the_ring() {
        let name = format!(r"Local\LatchFramesTest-{}", std::process::id());
        assert!(FrameReader::open_named(&name).is_err());
        let writer = Writer::new(&name, FRAMES_VERSION);
        writer.present(1);
        let mut reader = FrameReader::open_named(&name).unwrap();
        assert_eq!(writer.ring().wanted.load(SeqCst), 1);
        assert_eq!(writer.ring().reader.load(SeqCst), std::process::id());
        assert_eq!(reader.size(), None);
        writer.ring().width.store(1920, Relaxed);
        writer.ring().height.store(1080, Relaxed);
        writer.ring().dlss.preset.store(11, Relaxed);
        assert_eq!(reader.size(), Some((1920, 1080)));
        assert_eq!(reader.dlss().preset, 11);

        let mut stats = FrameStats::default();
        let mut at = START;
        for _ in 0..3 {
            for _ in 0..3000 {
                at += 50_000;
                writer.present(at);
            }
            reader.read(&mut stats);
        }
        assert_eq!(stats.frames.len(), 9000);
        // More than the ring holds: what is lost is not one long frame.
        for _ in 0..10_000 {
            at += 50_000;
            writer.present(at);
        }
        reader.read(&mut stats);
        assert!(close(stats.values(at).unwrap().longest_ms.unwrap(), 5.0));

        drop(reader);
        assert_eq!(writer.ring().wanted.load(SeqCst), 0);
    }

    #[test]
    fn another_version_is_refused() {
        let name = format!(r"Local\LatchFramesTest-{}-v", std::process::id());
        let writer = Writer::new(&name, FRAMES_VERSION + 1);
        assert!(FrameReader::open_named(&name).is_err());
        assert_eq!(writer.ring().wanted.load(SeqCst), 0);
    }
}
