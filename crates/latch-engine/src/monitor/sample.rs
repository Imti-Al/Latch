//! Load and memory of the PC and the game, once a second and only what the monitor shows.
//!
//! Everything runs on a thread of its own: the first use of PDH alone costs about 0.6 s of CPU.

use std::ffi::c_void;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use latch_shared::{MonitorDetail, MonitorView};
use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library};
use windows::Wdk::Graphics::Direct3D::*;
use windows::Win32::Foundation::{CloseHandle, HANDLE, LUID};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIFactory1,
};
use windows::Win32::System::Performance::*;
use windows::Win32::System::ProcessStatus::{
    GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX2,
};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{
    GetCurrentThread, OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
    SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
};
use windows::core::{HSTRING, PCWSTR};

use super::values::HardwareValues;

const INTERVAL: Duration = Duration::from_secs(1);
const NVIDIA: u32 = 0x10de;
/// From pdh.h; the bindings lack it.
const PDH_FMT_NOCAP100: u32 = 0x8000;

/// What is on screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wanted {
    /// The game; 0 = none.
    pub pid: u32,
    pub view: MonitorView,
    pub detail: MonitorDetail,
}

impl Wanted {
    fn anything(self) -> bool {
        self.view != MonitorView::Off && self.detail >= MonitorDetail::Usage
    }

    fn panel(self) -> bool {
        self.view == MonitorView::Panel
    }

    fn full(self) -> bool {
        self.detail >= MonitorDetail::Full
    }
}

#[derive(Default)]
struct State {
    wanted: Option<Wanted>,
    changed: bool,
    quit: bool,
    values: HardwareValues,
}

#[derive(Default)]
struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Shows `values`, unless something else is wanted by now.
    fn publish(&self, values: &HardwareValues) {
        let mut state = self.lock();
        if !state.changed {
            state.values = values.clone();
        }
    }
}

/// Never blocks its caller. The thread starts with the first value that is wanted.
#[derive(Default)]
pub struct Sampler {
    shared: Arc<Shared>,
    running: bool,
}

impl Sampler {
    /// Call it whenever the view, the detail or the game changes; `None` while nothing is drawn.
    pub fn set(&mut self, wanted: Option<Wanted>) {
        let wanted = wanted.filter(|wanted| wanted.anything());
        {
            let mut state = self.shared.lock();
            if state.wanted == wanted {
                return;
            }
            state.wanted = wanted;
            state.changed = true;
            state.values = HardwareValues::default();
        }
        if wanted.is_some() && !self.running {
            let shared = self.shared.clone();
            self.running = std::thread::Builder::new()
                .name("latch-monitor-values".into())
                .spawn(move || run(&shared))
                .is_ok();
        }
        self.shared.wake.notify_all();
    }

    pub fn values(&self) -> HardwareValues {
        self.shared.lock().values.clone()
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.shared.lock().quit = true;
        self.shared.wake.notify_all();
    }
}

