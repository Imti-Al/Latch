//! Present times and what else the monitor wants to know from inside a hooked game, in shared
//! memory (`Local\LatchFrames-{pid}`) of its own, so `SharedControl` stays as it is.
//!
//! Written only while a reader has set `wanted`. One writer at a time: the thread that presents.
//!
//! A process may present several swapchains (tool windows, launchers, a driver that shows OpenGL
//! through DXGI). Only the main one counts, and only it gets the monitor's picture: the largest;
//! among equals the one that came first. It loses its place at once to a new one of the same window,
//! to one of the same size that presents three times without it (the game made a new swapchain), to
//! any other after a second of silence.

use std::ffi::c_void;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, AtomicPtr, AtomicU32, AtomicU64, Ordering};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_INVALID_PARAMETER, HANDLE, HMODULE, INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW,
};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MapViewOfFile, PAGE_READWRITE,
};
use windows::Win32::System::Threading::{
    CreateEventW, INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, SetEvent, WaitForSingleObject,
};
use windows::core::{HSTRING, PCWSTR};

use crate::d3d11_hook::RETRY_100NS;

pub const FRAMES_VERSION: u32 = 1;
pub const FRAME_SAMPLES: usize = 4096;
pub const API_D3D11: u32 = 1;
pub const API_D3D12: u32 = 2;
pub const API_OPENGL: u32 = 3;
pub const API_VULKAN: u32 = 4;

pub const WANTED_FRAMES: u32 = 1;
/// Frames, and what the game asks DLSS for.
pub const WANTED_DLSS: u32 = 2;

pub fn frames_name(pid: u32) -> String {
    format!(r"Local\LatchFrames-{pid}")
}

#[repr(C)]
pub struct FrameRing {
    pub version: u32,
    /// Set by the monitor's process (`WANTED_FRAMES`, `WANTED_DLSS`), after `reader`; it clears it when it no
    /// longer reads.
    pub wanted: AtomicU32,
    /// The reader, so that the hook can stop when it ended without clearing `wanted`.
    pub reader: AtomicU32,
    /// `API_*`; 0 = something else that presents through DXGI.
    pub api: AtomicU32,
    /// Back buffer size.
    pub width: AtomicU32,
    pub height: AtomicU32,
    /// Presents written so far; entry `n % FRAME_SAMPLES` is valid once `head > n`.
    pub head: AtomicU64,
    /// QPC in 100 ns at the start of each Present, `qpc_100ns()`.
    pub presents: [AtomicI64; FRAME_SAMPLES],
    pub dlss: DlssBlock,
}

/// What the game last asked DLSS for. All zero until something was seen.
#[repr(C)]
pub struct DlssBlock {
    /// QPC (100 ns) of the last evaluation: super resolution or DLAA, ray reconstruction, frame generation.
    pub super_resolution: AtomicI64,
    pub ray_reconstruction: AtomicI64,
    pub frame_generation: AtomicI64,
    pub render_width: AtomicU32,
    pub render_height: AtomicU32,
    pub output_width: AtomicU32,
    pub output_height: AtomicU32,
    /// `NVSDK_NGX_PerfQuality_Value` + 1; 0 = unknown.
    pub quality: AtomicU32,
    /// Render preset hint; 0 = default or unknown, 1 = A.
    pub preset: AtomicU32,
    /// Generated frames for each rendered one.
    pub generated: AtomicU32,
    /// Rendered frames seen so far.
    pub rendered: AtomicU64,
}

/// What presents: API and size.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Presenter {
    pub api: u32,
    pub width: u32,
    pub height: u32,
}

impl Presenter {
    fn area(self) -> u64 {
        u64::from(self.width) * u64::from(self.height)
    }
}

/// A swapchain: what it presents and the window it does that in, 0 = not known.
pub struct Described {
    pub presenter: Presenter,
    pub window: u64,
}

impl From<Presenter> for Described {
    fn from(presenter: Presenter) -> Self {
        Self {
            presenter,
            window: 0,
        }
    }
}

static RING: AtomicPtr<FrameRing> = AtomicPtr::new(std::ptr::null_mut());
/// Wakes the thread that serves the readers.
static NEW_READER: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
/// The reader that is served, 0 = none.
static WATCHED: AtomicU32 = AtomicU32::new(0);
static MAIN: MainSwapchain = MainSwapchain::new();

