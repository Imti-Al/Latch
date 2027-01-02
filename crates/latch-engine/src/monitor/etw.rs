//! FPS of games without the hook, from the Present events of Windows' event tracing (ETW).
//!
//! The session is opened with the engine and stays empty until an FPS value is wanted: some
//! anti-cheats block sessions that are opened after the game. Which events to read (DXGI 42 and 55,
//! D3D9 1, DxgKrnl 184) is known from PresentMon (MIT, Intel); no code of it is used.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use latch_hook::qpc_100ns;
use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, ERROR_SUCCESS};
use windows::Win32::System::Diagnostics::Etw::*;
use windows::Win32::System::Performance::QueryPerformanceFrequency;
use windows::core::{GUID, HSTRING, PCWSTR, PWSTR};

use super::frames::FrameStats;
use super::values::FrameValues;

const DXGI: GUID = GUID::from_u128(0xca11c036_0102_4a2d_a6ad_f03cfed5d3c9);
const D3D9: GUID = GUID::from_u128(0x783aca0a_790e_4d7f_8451_aa850511c6b9);
const DXG_KERNEL: GUID = GUID::from_u128(0x802ec45a_1e99_4b83_9920_87c98277ba9d);

/// Provider, keyword and events: the start of each Present.
const PROVIDERS: [(GUID, u64, &[u16]); 3] = [
    (DXGI, 0x2, &[42, 55]),
    (D3D9, 0x2, &[1]),
    (DXG_KERNEL, 0x800_0000, &[184]),
];
const INFORMATION_LEVEL: u8 = 4;
const PRESENT_TEST: u32 = 1;

const SECOND: i64 = 10_000_000;
/// Events arrive up to this late; only then does silence mean that the game stopped presenting.
const LATE: i64 = 2 * SECOND;
/// If nobody reads them.
const MAX_PENDING: usize = 1 << 16;

/// Where a Present was seen, the least exact first: the kernel sees those of the others again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Source {
    Kernel,
    D3d9,
    Dxgi,
}

#[derive(Debug, Clone, Copy)]
struct Present {
    at: i64,
    source: Source,
    /// Address of the swap chain in the game; 0 from the kernel.
    chain: u64,
}

#[derive(Default)]
struct Pending {
    pid: Option<u32>,
    presents: Vec<Present>,
}

#[derive(Default)]
struct Shared {
    pending: Mutex<Pending>,
    frequency: i64,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// `EVENT_TRACE_PROPERTIES` with the room for the name behind it.
#[repr(C)]
struct Properties {
    header: EVENT_TRACE_PROPERTIES,
    name: [u16; 256],
}

impl Properties {
    fn new() -> Self {
        let mut header = EVENT_TRACE_PROPERTIES::default();
        header.Wnode.BufferSize = size_of::<Self>() as u32;
        header.Wnode.Flags = WNODE_FLAG_TRACED_GUID;
        // Times in QPC ticks.
        header.Wnode.ClientContext = 1;
        header.LogFileMode = EVENT_TRACE_REAL_TIME_MODE;
        header.BufferSize = 64;
        header.FlushTimer = 1;
        header.LoggerNameOffset = std::mem::offset_of!(Self, name) as u32;
        Self {
            header,
            name: [0; 256],
        }
    }
}

/// Belongs to one engine: the control pipe has one owner. Not longer than `Properties::name`.
fn session_name(pipe: &str) -> String {
    let pipe = pipe.rsplit('\\').next().unwrap_or(pipe);
    let pipe: String = pipe.chars().take(100).collect();
    format!("Latch FPS ({pipe})")
}

pub struct EtwFrames {
    session: CONTROLTRACE_HANDLE,
    trace: PROCESSTRACE_HANDLE,
    shared: Arc<Shared>,
    streams: Streams,
    stats: FrameStats,
    lost: u32,
}

impl EtwFrames {
    /// Call it once this engine owns the control pipe: a session of its name can then only be left
    /// over from an engine that was ended, and is replaced. Windows keeps sessions until someone stops them.
    pub fn open() -> Result<Self, String> {
        Self::open_named(&session_name(&latch_shared::pipe_name()))
    }

    /// For an engine that opens none itself.
    pub fn stop_leftover() {
        stop_named(&HSTRING::from(session_name(&latch_shared::pipe_name())));
    }