fn run(shared: &Shared) {
    unsafe {
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }
    // Kept while the monitor is off: opening it is the expensive part.
    let mut processor = None;
    let mut sources: Option<Sources> = None;
    loop {
        let wanted = {
            let mut state = shared.lock();
            if state.wanted.is_some() && !state.changed && !state.quit {
                (state, _) = shared
                    .wake
                    .wait_timeout_while(state, INTERVAL, |state| !state.changed && !state.quit)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if state.wanted.is_none() && !state.quit {
                sources = None;
                if let Some(processor) = &mut processor {
                    Processor::pause(processor);
                }
                state = shared
                    .wake
                    .wait_while(state, |state| state.wanted.is_none() && !state.quit)
                    .unwrap_or_else(PoisonError::into_inner);
            }
            if state.quit {
                return;
            }
            state.changed = false;
            state.wanted
        };
        let Some(wanted) = wanted else { continue };
        let sources = sources.get_or_insert_with(Sources::new);
        let mut values = sources.sample(wanted);
        // Not held back by the slow first use of PDH.
        if processor.is_none() {
            shared.publish(&values);
        }
        let processor = processor.get_or_insert_with(Processor::new);
        (values.cpu_load, values.busiest_core) = processor.sample(wanted.panel());
        shared.publish(&values);
    }
}

/// All but the CPU load.
struct Sources {
    adapters: Vec<Adapter>,
    nvml: Option<Nvml>,
    /// NVML's handle of the adapter in use.
    device: Option<*mut c_void>,
    game: Option<Game>,
    /// Of `adapters`, as soon as it is known which one the game uses.
    adapter: Option<usize>,
}

impl Sources {
    fn new() -> Self {
        Self {
            adapters: adapters().unwrap_or_default(),
            nvml: Nvml::load(),
            device: None,
            game: None,
            adapter: None,
        }
    }

    fn sample(&mut self, wanted: Wanted) -> HardwareValues {
        if self.game.as_ref().map_or(0, |game| game.pid) != wanted.pid {
            self.game = (wanted.pid != 0).then(|| Game::open(wanted.pid));
            self.adapter = None;
        }
        self.choose_adapter();
        let mut values = HardwareValues::default();
        if let (Some(nvml), Some(device)) = (&self.nvml, self.device) {
            values.gpu_load = nvml.load_percent(device);
            if wanted.full() {
                values.gpu_celsius = nvml.celsius(device);
                (values.vram_used, values.vram_total) = nvml.memory(device).unzip();
                if wanted.panel() {
                    values.gpu_mhz = nvml.megahertz(device);
                    values.gpu_watts = nvml.watts(device);
                }
            }
        }
        if wanted.full() {
            (values.ram_used, values.ram_total) = memory().unzip();
            if let (true, Some(game)) = (wanted.panel(), &mut self.game) {
                values.ram_game = game.ram();
                let adapter = self.adapter.unwrap_or(0);
                values.vram_game = game.vram(self.adapters.get(adapter));
            }
        }
        values
    }

    /// The adapter on which the game has its memory; until it has some, the first NVIDIA card.
    fn choose_adapter(&mut self) {
        if self.adapter.is_some() {
            return;
        }
        let used: Vec<u64> = match (&self.game, self.adapters.len()) {
            (Some(game), 2..) => self
                .adapters
                .iter()
                .map(|adapter| adapter.used_by(game.process).unwrap_or(0))
                .collect(),
            _ => Vec::new(),
        };
        let vendors: Vec<u32> = self.adapters.iter().map(|a| a.vendor).collect();
        let (index, certain) = pick(&vendors, &used);
        self.adapter = certain.then_some(index);
        self.device = self
            .adapters
            .get(index)
            .filter(|adapter| adapter.vendor == NVIDIA)
            .and_then(|adapter| self.nvml.as_ref()?.device(adapter.address));
    }
}

/// Index of the adapter to show, and whether that is final. `used`: memory of the game on each.
fn pick(vendors: &[u32], used: &[u64]) -> (usize, bool) {
    if let Some((index, bytes)) = used.iter().enumerate().max_by_key(|(_, bytes)| **bytes)
        && *bytes > 0
    {
        return (index, true);
    }
    let first = vendors.iter().position(|vendor| *vendor == NVIDIA);
    (first.unwrap_or(0), vendors.len() < 2)
}

/// Used and total bytes.
fn memory() -> Option<(u64, u64)> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    unsafe { GlobalMemoryStatusEx(&mut status) }.ok()?;
    Some((
        status.ullTotalPhys - status.ullAvailPhys,
        status.ullTotalPhys,
    ))
}

struct Game {
    pid: u32,
    process: HANDLE,
    /// Only when D3DKMT gives nothing.
    counter: Option<Query>,
}