/// Creates the ring; never on a thread that presents. It lives as long as the process.
pub fn create_frame_ring() {
    static CREATING: Mutex<()> = Mutex::new(());
    let _one = CREATING.lock();
    if !RING.load(Ordering::Acquire).is_null() {
        return;
    }
    let size = size_of::<FrameRing>();
    unsafe {
        let name = HSTRING::from(frames_name(std::process::id()));
        let Ok(mapping) = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            None,
            PAGE_READWRITE,
            0,
            size as u32,
            &name,
        ) else {
            return;
        };
        let ring = MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, size)
            .Value
            .cast::<FrameRing>();
        if ring.is_null() {
            let _ = CloseHandle(mapping);
            return;
        }
        (*ring).version = FRAMES_VERSION;
        // First: a reader that a present sees before the watcher is there would never be served.
        start_watcher(&*ring);
        RING.store(ring, Ordering::Release);
    }
}

/// The ring while somebody reads it.
pub fn wanted_ring() -> Option<&'static FrameRing> {
    let ring = unsafe { RING.load(Ordering::Acquire).as_ref() }?;
    (ring.wanted.load(Ordering::Relaxed) != 0).then_some(ring)
}

/// At the start of every present, on the thread that presents. `key` names the swapchain, `describe`
/// is asked about once a second. Returns whether it is the main one; false while nobody needs to know.
pub fn frame_presented<D: Into<Described>>(key: u64, now: i64, describe: impl Fn() -> D) -> bool {
    let ring = wanted_ring();
    if ring.is_none() && !crate::monitor::active() {
        return false;
    }
    if let Some(ring) = ring {
        let reader = ring.reader.load(Ordering::Relaxed);
        if WATCHED.load(Ordering::Relaxed) != reader
            && WATCHED.swap(reader, Ordering::Relaxed) != reader
        {
            let event = NEW_READER.load(Ordering::Acquire);
            if !event.is_null() {
                let _ = unsafe { SetEvent(HANDLE(event)) };
            }
            // A new reader gets the size with its first frame.
            MAIN.described.store(0, Ordering::Relaxed);
        }
    }
    let (main, described) = MAIN.presented(key, now, describe);
    if let Some(ring) = ring.filter(|_| main) {
        if let Some(presenter) = described {
            ring.api.store(presenter.api, Ordering::Relaxed);
            ring.width.store(presenter.width, Ordering::Relaxed);
            ring.height.store(presenter.height, Ordering::Relaxed);
        }
        let head = ring.head.load(Ordering::Relaxed);
        ring.presents[head as usize % FRAME_SAMPLES].store(now, Ordering::Relaxed);
        ring.head.store(head + 1, Ordering::Release);
    }
    main
}

/// The game has replaced or destroyed this swapchain: the next one that presents, also a smaller one,
/// need not wait until it counts as idle. For APIs that tell.
pub fn swapchain_gone(key: u64) {
    MAIN.gone(key);
}

struct MainSwapchain {
    key: AtomicU64,
    area: AtomicU64,
    window: AtomicU64,
    last: AtomicI64,
    described: AtomicI64,
    rival: Mutex<Rival>,
}

/// The last swapchain that was not the main one.
struct Rival {
    key: u64,
    area: u64,
    measured: i64,
    /// Its presents since the main one's present at `main_last`.
    alone: u32,
    main_last: i64,
    /// The main one before this one, and when it last presented. While it goes on presenting it is
    /// not new, or two in one window would replace each other with every present; after a second of
    /// silence its address may be that of a new one.
    former: u64,
    former_last: i64,
}

const NO_RIVAL: Rival = Rival {
    key: 0,
    area: 0,
    measured: 0,
    alone: 0,
    main_last: 0,
    former: 0,
    former_last: 0,
};
/// Presents after which a new swapchain of the same size replaces the main one.
const REPLACED: u32 = 3;

impl MainSwapchain {
    const fn new() -> Self {
        Self {
            key: AtomicU64::new(0),
            area: AtomicU64::new(0),
            window: AtomicU64::new(0),
            last: AtomicI64::new(0),
            described: AtomicI64::new(0),
            rival: Mutex::new(NO_RIVAL),
        }
    }

    fn gone(&self, key: u64) {
        if self.key.load(Ordering::Relaxed) == key {
            self.last.store(0, Ordering::Relaxed);
            // A new one may get the same handle.
            self.described.store(0, Ordering::Relaxed);
        }
    }