    fn open_named(name: &str) -> Result<Self, String> {
        let mut name: Vec<u16> = name.encode_utf16().chain([0]).collect();
        let text = PCWSTR(name.as_ptr());
        let mut session = CONTROLTRACE_HANDLE::default();
        let start = |session: &mut CONTROLTRACE_HANDLE| unsafe {
            StartTraceW(session, text, &mut Properties::new().header)
        };
        let mut result = start(&mut session);
        if result == ERROR_ALREADY_EXISTS {
            stop_named(&HSTRING::from_wide(&name[..name.len() - 1]));
            result = start(&mut session);
        }
        if result == ERROR_ACCESS_DENIED {
            return Err("Windows does not let this user read event traces".into());
        }
        if result != ERROR_SUCCESS {
            return Err(format!(
                "event trace session: {}",
                result.to_hresult().message()
            ));
        }

        let mut frequency = 0;
        let _ = unsafe { QueryPerformanceFrequency(&mut frequency) };
        let shared = Arc::new(Shared {
            frequency: frequency.max(1),
            ..Default::default()
        });
        let mut log = EVENT_TRACE_LOGFILEW {
            LoggerName: PWSTR(name.as_mut_ptr()),
            // The reading thread keeps it alive for as long as there are callbacks.
            Context: Arc::as_ptr(&shared).cast_mut().cast(),
            ..Default::default()
        };
        log.Anonymous1.ProcessTraceMode = PROCESS_TRACE_MODE_REAL_TIME
            | PROCESS_TRACE_MODE_EVENT_RECORD
            | PROCESS_TRACE_MODE_RAW_TIMESTAMP;
        log.Anonymous2.EventRecordCallback = Some(on_event);
        let trace = unsafe { OpenTraceW(&mut log) };
        let opened = Self {
            session,
            trace,
            shared: shared.clone(),
            streams: Streams::default(),
            stats: FrameStats::default(),
            lost: 0,
        };
        if trace.Value == u64::MAX {
            return Err(format!(
                "reading event traces: {}",
                windows::core::Error::from_thread()
            ));
        }
        std::thread::Builder::new()
            .name("latch-monitor-etw".into())
            .spawn(move || {
                // Returns when the session ends.
                let _ = unsafe { ProcessTrace(&[trace], None, None) };
                drop(shared);
            })
            .map_err(|error| error.to_string())?;
        Ok(opened)
    }

    /// The game whose FPS is wanted; `None` ends all events. Cheap when nothing changes.
    pub fn watch(&mut self, pid: Option<u32>) {
        let before = {
            let mut pending = self.shared.lock();
            if pending.pid == pid {
                return;
            }
            pending.presents = Vec::new();
            std::mem::replace(&mut pending.pid, pid)
        };
        self.streams = Streams::default();
        self.stats.clear();
        if before.is_some() != pid.is_some() {
            for (provider, keyword, events) in PROVIDERS {
                self.enable(provider, keyword, events, pid.is_some());
            }
        }
    }

    fn enable(&self, provider: GUID, keyword: u64, events: &[u16], on: bool) {
        // EVENT_FILTER_EVENT_ID: FilterIn = TRUE, the count, the events.
        let mut filter = vec![1, events.len() as u16];
        filter.extend(events);
        let mut descriptor = EVENT_FILTER_DESCRIPTOR {
            Ptr: filter.as_ptr() as u64,
            Size: size_of_val(&filter[..]) as u32,
            Type: EVENT_FILTER_TYPE_EVENT_ID,
        };
        let parameters = ENABLE_TRACE_PARAMETERS {
            Version: ENABLE_TRACE_PARAMETERS_VERSION_2,
            EnableProperty: EVENT_ENABLE_PROPERTY_IGNORE_KEYWORD_0,
            EnableFilterDesc: &mut descriptor,
            FilterDescCount: 1,
            ..Default::default()
        };
        let code = if on {
            EVENT_CONTROL_CODE_ENABLE_PROVIDER
        } else {
            EVENT_CONTROL_CODE_DISABLE_PROVIDER
        };
        // A provider that is missing only means that its events never come.
        unsafe {
            let _ = EnableTraceEx2(
                self.session,
                &provider,
                code.0,
                INFORMATION_LEVEL,
                keyword,
                0,
                0,
                on.then_some(&raw const parameters),
            );
        }
    }