impl Game {
    fn open(pid: u32) -> Self {
        // D3DKMT wants the first right; a protected or elevated game grants only the second, or none.
        let process = unsafe {
            OpenProcess(PROCESS_QUERY_INFORMATION, false, pid)
                .or_else(|_| OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid))
        };
        Self {
            pid,
            process: process.unwrap_or_default(),
            counter: None,
        }
    }

    /// The private working set, as Task Manager shows it.
    fn ram(&self) -> Option<u64> {
        let mut counters = PROCESS_MEMORY_COUNTERS_EX2::default();
        let size = size_of::<PROCESS_MEMORY_COUNTERS_EX2>() as u32;
        if unsafe { GetProcessMemoryInfo(self.process, (&raw mut counters).cast(), size) }.is_ok() {
            return Some(counters.PrivateWorkingSetSize as u64);
        }
        // Before Windows 10 22H2.
        let mut counters = PROCESS_MEMORY_COUNTERS::default();
        let size = size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
        unsafe { GetProcessMemoryInfo(self.process, &mut counters, size) }.ok()?;
        Some(counters.WorkingSetSize as u64)
    }

    fn vram(&mut self, adapter: Option<&Adapter>) -> Option<u64> {
        if let Some(bytes) = adapter.and_then(|adapter| adapter.used_by(self.process)) {
            return Some(bytes);
        }
        let counter = self
            .counter
            .get_or_insert_with(|| Query::new(r"\GPU Process Memory(*)\Local Usage"));
        counter.collect();
        let prefix = format!("pid_{}_", self.pid);
        let mut bytes = None;
        counter.each(|name, value| {
            if name.starts_with(&prefix) {
                *bytes.get_or_insert(0) += value as u64;
            }
        });
        bytes
    }
}

impl Drop for Game {
    fn drop(&mut self) {
        if !self.process.is_invalid() {
            let _ = unsafe { CloseHandle(self.process) };
        }
    }
}

/// A graphics card as the Windows graphics kernel knows it.
struct Adapter {
    luid: LUID,
    vendor: u32,
    /// PCI bus and device.
    address: (u32, u32),
    /// Those of its own memory.
    segments: Vec<u32>,
}

fn adapters() -> Option<Vec<Adapter>> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.ok()?;
    let adapters = (0..).map_while(|index| unsafe { factory.EnumAdapters1(index) }.ok());
    Some(
        adapters
            .filter_map(|adapter| unsafe { adapter.GetDesc1() }.ok())
            .filter(|about| about.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 == 0)
            .filter_map(|about| Adapter::new(about.AdapterLuid, about.VendorId))
            .collect(),
    )
}

impl Adapter {
    /// `None` for one that is not a card: virtual displays appear as a copy of the card that draws
    /// for them, with the same name and values but no place on the PCI bus.
    fn new(luid: LUID, vendor: u32) -> Option<Self> {
        let address = pci_address(luid).filter(|address| address.0 != u32::MAX)?;
        let mut adapter = Self {
            luid,
            vendor,
            address,
            segments: Vec::new(),
        };
        let none = HANDLE::default();
        let count = adapter
            .statistics(D3DKMT_QUERYSTATISTICS_ADAPTER, 0, none)
            .map_or(0, |result| unsafe { result.AdapterInformation.NbSegments });
        adapter.segments = (0..count)
            .filter(|segment| {
                adapter
                    .statistics(D3DKMT_QUERYSTATISTICS_SEGMENT, *segment, none)
                    .is_some_and(|result| unsafe { result.SegmentInformation.Aperture == 0 })
            })
            .collect();
        Some(adapter)
    }

    fn statistics(
        &self,
        kind: D3DKMT_QUERYSTATISTICS_TYPE,
        id: u32,
        process: HANDLE,
    ) -> Option<D3DKMT_QUERYSTATISTICS_RESULT> {
        let mut query = D3DKMT_QUERYSTATISTICS {
            Type: kind,
            AdapterLuid: self.luid,
            hProcess: process,
            ..Default::default()
        };
        // Node and segment queries hold the number in the same place.
        query.Anonymous.QuerySegment.SegmentId = id;
        // The binding says `*const`, but the result is written into the same structure.
        let query = &raw mut query;
        unsafe {
            D3DKMTQueryStatistics(query)
                .is_ok()
                .then(|| (&raw const (*query).QueryResult).read_volatile())
        }
    }