    /// Whether `key` is the main swapchain now, and its description if it was asked for.
    fn presented<D: Into<Described>>(
        &self,
        key: u64,
        now: i64,
        describe: impl Fn() -> D,
    ) -> (bool, Option<Presenter>) {
        let describe = || -> Described { describe().into() };
        let old = |time: i64| now - time >= RETRY_100NS;
        let mut described = None;
        if self.key.load(Ordering::Relaxed) == key {
            if old(self.described.load(Ordering::Relaxed)) {
                described = Some(describe());
            }
        } else {
            // Only swapchains that are not the main one meet here: never wait.
            let Ok(mut rival) = self.rival.try_lock() else {
                return (false, None);
            };
            let main_last = self.last.load(Ordering::Relaxed);
            let main_area = self.area.load(Ordering::Relaxed);
            let former = rival.former == key && !old(rival.former_last);
            if former {
                rival.former_last = now;
            }
            let mut same_window = false;
            if rival.key != key || old(rival.measured) {
                let found = describe();
                same_window = rival.key != key
                    && !former
                    && found.window != 0
                    && found.window == self.window.load(Ordering::Relaxed);
                *rival = Rival {
                    key,
                    area: found.presenter.area(),
                    measured: now,
                    ..*rival
                };
                described = Some(found);
            }
            if rival.main_last != main_last {
                (rival.main_last, rival.alone) = (main_last, 0);
            }
            rival.alone += 1;
            let replaces = same_window || rival.area == main_area && rival.alone >= REPLACED;
            if !old(main_last) && rival.area <= main_area && !replaces {
                return (false, None);
            }
            *rival = Rival {
                former: self.key.load(Ordering::Relaxed),
                former_last: main_last,
                ..NO_RIVAL
            };
            described = described.or_else(|| Some(describe()));
            self.key.store(key, Ordering::Relaxed);
        }
        self.last.store(now, Ordering::Relaxed);
        if let Some(described) = &described {
            let area = described.presenter.area();
            self.area.store(area, Ordering::Relaxed);
            self.window.store(described.window, Ordering::Relaxed);
            self.described.store(now, Ordering::Relaxed);
        }
        (true, described.map(|described| described.presenter))
    }
}

/// Keeps this DLL loaded, for a thread of its own: the Vulkan loader may unload the layer's, also
/// from under a running thread. Never on a thread that presents: it can wait for the loader lock.
pub fn pin_module() -> bool {
    let mut module = HMODULE::default();
    unsafe {
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_PIN,
            PCWSTR(pin_module as *const () as *const u16),
            &mut module,
        )
    }
    .is_ok()
}

/// Starts the thread that serves the readers, one after the other. Without it frame times still
/// arrive.
unsafe fn start_watcher(ring: &'static FrameRing) {
    let Ok(event) = (unsafe { CreateEventW(None, false, false, None) }) else {
        return;
    };
    let raw = event.0 as usize;
    let started = pin_module()
        && std::thread::Builder::new()
            .name("latch-frames".into())
            .spawn(move || unsafe {
                while WaitForSingleObject(HANDLE(raw as *mut c_void), INFINITE) == WAIT_OBJECT_0 {
                    serve(ring, WATCHED.load(Ordering::Relaxed));
                }
            })
            .is_ok();
    if started {
        NEW_READER.store(event.0, Ordering::Release);
    } else {
        let _ = unsafe { CloseHandle(event) };
    }
}