    /// Of the game that is watched, 0.2 to 0.4 s late. Call it as often as the monitor is drawn:
    /// it also asks Windows to deliver what it has for the next call.
    pub fn values(&mut self) -> Option<FrameValues> {
        let presents = {
            let mut pending = self.shared.lock();
            pending.pid?;
            std::mem::take(&mut pending.presents)
        };
        let newest = self.streams.feed(presents, &mut self.stats);
        let mut properties = Properties::new();
        unsafe {
            let _ = ControlTraceW(
                self.session,
                PCWSTR::null(),
                &mut properties.header,
                EVENT_TRACE_CONTROL_FLUSH,
            );
        }
        if properties.header.EventsLost != self.lost {
            self.lost = properties.header.EventsLost;
            self.stats.skip();
        }
        self.stats.values(up_to(qpc_100ns(), newest?))
    }
}

fn stop_named(name: &HSTRING) {
    unsafe {
        let _ = ControlTraceW(
            CONTROLTRACE_HANDLE::default(),
            PCWSTR(name.as_ptr()),
            &mut Properties::new().header,
            EVENT_TRACE_CONTROL_STOP,
        );
    }
}

impl Drop for EtwFrames {
    fn drop(&mut self) {
        unsafe {
            let _ = ControlTraceW(
                self.session,
                PCWSTR::null(),
                &mut Properties::new().header,
                EVENT_TRACE_CONTROL_STOP,
            );
            if self.trace.Value != u64::MAX {
                let _ = CloseTrace(self.trace);
            }
        }
    }
}

/// The time up to which the events are taken as complete.
fn up_to(now: i64, newest: i64) -> i64 {
    newest.max(now - LATE)
}

unsafe extern "system" fn on_event(record: *mut EVENT_RECORD) {
    let record = unsafe { &*record };
    let header = &record.EventHeader;
    let source = match (header.ProviderId, header.EventDescriptor.Id) {
        (DXGI, 42 | 55) => Source::Dxgi,
        (D3D9, 1) => Source::D3d9,
        (DXG_KERNEL, 184) => Source::Kernel,
        _ => return,
    };
    let shared = unsafe { &*record.UserContext.cast::<Shared>() };
    let mut pending = shared.lock();
    if pending.pid != Some(header.ProcessId) || pending.presents.len() >= MAX_PENDING {
        return;
    }
    let chain = if source == Source::Kernel {
        0
    } else {
        let data = if record.UserData.is_null() {
            &[]
        } else {
            unsafe {
                std::slice::from_raw_parts(
                    record.UserData.cast_const().cast::<u8>(),
                    record.UserDataLength.into(),
                )
            }
        };
        let wide = u32::from(header.Flags) & EVENT_HEADER_FLAG_32_BIT_HEADER == 0;
        let Some((chain, flags)) = chain_and_flags(data, wide) else {
            return;
        };
        if source == Source::Dxgi && flags & PRESENT_TEST != 0 {
            return;
        }
        chain
    };
    let ticks = i128::from(header.TimeStamp);
    pending.presents.push(Present {
        at: (ticks * i128::from(SECOND) / i128::from(shared.frequency)) as i64,
        source,
        chain,
    });
}

/// The first two fields of the DXGI and D3D9 events; `wide`: from a 64-bit game.
fn chain_and_flags(data: &[u8], wide: bool) -> Option<(u64, u32)> {
    let (chain, rest) = if wide {
        let (chain, rest) = data.split_first_chunk::<8>()?;
        (u64::from_le_bytes(*chain), rest)
    } else {
        let (chain, rest) = data.split_first_chunk::<4>()?;
        (u32::from_le_bytes(*chain).into(), rest)
    };
    Some((chain, u32::from_le_bytes(*rest.first_chunk::<4>()?)))
}

struct Stream {
    source: Source,
    chain: u64,
    recent: VecDeque<i64>,
}

/// Picks the one stream of Presents that is the game's picture; two are never added together.
#[derive(Default)]
struct Streams {
    all: Vec<Stream>,
    current: Option<(Source, u64)>,
    newest: Option<i64>,
}

impl Streams {
    /// Returns the time of the newest Present so far.
    fn feed(&mut self, mut presents: Vec<Present>, stats: &mut FrameStats) -> Option<i64> {
        presents.sort_unstable_by_key(|present| present.at);
        for Present { at, source, chain } in presents {
            if self.current == Some((source, chain)) {
                stats.add(at);
            }
            self.newest = self.newest.max(Some(at));
            match self
                .all
                .iter_mut()
                .find(|stream| (stream.source, stream.chain) == (source, chain))
            {
                Some(stream) => stream.recent.push_back(at),
                None => self.all.push(Stream {
                    source,
                    chain,
                    recent: [at].into(),
                }),
            }
        }
        let newest = self.newest?;
        for stream in &mut self.all {
            while stream.recent.front().is_some_and(|at| *at < newest - LATE) {
                stream.recent.pop_front();
            }
        }
        self.all.retain(|stream| !stream.recent.is_empty());
        // A better source with only a few Presents is something else, e.g. an overlay.
        let most = self.all.iter().map(|stream| stream.recent.len()).max()?;
        let best = self
            .all
            .iter()
            .filter(|stream| stream.recent.len() * 4 >= most)
            .max_by_key(|stream| (stream.source, stream.recent.len()))?;
        let keep = self.all.iter().any(|stream| {
            self.current == Some((stream.source, stream.chain))
                && stream.source == best.source
                && stream.recent.len() * 3 >= best.recent.len() * 2
        });
        if !keep {
            self.current = Some((best.source, best.chain));
            stats.clear();
            best.recent.iter().for_each(|at| stats.add(*at));
        }
        Some(newest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const START: i64 = 1_000 * SECOND;

    fn presents(source: Source, chain: u64, fps: i64, seconds: i64) -> Vec<Present> {
        (0..fps * seconds)
            .map(|n| Present {
                at: START + n * SECOND / fps,
                source,
                chain,
            })
            .collect()
    }

    fn fps(streams: &mut Streams, presents: Vec<Present>) -> f32 {
        let mut stats = FrameStats::default();
        let newest = streams.feed(presents, &mut stats).unwrap();
        stats.values(newest).unwrap().fps.round()
    }

    #[test]
    fn the_kernel_does_not_count_a_frame_again() {
        let mut events = presents(Source::Dxgi, 7, 100, 3);
        events.extend(presents(Source::Kernel, 0, 100, 3));
        assert_eq!(fps(&mut Streams::default(), events), 100.0);
        let events = presents(Source::Kernel, 0, 144, 3);
        assert_eq!(fps(&mut Streams::default(), events), 144.0);
    }

    #[test]
    fn a_second_swap_chain_is_not_added() {
        let mut events = presents(Source::Dxgi, 7, 100, 3);
        events.extend(presents(Source::Dxgi, 8, 30, 3));
        assert_eq!(fps(&mut Streams::default(), events), 100.0);
        // An overlay of a Vulkan game.
        let mut events = presents(Source::Kernel, 0, 120, 3);
        events.extend(presents(Source::Dxgi, 8, 2, 3));
        assert_eq!(fps(&mut Streams::default(), events), 120.0);
    }

    #[test]
    fn it_changes_to_the_stream_that_goes_on() {
        let mut streams = Streams::default();
        let mut stats = FrameStats::default();
        streams.feed(presents(Source::Dxgi, 7, 60, 2), &mut stats);
        assert_eq!(streams.current, Some((Source::Dxgi, 7)));
        // A new swap chain after a change of the resolution.
        let mut later = presents(Source::Dxgi, 9, 100, 3);
        later
            .iter_mut()
            .for_each(|present| present.at += 2 * SECOND);
        let newest = streams.feed(later, &mut stats).unwrap();
        assert_eq!(streams.current, Some((Source::Dxgi, 9)));
        assert_eq!(stats.values(newest).unwrap().fps.round(), 100.0);
        assert_eq!(streams.feed(Vec::new(), &mut stats), Some(newest));
    }

    #[test]
    fn late_events_are_not_a_stop() {
        assert_eq!(up_to(START, START - SECOND), START - SECOND);
        assert_eq!(up_to(START, START - 5 * SECOND), START - LATE);
    }

    #[test]
    fn event_data_of_both_widths() {
        let data = [1, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0];
        assert_eq!(chain_and_flags(&data, true), Some((0x2_0000_0001, 1)));
        assert_eq!(chain_and_flags(&data, false), Some((1, 2)));
        assert_eq!(chain_and_flags(&data[..10], true), None);
    }

    #[test]
    fn each_pipe_has_its_own_session() {
        let name = session_name(r"\\.\pipe\latch-test");
        assert_eq!(name, "Latch FPS (latch-test)");
        assert!(session_name(&"x".repeat(500)).len() < 200);
    }

    /// `LATCH_TEST_PID`: a process that presents. Needs the right to read event traces.
    #[test]
    #[ignore = "needs a game and the Windows group"]
    fn fps_of_a_process() {
        let pid = std::env::var("LATCH_TEST_PID").unwrap().parse().unwrap();
        let name = format!("Latch FPS test {}", std::process::id());
        // As an engine that crashed leaves it.
        std::mem::forget(EtwFrames::open_named(&name).unwrap());
        let mut frames = EtwFrames::open_named(&name).unwrap();
        frames.watch(Some(pid));
        for _ in 0..24 {
            std::thread::sleep(std::time::Duration::from_millis(250));
            let values = frames.values();
            println!(
                "{:?}, stream {:?}",
                values
                    .as_ref()
                    .map(|v| (v.fps, v.average_fps, v.longest_ms)),
                frames.streams.current
            );
        }
        assert!(frames.values().is_some_and(|values| values.fps > 0.0));
        frames.watch(None);
        assert_eq!(frames.values(), None);
    }
}