    /// Bytes of this card's memory a process uses; `None` without the right to ask.
    fn used_by(&self, process: HANDLE) -> Option<u64> {
        // Without a process the call would answer for this one.
        if process.is_invalid() || self.segments.is_empty() {
            return None;
        }
        self.segments
            .iter()
            .map(|segment| {
                self.statistics(D3DKMT_QUERYSTATISTICS_PROCESS_SEGMENT, *segment, process)
                    .map(|result| unsafe { result.ProcessSegmentInformation.BytesCommitted })
            })
            .sum()
    }
}

/// Bus and device.
fn pci_address(luid: LUID) -> Option<(u32, u32)> {
    unsafe {
        let mut open = D3DKMT_OPENADAPTERFROMLUID {
            AdapterLuid: luid,
            ..Default::default()
        };
        D3DKMTOpenAdapterFromLuid(&mut open).ok().ok()?;
        let mut address = D3DKMT_ADAPTERADDRESS::default();
        let mut query = D3DKMT_QUERYADAPTERINFO {
            hAdapter: open.hAdapter,
            Type: KMTQAITYPE_ADAPTERADDRESS,
            pPrivateDriverData: (&raw mut address).cast(),
            PrivateDriverDataSize: size_of::<D3DKMT_ADAPTERADDRESS>() as u32,
        };
        let result = D3DKMTQueryAdapterInfo(&mut query);
        let _ = D3DKMTCloseAdapter(&D3DKMT_CLOSEADAPTER {
            hAdapter: open.hAdapter,
        });
        result
            .is_ok()
            .then_some((address.BusNumber, address.DeviceNumber))
    }
}

/// `nvmlMemory_v2_t`: unlike the first version, `used` is without what the driver reserves.
#[repr(C)]
#[derive(Default)]
struct NvmlMemory {
    version: u32,
    total: u64,
    reserved: u64,
    free: u64,
    used: u64,
}

/// `nvmlPciInfo_t`
#[repr(C)]
#[derive(Default)]
struct NvmlPci {
    legacy_id: [u8; 16],
    domain: u32,
    bus: u32,
    device: u32,
    device_id: u32,
    subsystem_id: u32,
    id: [u8; 32],
}

/// NVIDIA's management library, part of the driver.
struct Nvml(Library);

impl Nvml {
    fn load() -> Option<Self> {
        let library =
            unsafe { Library::load_with_flags("nvml.dll", LOAD_LIBRARY_SEARCH_SYSTEM32) }.ok()?;
        let init =
            unsafe { library.get::<unsafe extern "C" fn() -> i32>(b"nvmlInit_v2\0") }.ok()?;
        (unsafe { init() } == 0).then_some(Self(library))
    }

    fn get<T: Default>(&self, name: &[u8], device: *mut c_void, mut value: T) -> Option<T> {
        let function = unsafe {
            self.0
                .get::<unsafe extern "C" fn(*mut c_void, *mut T) -> i32>(name)
        }
        .ok()?;
        (unsafe { function(device, &mut value) } == 0).then_some(value)
    }

    /// For the functions that also take what to measure.
    fn get_kind(&self, name: &[u8], device: *mut c_void, kind: u32) -> Option<u32> {
        let function = unsafe {
            self.0
                .get::<unsafe extern "C" fn(*mut c_void, u32, *mut u32) -> i32>(name)
        }
        .ok()?;
        let mut value = 0;
        (unsafe { function(device, kind, &mut value) } == 0).then_some(value)
    }

    fn device(&self, address: (u32, u32)) -> Option<*mut c_void> {
        let by_index = unsafe {
            self.0
                .get::<unsafe extern "C" fn(u32, *mut *mut c_void) -> i32>(
                    b"nvmlDeviceGetHandleByIndex_v2\0",
                )
        }
        .ok()?;
        let count: unsafe extern "C" fn(*mut u32) -> i32 =
            *unsafe { self.0.get(b"nvmlDeviceGetCount_v2\0") }.ok()?;
        let mut devices = 0;
        unsafe { count(&mut devices) };
        (0..devices)
            .filter_map(|index| {
                let mut device = std::ptr::null_mut();
                (unsafe { by_index(index, &mut device) } == 0).then_some(device)
            })
            .find(|device| {
                self.get(b"nvmlDeviceGetPciInfo_v3\0", *device, NvmlPci::default())
                    .is_some_and(|pci| (pci.bus, pci.device) == address)
            })
    }