/// Once a second while the reader wants something: looks for DLSS and for the reader's end.
unsafe fn serve(ring: &'static FrameRing, pid: u32) {
    let process = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) };
    // Any other error: it runs, but its end cannot be seen.
    let mut ended = process
        .as_ref()
        .is_err_and(|error| error.code() == ERROR_INVALID_PARAMETER.to_hresult());
    while !ended
        && ring.wanted.load(Ordering::Relaxed) != 0
        && WATCHED.load(Ordering::Relaxed) == pid
    {
        crate::dlss_poll(ring);
        match &process {
            Ok(process) => ended = unsafe { WaitForSingleObject(*process, 1000) } == WAIT_OBJECT_0,
            Err(_) => std::thread::sleep(std::time::Duration::from_secs(1)),
        }
    }
    if ended && ring.reader.load(Ordering::Relaxed) == pid {
        ring.wanted.store(0, Ordering::Relaxed);
    }
    // The next present that is wanted wakes this thread again.
    let _ = WATCHED.compare_exchange(pid, 0, Ordering::Relaxed, Ordering::Relaxed);
    if let Ok(process) = process {
        let _ = unsafe { CloseHandle(process) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn size(width: u32, height: u32) -> impl Fn() -> Presenter {
        move || Presenter {
            api: API_D3D11,
            width,
            height,
        }
    }

    #[test]
    fn largest_swapchain_counts() {
        let main = MainSwapchain::new();
        let start = 5 * RETRY_100NS;
        let (small, large) = (size(640, 360), size(1920, 1080));
        assert_eq!(main.presented(1, start, &small), (true, Some(small())));
        // The size is only asked for once a second.
        assert_eq!(main.presented(1, start + 1, &large), (true, None));
        assert!(!main.presented(2, start + 2, &small).0);
        // A rival that has grown is seen a second later.
        assert!(!main.presented(2, start + 3, &large).0);
        main.presented(1, start + RETRY_100NS, &small);
        assert!(main.presented(2, start + RETRY_100NS + 2, &large).0);
        assert!(!main.presented(1, start + RETRY_100NS + 3, &small).0);
    }

    #[test]
    fn recreated_swapchain_takes_over_soon() {
        let main = MainSwapchain::new();
        let start = 5 * RETRY_100NS;
        assert!(main.presented(1, start, size(640, 360)).0);
        for present in 1..REPLACED {
            let now = start + i64::from(present);
            assert!(!main.presented(2, now, size(640, 360)).0);
        }
        // Two windows of one size that take turns: the first stays.
        assert!(main.presented(1, start + 10, size(640, 360)).0);
        assert!(!main.presented(2, start + 11, size(640, 360)).0);
        assert!(!main.presented(2, start + 12, size(640, 360)).0);
        assert!(main.presented(2, start + 13, size(640, 360)).0);
    }

    #[test]
    fn destroyed_swapchain_loses_its_place_at_once() {
        let main = MainSwapchain::new();
        let start = 5 * RETRY_100NS;
        assert!(main.presented(1, start, size(1920, 1080)).0);
        main.gone(2);
        assert!(!main.presented(2, start + 1, size(640, 360)).0);
        main.gone(1);
        assert!(main.presented(2, start + 2, size(640, 360)).0);
        main.gone(2);
        let small = size(320, 180);
        assert_eq!(main.presented(2, start + 3, &small), (true, Some(small())));
    }

    #[test]
    fn new_swapchain_of_the_window_takes_over_at_once() {
        let main = MainSwapchain::new();
        let start = 5 * RETRY_100NS;
        let in_window = |window: u64, width: u32| {
            move || Described {
                presenter: size(width, 360)(),
                window,
            }
        };
        assert!(main.presented(1, start, in_window(7, 1920)).0);
        assert!(!main.presented(2, start + 1, in_window(8, 640)).0);
        assert!(main.presented(3, start + 2, in_window(7, 640)).0);
        // Both go on in the window: the larger one stays.
        assert!(main.presented(1, start + 3, in_window(7, 1920)).0);
        for present in 4..10 {
            let (key, width) = [(1, 1920), (3, 640)][present as usize % 2];
            let (counts, _) = main.presented(key, start + present, in_window(7, width));
            assert_eq!(counts, key == 1);
        }
        // Without a window nothing is known to be replaced.
        let main = MainSwapchain::new();
        assert!(main.presented(1, start, in_window(0, 1920)).0);
        assert!(!main.presented(2, start + 1, in_window(0, 640)).0);
    }

    #[test]
    fn address_of_a_replaced_swapchain_can_be_that_of_a_new_one() {
        let main = MainSwapchain::new();
        let start = 5 * RETRY_100NS;
        let in_window = |width: u32| {
            move || Described {
                presenter: size(width, 360)(),
                window: 7,
            }
        };
        assert!(main.presented(1, start, in_window(1920)).0);
        assert!(main.presented(2, start + 1, in_window(1280)).0);
        // Still the old one.
        assert!(!main.presented(1, start + 2, in_window(640)).0);
        let later = start + 3 * RETRY_100NS;
        assert!(main.presented(2, later, in_window(1280)).0);
        main.presented(3, later + 1, || Described {
            presenter: size(320, 180)(),
            window: 8,
        });
        assert!(main.presented(1, later + 2, in_window(640)).0);
    }

    #[test]
    fn idle_swapchain_loses_its_place() {
        let main = MainSwapchain::new();
        let start = 5 * RETRY_100NS;
        assert!(main.presented(1, start, size(1920, 1080)).0);
        assert!(!main.presented(2, start + 1, size(640, 360)).0);
        assert!(main.presented(2, start + RETRY_100NS, size(640, 360)).0);
    }
}