    fn load_percent(&self, device: *mut c_void) -> Option<f32> {
        // Card, memory controller.
        self.get(b"nvmlDeviceGetUtilizationRates\0", device, [0u32; 2])
            .map(|[card, _]| card as f32)
    }

    fn celsius(&self, device: *mut c_void) -> Option<u32> {
        self.get_kind(b"nvmlDeviceGetTemperature\0", device, 0)
    }

    fn megahertz(&self, device: *mut c_void) -> Option<u32> {
        self.get_kind(b"nvmlDeviceGetClockInfo\0", device, 0)
    }

    fn watts(&self, device: *mut c_void) -> Option<f32> {
        self.get(b"nvmlDeviceGetPowerUsage\0", device, 0u32)
            .map(|milliwatts| milliwatts as f32 / 1000.0)
    }

    /// Used and total bytes.
    fn memory(&self, device: *mut c_void) -> Option<(u64, u64)> {
        let version = size_of::<NvmlMemory>() as u32 | 2 << 24;
        let empty = NvmlMemory {
            version,
            ..Default::default()
        };
        if let Some(memory) = self.get(b"nvmlDeviceGetMemoryInfo_v2\0", device, empty) {
            return Some((memory.used, memory.total));
        }
        // Total, free, used.
        self.get(b"nvmlDeviceGetMemoryInfo\0", device, [0u64; 3])
            .map(|[total, _, used]| (used, total))
    }
}

impl Drop for Nvml {
    fn drop(&mut self) {
        if let Ok(shutdown) = unsafe {
            self.0
                .get::<unsafe extern "C" fn() -> i32>(b"nvmlShutdown\0")
        } {
            unsafe { shutdown() };
        }
    }
}

/// A PDH query with one counter over all its instances.
struct Query {
    query: PDH_HQUERY,
    counter: PDH_HCOUNTER,
    /// `u64` for the alignment of the items.
    buffer: Vec<u64>,
}

impl Query {
    /// Without the counter (damaged or switched off in Windows) it just never has values.
    fn new(path: &str) -> Self {
        let mut query = PDH_HQUERY::default();
        let mut counter = PDH_HCOUNTER::default();
        unsafe {
            if PdhOpenQueryW(PCWSTR::null(), 0, &mut query) == 0 {
                PdhAddEnglishCounterW(query, &HSTRING::from(path), 0, &mut counter);
            }
        }
        Self {
            query,
            counter,
            buffer: Vec::new(),
        }
    }

    fn collect(&mut self) -> bool {
        !self.counter.is_invalid() && unsafe { PdhCollectQueryData(self.query) } == 0
    }

    fn each(&mut self, mut visit: impl FnMut(&str, f64)) {
        if self.counter.is_invalid() {
            return;
        }
        // Above 100 % is what "Processor Utility" says at a boost clock; the caller limits it.
        let format = PDH_FMT(PDH_FMT_DOUBLE.0 | PDH_FMT_NOCAP100);
        let mut count = 0;
        // The second round when the buffer was too small.
        for _ in 0..2 {
            let mut size = (self.buffer.len() * 8) as u32;
            let items = (size > 0).then(|| self.buffer.as_mut_ptr().cast());
            let result = unsafe {
                PdhGetFormattedCounterArrayW(self.counter, format, &mut size, &mut count, items)
            };
            match result {
                0 if items.is_some() => break,
                PDH_MORE_DATA => {
                    count = 0;
                    self.buffer.resize(size as usize / 8 + 64, 0);
                }
                _ => return,
            }
        }
        let items = unsafe {
            std::slice::from_raw_parts(
                self.buffer.as_ptr().cast::<PDH_FMT_COUNTERVALUE_ITEM_W>(),
                count as usize,
            )
        };
        for item in items {
            let valid = [PDH_CSTATUS_VALID_DATA, PDH_CSTATUS_NEW_DATA];
            if valid.contains(&item.FmtValue.CStatus)
                && let Ok(name) = unsafe { item.szName.to_string() }
            {
                visit(&name, unsafe { item.FmtValue.Anonymous.doubleValue });
            }
        }
    }
}

impl Drop for Query {
    fn drop(&mut self) {
        if !self.query.is_invalid() {
            unsafe { PdhCloseQuery(self.query) };
        }
    }
}

/// CPU load as Task Manager shows it. Each value covers the time since the one before.
struct Processor {
    query: Query,
    last: Option<Instant>,
    load: Option<f32>,
    core: Option<f32>,
}

impl Processor {
    fn new() -> Self {
        Self {
            query: Query::new(r"\Processor Information(*)\% Processor Utility"),
            last: None,
            load: None,
            core: None,
        }
    }

    /// The next value must not cover the time in between.
    fn pause(&mut self) {
        (self.last, self.load, self.core) = (None, None, None);
    }

    /// All together, and the busiest core if `cores`.
    fn sample(&mut self, cores: bool) -> (Option<f32>, Option<f32>) {
        // Right after a change of the view the time would be too short for a steady value.
        if self.last.is_none_or(|last| last.elapsed() >= INTERVAL / 2) {
            let first = self.last.is_none();
            (self.load, self.core) = (None, None);
            if self.query.collect() {
                self.last = Some(Instant::now());
                if !first {
                    let (load, core) = (&mut self.load, &mut self.core);
                    self.query.each(|name, value| {
                        let value = (value as f32).clamp(0.0, 100.0);
                        if name == "_Total" {
                            *load = Some(value);
                        } else if !name.ends_with("_Total") {
                            *core = Some(core.map_or(value, |core: f32| core.max(value)));
                        }
                    });
                }
            }
        }
        (self.load, self.core.filter(|_| cores))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wanted(view: MonitorView, detail: MonitorDetail) -> Wanted {
        Wanted {
            pid: std::process::id(),
            view,
            detail,
        }
    }

    #[test]
    fn only_shown_values_are_wanted() {
        assert!(!wanted(MonitorView::Off, MonitorDetail::Full).anything());
        assert!(!wanted(MonitorView::Panel, MonitorDetail::FpsDetails).anything());
        assert!(wanted(MonitorView::Bar, MonitorDetail::Usage).anything());
        let mut sampler = Sampler::default();
        sampler.set(Some(wanted(MonitorView::Panel, MonitorDetail::Fps)));
        assert!(!sampler.running);
    }

    #[test]
    fn the_adapter_is_the_one_the_game_uses() {
        const INTEL: u32 = 0x8086;
        assert_eq!(pick(&[NVIDIA], &[]), (0, true));
        assert_eq!(pick(&[INTEL], &[]), (0, true));
        assert_eq!(pick(&[], &[]), (0, true));
        assert_eq!(pick(&[INTEL, NVIDIA], &[0, 0]), (1, false));
        assert_eq!(pick(&[NVIDIA, NVIDIA], &[5, 900]), (1, true));
        assert_eq!(pick(&[INTEL, NVIDIA], &[900, 0]), (0, true));
    }

    /// Needs no NVIDIA card: without one its values are simply missing.
    #[test]
    fn values_belong_to_their_level() {
        let mut sources = Sources::new();
        let usage = sources.sample(wanted(MonitorView::Panel, MonitorDetail::Usage));
        let only_load = HardwareValues {
            gpu_load: usage.gpu_load,
            ..Default::default()
        };
        assert_eq!(usage, only_load);
        let bar = sources.sample(wanted(MonitorView::Bar, MonitorDetail::Full));
        assert!(bar.ram_used.unwrap() < bar.ram_total.unwrap());
        assert_eq!((bar.ram_game, bar.vram_game), (None, None));
        assert_eq!((bar.gpu_mhz, bar.gpu_watts), (None, None));
        let panel = sources.sample(wanted(MonitorView::Panel, MonitorDetail::Full));
        assert!(panel.ram_game.unwrap() > 100_000);
        assert_eq!(panel.gpu_celsius.is_some(), usage.gpu_load.is_some());
    }

    #[test]
    fn the_thread_follows_what_is_wanted() {
        let mut sampler = Sampler::default();
        sampler.set(Some(wanted(MonitorView::Panel, MonitorDetail::Full)));
        let start = Instant::now();
        while sampler.values().busiest_core.is_none() {
            assert!(start.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(50));
        }
        let values = sampler.values();
        assert!(values.cpu_load <= values.busiest_core && values.ram_game.is_some());
        sampler.set(None);
        assert_eq!(sampler.values(), HardwareValues::default());
        std::thread::sleep(INTERVAL + INTERVAL / 2);
        assert_eq!(sampler.values(), HardwareValues::default());
        sampler.set(Some(wanted(MonitorView::Bar, MonitorDetail::Full)));
        while sampler.values().ram_used.is_none() {
            assert!(start.elapsed() < Duration::from_secs(60));
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(sampler.values().ram_game, None);
    }

    struct Cycles;

    impl Cycles {
        fn thread() -> u64 {
            #[link(name = "kernel32")]
            unsafe extern "system" {
                fn QueryThreadCycleTime(thread: HANDLE, cycles: *mut u64) -> i32;
            }
            let mut cycles = 0;
            unsafe { QueryThreadCycleTime(GetCurrentThread(), &mut cycles) };
            cycles
        }

        fn per_ms() -> f64 {
            let (start, cycles) = (Instant::now(), Self::thread());
            while start.elapsed() < Duration::from_millis(200) {}
            (Self::thread() - cycles) as f64 / start.elapsed().as_secs_f64() / 1000.0
        }
    }

    /// `LATCH_TEST_PID`: a process to show the memory of. Run it with `--release --nocapture`.
    #[test]
    #[ignore = "measures"]
    fn cost_of_a_second() {
        let pid = std::env::var("LATCH_TEST_PID").map_or(0, |pid| pid.parse().unwrap());
        let per_ms = Cycles::per_ms();
        let cost = |start: u64| (Cycles::thread() - start) as f64 / per_ms;
        let start = Cycles::thread();
        let mut sources = Sources::new();
        println!("cards and NVML: {:.1} ms", cost(start));
        for (index, name) in ["first PDH use", "again"].into_iter().enumerate() {
            let start = Cycles::thread();
            let mut processor = Processor::new();
            processor.sample(true);
            println!("{name}: {:.1} ms", cost(start));
            if index == 0 {
                continue;
            }
            for (view, detail) in [
                (MonitorView::Bar, MonitorDetail::Usage),
                (MonitorView::Panel, MonitorDetail::Full),
            ] {
                let wanted = Wanted { pid, view, detail };
                sources.sample(wanted);
                let mut times = Vec::new();
                let mut values = HardwareValues::default();
                for _ in 0..15 {
                    std::thread::sleep(INTERVAL);
                    let start = Cycles::thread();
                    values = sources.sample(wanted);
                    (values.cpu_load, values.busiest_core) = processor.sample(wanted.panel());
                    times.push(cost(start));
                }
                times.sort_by(f64::total_cmp);
                println!(
                    "{view:?} {detail:?}: median {:.3} ms, longest {:.3} ms; {values:?}",
                    times[7], times[14]
                );
            }
        }
        if pid != 0 {
            let game = Game::open(pid);
            println!("no rights: {}", game.process.is_invalid());
            for path in ["Dedicated Usage", "Local Usage"] {
                let mut query = Query::new(&format!(r"\GPU Process Memory(*)\{path}"));
                query.collect();
                let mut sum = 0.0;
                query.each(|name, value| {
                    if name.starts_with(&format!("pid_{pid}_")) {
                        sum += value;
                    }
                });
                println!("PDH {path}: {:.1} MB", sum / 1048576.0);
            }
            for adapter in &sources.adapters {
                println!(
                    "{:x} at {:?}: {:?}",
                    adapter.vendor,
                    adapter.address,
                    adapter.used_by(game.process)
                );
            }
        }
    }
}
