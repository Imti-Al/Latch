//! Engine side of the injected hook (DXGI D3D11/D3D12, OpenGL): DLL injection and the two-slot consumer.
//!
//! Consumer rules (agreed protocol): drain every Ready slot in the snapshot, copy only the
//! newest into an engine-owned texture, acquire/release older slots without copying, flush after
//! every release, and only treat `WAIT_OBJECT_0` as ownership. Waits are bounded so a missing
//! frame notification never stalls retry.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use latch_hook::{
    ABI_VERSION, FREE, GPU_SAMPLES, GpuSample, PERF_SAMPLES, PerfSample, READY, SharedControl,
    SlotState, WAIT_ABANDONED_CODE, WAIT_TIMEOUT_CODE, control_name, event_name,
    vulkan_request_name,
};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::DXGI_RESOURCE_PRIORITY_MAXIMUM;
use windows::Win32::System::Diagnostics::Debug::WriteProcessMemory;
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress};
use windows::Win32::System::Memory::{
    FILE_MAP_ALL_ACCESS, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, MEMORY_MAPPED_VIEW_ADDRESS,
    MapViewOfFile, OpenFileMappingW, PAGE_READWRITE, UnmapViewOfFile, VirtualAllocEx,
    VirtualFreeEx,
};
use windows::Win32::System::Threading::{
    CreateEventW, CreateRemoteThread, GetExitCodeThread, IsWow64Process, OpenEventW, OpenProcess,
    PROCESS_ACCESS_RIGHTS, PROCESS_CREATE_THREAD, PROCESS_DUP_HANDLE,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_WRITE,
    SYNCHRONIZATION_ACCESS_RIGHTS, WaitForSingleObject,
};
use windows::core::{HSTRING, s, w};

use crate::capture_ring::{ConsumeOutcome, TwoSlotTracker};
use crate::gpu::{ConsumerSharedTexture, open_shared_texture};

const SYNCHRONIZE: u32 = 0x0010_0000;

/// Loads `dll` into `pid` with CreateRemoteThread(LoadLibraryW), the same technique OBS uses.
/// Protected processes and anti-cheat that block this fail here; callers fall back to WGC.
pub fn inject(pid: u32, dll: &Path) -> Result<(), String> {
    let dll = std::fs::canonicalize(dll).map_err(|error| format!("hook DLL: {error}"))?;
    let path: Vec<u16> = std::os::windows::ffi::OsStrExt::encode_wide(dll.as_os_str())
        .chain([0])
        .collect();
    let access = PROCESS_CREATE_THREAD
        | PROCESS_QUERY_LIMITED_INFORMATION
        | PROCESS_VM_OPERATION
        | PROCESS_VM_WRITE;
    let process = unsafe { OpenProcess(access, false, pid) }
        .map_err(|error| format!("OpenProcess({pid}) for injection: {error}"))?;
    let result = (|| unsafe {
        let mut wow64 = false.into();
        IsWow64Process(process, &mut wow64).map_err(|error| error.to_string())?;
        if wow64.as_bool() {
            return Err("32-bit processes are not supported by the x64 hook".to_owned());
        }
        let bytes = path.len() * 2;
        let remote = VirtualAllocEx(
            process,
            None,
            bytes,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_READWRITE,
        );
        if remote.is_null() {
            return Err("VirtualAllocEx failed".into());
        }
        let outcome = (|| {
            WriteProcessMemory(process, remote, path.as_ptr().cast(), bytes, None)
                .map_err(|error| error.to_string())?;
            let kernel32 =
                GetModuleHandleW(w!("kernel32.dll")).map_err(|error| error.to_string())?;
            let load_library = GetProcAddress(kernel32, s!("LoadLibraryW"))
                .ok_or_else(|| "LoadLibraryW not found".to_owned())?;
            let thread = CreateRemoteThread(
                process,
                None,
                0,
                Some(std::mem::transmute::<
                    unsafe extern "system" fn() -> isize,
                    unsafe extern "system" fn(*mut core::ffi::c_void) -> u32,
                >(load_library)),
                Some(remote),
                0,
                None,
            )
            .map_err(|error| format!("CreateRemoteThread: {error}"))?;
            let waited = WaitForSingleObject(thread, 10_000);
            let mut code = 0;
            let _ = GetExitCodeThread(thread, &mut code);
            let _ = CloseHandle(thread);
            if waited != WAIT_OBJECT_0 {
                return Err("LoadLibraryW in the target timed out".into());
            }
            if code == 0 {
                return Err("LoadLibraryW failed in the target process".into());
            }
            Ok(())
        })();
        let _ = VirtualFreeEx(process, remote, 0, MEM_RELEASE);
        outcome
    })();
    unsafe {
        let _ = CloseHandle(process);
    }
    result
}

/// Fast-fallback HRESULT for a swapchain the hook cannot capture (unsupported API or D3D12 format).
const E_NOINTERFACE: u32 = 0x8000_4002;

/// `SharedControl::last_step` of a completed D3D11On12 setup (`latch-hook/src/d3d12_hook.rs`).
/// D3D11 builds leave 0, and slot creation writes it only on failure.
const STEP_D3D12_READY: u32 = 52;

/// Status label of an injected capture, from the producer's build step once it delivers frames.
// shortcut: OpenGL has no step of its own on success and keeps the D3D11 label.
fn hook_label(last_step: u32) -> &'static str {
    if last_step == STEP_D3D12_READY {
        "d3d12-hook"
    } else {
        "d3d11-hook"
    }
}

/// The producer's fault count and last error, if its control block exists.
/// The hook is in the game and has neither failed nor been given anything to capture.
pub fn is_waiting(pid: u32) -> bool {
    producer_fault(pid).is_some_and(|(faults, _)| faults == 0)
}

fn producer_fault(pid: u32) -> Option<(u32, u32)> {
    unsafe {
        let mapping = OpenFileMappingW(
            FILE_MAP_ALL_ACCESS.0,
            false,
            &HSTRING::from(control_name(pid)),
        )
        .ok()?;
        let view = MapViewOfFile(
            mapping,
            FILE_MAP_ALL_ACCESS,
            0,
            0,
            std::mem::size_of::<SharedControl>(),
        );
        let control = view.Value.cast::<SharedControl>();
        let fault = (!control.is_null()).then(|| {
            (
                (*control)
                    .faults_counter()
                    .load(std::sync::atomic::Ordering::Acquire),
                (*control)
                    .last_error_code()
                    .load(std::sync::atomic::Ordering::Acquire),
            )
        });
        let _ = UnmapViewOfFile(view);
        let _ = CloseHandle(mapping);
        fault
    }
}

/// Reads the producer's last recorded error from the control block, for timeout diagnostics.
fn producer_diagnosis(pid: u32) -> String {
    unsafe {
        let Ok(mapping) = OpenFileMappingW(
            FILE_MAP_ALL_ACCESS.0,
            false,
            &HSTRING::from(control_name(pid)),
        ) else {
            return "no hook control block: the DLL did not initialize in the target".into();
        };
        let view = MapViewOfFile(
            mapping,
            FILE_MAP_ALL_ACCESS,
            0,
            0,
            std::mem::size_of::<SharedControl>(),
        );
        let control = view.Value.cast::<SharedControl>();
        let text = if control.is_null() {
            "control block could not be mapped".to_owned()
        } else {
            let faults = (*control)
                .faults_counter()
                .load(std::sync::atomic::Ordering::Acquire);
            let code = (*control)
                .last_error_code()
                .load(std::sync::atomic::Ordering::Acquire);
            let step = (*control).last_step;
            let (w, h, f) = (
                (*control).last_width,
                (*control).last_height,
                (*control).last_format,
            );
            format!(
                "producer faults={faults}, last error=0x{code:08X} at shared-texture step {step} \
                 for {w}x{h} DXGI format {f}; game device feature level 0x{:X}, probes: plain=0x{:08X} \
                 nt_handle=0x{:08X} keyed_mutex=0x{:08X}",
                (*control).feature_level,
                (*control).probe_plain,
                (*control).probe_nt_handle,
                (*control).probe_keyed_mutex
            )
        };
        let _ = UnmapViewOfFile(view);
        let _ = CloseHandle(mapping);
        text
    }
}

/// `LATCH_HOOK_PERF=<file>` drains per-Present hook timings to CSV (and GPU timings to
/// `<file>.gpu.csv`); `LATCH_HOOK_EXPERIMENT=<n>` selects a diagnostic hook mode (see the hook).
struct PerfLog {
    file: std::fs::File,
    gpu: std::fs::File,
    read: u32,
    gpu_read: u32,
}

fn perf_log(control: *mut SharedControl) -> Option<PerfLog> {
    let control = unsafe { &*control };
    let path = std::path::PathBuf::from(std::env::var_os("LATCH_HOOK_PERF")?);
    let mut file = std::fs::File::create(&path).ok()?;
    let mut gpu = std::fs::File::create(path.with_extension("gpu.csv")).ok()?;
    let write =
        |file: &mut std::fs::File, text: &str| std::io::Write::write_all(file, text.as_bytes());
    write(
        &mut file,
        &format!(
            "entry,hook,acquire,copy,release,flush,original,flags,acquire_code,slot,idle,acquire_cycles,hook_cycles,preflush,cycles_per_us_milli={}\n",
            control.cycles_per_us_milli
        ),
    )
    .ok()?;
    write(&mut gpu, "entry,acquire_wait,copy,release,flags\n").ok()?;
    control
        .perf_enabled_flag()
        .store(1, std::sync::atomic::Ordering::Release);
    Some(PerfLog {
        file,
        gpu,
        read: control
            .perf_head_counter()
            .load(std::sync::atomic::Ordering::Acquire),
        gpu_read: control
            .gpu_head_counter()
            .load(std::sync::atomic::Ordering::Acquire),
    })
}
pub struct HookFrame {
    pub texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    pub timestamp_100ns: i64,
}

struct VulkanRequest(HANDLE);

impl Drop for VulkanRequest {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}

pub struct HookSource {
    process: HANDLE,
    request: Option<VulkanRequest>,
    mapping: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    control: *mut SharedControl,
    event: HANDLE,
    opened: [Option<(u64, ConsumerSharedTexture)>; 2],
    tracker: TwoSlotTracker,
    owned: Option<(u32, u32, u32, ID3D11Texture2D)>,
    pub skipped: u64,
    pub consumer_faults: u64,
    /// LATCH_HOOK_PERF=<file>: per-Present hook timings drained to CSV.
    perf: Option<PerfLog>,
    experiment: Option<u32>,
    /// Diagnostic (LATCH_SKIP_COPY): do the whole handoff but not the engine-side GPU copy.
    skip_copy: bool,
    delivered_first: bool,
}

// Used by one thread at a time: the one that attached it, then the capture worker.
unsafe impl Send for HookSource {}

impl HookSource {
    /// Injects the hook and waits until the game has presented once (a generation is published).
    pub fn attach(pid: u32, dll: &Path, timeout: Duration) -> Result<Self, String> {
        Self::attach_while(&AtomicBool::new(true), pid, Some(dll), timeout)
    }

    /// Requests capture from an already-loaded Vulkan layer; this path never injects a DLL.
    pub fn attach_vulkan(pid: u32, timeout: Duration) -> Result<Self, String> {
        Self::attach_while(&AtomicBool::new(true), pid, None, timeout)
    }

    /// `attach` with a `dll`, `attach_vulkan` without; gives up soon after `wanted` turns false.
    pub fn attach_while(
        wanted: &AtomicBool,
        pid: u32,
        dll: Option<&Path>,
        timeout: Duration,
    ) -> Result<Self, String> {
        if dll.is_some() {
            return Self::attach_inner(wanted, pid, dll, timeout, None, 0);
        }
        // Faults of an earlier capture say nothing about this one: the layer repeats lasting ones.
        let old_faults = producer_fault(pid).map_or(0, |(faults, _)| faults);
        let request =
            unsafe { CreateEventW(None, true, false, &HSTRING::from(vulkan_request_name(pid))) }
                .map_err(|error| format!("Vulkan capture request: {error}"))?;
        let request = Some(VulkanRequest(request));
        Self::attach_inner(wanted, pid, None, timeout, request, old_faults)
    }

    fn attach_inner(
        wanted: &AtomicBool,
        pid: u32,
        dll: Option<&Path>,
        timeout: Duration,
        request: Option<VulkanRequest>,
        old_faults: u32,
    ) -> Result<Self, String> {
        // A control block means a producer is already in the game. Never stack a second DXGI hook.
        let existing = unsafe {
            OpenFileMappingW(
                FILE_MAP_ALL_ACCESS.0,
                false,
                &HSTRING::from(control_name(pid)),
            )
        };
        match (existing, dll) {
            (Ok(mapping), _) => unsafe {
                let _ = CloseHandle(mapping);
            },
            (Err(_), Some(dll)) => inject(pid, dll)?,
            (Err(_), None) => {}
        }
        let vulkan = request.is_some();
        let process = unsafe {
            OpenProcess(
                PROCESS_DUP_HANDLE | PROCESS_ACCESS_RIGHTS(SYNCHRONIZE),
                false,
                pid,
            )
        }
        .map_err(|error| format!("OpenProcess({pid}) for capture: {error}"))?;
        let deadline = Instant::now() + timeout;
        loop {
            if !wanted.load(Ordering::Acquire) {
                unsafe {
                    let _ = CloseHandle(process);
                }
                return Err("no longer wanted".into());
            }
            match Self::open(process, pid) {
                Ok(Some(mut source)) => {
                    source.request = request;
                    return Ok(source);
                }
                Ok(None) | Err(_) if Instant::now() < deadline => {
                    // A Vulkan startup failure or unsupported swapchain never delivers a frame.
                    if let Some((faults, code)) =
                        producer_fault(pid).filter(|(faults, _)| *faults > old_faults)
                    {
                        if vulkan || code == E_NOINTERFACE {
                            unsafe {
                                let _ = CloseHandle(process);
                            }
                            return Err(if vulkan {
                                format!("the Vulkan layer reported a capture fault (0x{code:08X})")
                            } else {
                                format!(
                                    "the game presents through an unsupported swapchain or OpenGL setup ({faults} fault(s), E_NOINTERFACE): {}",
                                    producer_diagnosis(pid)
                                )
                            });
                        }
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Ok(None) => {
                    unsafe {
                        let _ = CloseHandle(process);
                    }
                    return Err(format!(
                        "the hooked process presented no capturable frame in time ({})",
                        producer_diagnosis(pid)
                    ));
                }
                Err(error) => {
                    unsafe {
                        let _ = CloseHandle(process);
                    }
                    return Err(error);
                }
            }
        }
    }

    fn open(process: HANDLE, pid: u32) -> Result<Option<Self>, String> {
        let mapping = unsafe {
            OpenFileMappingW(
                FILE_MAP_ALL_ACCESS.0,
                false,
                &HSTRING::from(control_name(pid)),
            )
        }
        .map_err(|error| error.to_string())?;
        let view = unsafe {
            MapViewOfFile(
                mapping,
                FILE_MAP_ALL_ACCESS,
                0,
                0,
                std::mem::size_of::<SharedControl>(),
            )
        };
        let control = view.Value.cast::<SharedControl>();
        let published = !control.is_null()
            && unsafe { (*control).abi_version } == ABI_VERSION
            && unsafe { &(*control).slots }.iter().any(|slot| {
                slot.generation_atomic()
                    .load(std::sync::atomic::Ordering::Acquire)
                    != 0
            });
        let event = if published {
            unsafe {
                OpenEventW(
                    SYNCHRONIZATION_ACCESS_RIGHTS(SYNCHRONIZE),
                    false,
                    &HSTRING::from(event_name(pid)),
                )
            }
            .ok()
        } else {
            None
        };
        let Some(event) = event else {
            // 0 = the hook has not written its header yet; anything else must match.
            let abi = if control.is_null() {
                0
            } else {
                unsafe { (*control).abi_version }
            };
            unsafe {
                if !control.is_null() {
                    let _ = UnmapViewOfFile(view);
                }
                let _ = CloseHandle(mapping);
            }
            if abi != 0 && abi != ABI_VERSION {
                return Err(format!(
                    "hook ABI version mismatch ({abi} != {ABI_VERSION})"
                ));
            }
            return Ok(None);
        };
        unsafe {
            // A previous engine may have died mid-read (slot stuck Reading, mutex abandoned):
            // fault the generation so the producer rebuilds clean slots, then resume capture.
            for slot in &(*control).slots {
                slot.set_state(SlotState::Faulted);
            }
            (*control)
                .stop_flag()
                .store(0, std::sync::atomic::Ordering::Release)
        };
        Ok(Some(Self {
            process,
            request: None,
            mapping,
            view,
            control,
            event,
            opened: [None, None],
            tracker: TwoSlotTracker::default(),
            owned: None,
            skipped: 0,
            consumer_faults: 0,
            perf: perf_log(control),
            skip_copy: std::env::var_os("LATCH_SKIP_COPY").is_some(),
            delivered_first: false,
            experiment: std::env::var("LATCH_HOOK_EXPERIMENT")
                .ok()
                .and_then(|value| value.parse().ok())
                .filter(|&mode| mode != 0),
        }))
    }

    /// Status label of an injected capture; meaningful once a frame has been delivered.
    pub fn label(&self) -> &'static str {
        // The producer writes the field from another process.
        hook_label(unsafe { std::ptr::addr_of!((*self.control).last_step).read_volatile() })
    }

    fn drain_perf(&mut self) {
        let Some(log) = self.perf.as_mut() else {
            return;
        };
        let control = unsafe { &*self.control };
        // Leave a margin so the producer cannot overwrite a sample while it is read.
        let head = control
            .perf_head_counter()
            .load(std::sync::atomic::Ordering::Acquire);
        if head.wrapping_sub(log.read) > PERF_SAMPLES as u32 - 64 {
            log.read = head.wrapping_sub(PERF_SAMPLES as u32 - 64);
        }
        let mut text = String::new();
        while log.read != head {
            let s = unsafe {
                std::ptr::addr_of!(control.perf)
                    .cast::<PerfSample>()
                    .add(log.read as usize % PERF_SAMPLES)
                    .read_volatile()
            };
            text.push_str(&format!(
                "{},{},{},{},{},{},{},{},{},{},{},{},{},{}\n",
                s.entry,
                s.hook,
                s.acquire,
                s.copy,
                s.release,
                s.flush,
                s.original,
                s.flags,
                s.acquire_code,
                s.slot,
                s.idle,
                s.acquire_cycles,
                s.hook_cycles,
                s.preflush
            ));
            log.read = log.read.wrapping_add(1);
        }
        let _ = std::io::Write::write_all(&mut log.file, text.as_bytes());
        let head = control
            .gpu_head_counter()
            .load(std::sync::atomic::Ordering::Acquire);
        if head.wrapping_sub(log.gpu_read) > GPU_SAMPLES as u32 - 64 {
            log.gpu_read = head.wrapping_sub(GPU_SAMPLES as u32 - 64);
        }
        let mut text = String::new();
        while log.gpu_read != head {
            let s = unsafe {
                std::ptr::addr_of!(control.gpu)
                    .cast::<GpuSample>()
                    .add(log.gpu_read as usize % GPU_SAMPLES)
                    .read_volatile()
            };
            text.push_str(&format!(
                "{},{},{},{},{}\n",
                s.entry, s.acquire_wait, s.copy, s.release, s.flags
            ));
            log.gpu_read = log.gpu_read.wrapping_add(1);
        }
        let _ = std::io::Write::write_all(&mut log.gpu, text.as_bytes());
    }
    pub fn process_exited(&self) -> bool {
        unsafe { WaitForSingleObject(self.process, 0) == WAIT_OBJECT_0 }
    }

    pub fn producer_dropped(&self) -> u64 {
        unsafe { (*self.control).dropped_counter() }.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn producer_faults(&self) -> (u32, u32) {
        let control = unsafe { &*self.control };
        (
            control
                .faults_counter()
                .load(std::sync::atomic::Ordering::Relaxed),
            control
                .last_error_code()
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Waits up to `timeout_ms` for a frame signal, then drains. Returns the newest frame copied
    /// into an engine-owned texture, or `None` when nothing new was ready.
    pub fn next_frame(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        timeout_ms: u32,
    ) -> Result<Option<HookFrame>, String> {
        self.wait(timeout_ms);
        self.drain(device, context)
    }

    /// Waits up to `timeout_ms` for a frame signal; the context is not used.
    pub fn wait(&self, timeout_ms: u32) {
        unsafe { WaitForSingleObject(self.event, timeout_ms) };
    }

    /// `next_frame` without the wait.
    pub fn drain(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
    ) -> Result<Option<HookFrame>, String> {
        self.drain_perf();
        let control = unsafe { &*self.control };
        for (index, slot) in control.slots.iter().enumerate() {
            if slot.current_state() == SlotState::Ready {
                self.tracker.mark_ready(
                    index,
                    slot.generation_atomic()
                        .load(std::sync::atomic::Ordering::Acquire),
                    slot.sequence,
                    slot.timestamp_100ns,
                );
            }
        }
        let process = self.process;
        // The first frame is always copied: the session sizes its encoder from it.
        let skip_copy = self.skip_copy && self.delivered_first;
        let opened = &mut self.opened;
        let owned = &mut self.owned;
        let mut frame = None;
        let mut error = None;
        let report = self.tracker.drain_ready(|index, copy, _, timestamp| {
            let slot = &control.slots[index];
            if !slot.transition(SlotState::Ready, SlotState::Reading) {
                // Rebuilt by the producer since the snapshot: nothing was ever owned here.
                return ConsumeOutcome::Released;
            }
            let generation = slot
                .generation_atomic()
                .load(std::sync::atomic::Ordering::Acquire);
            if opened[index]
                .as_ref()
                .is_none_or(|(opened, _)| *opened != generation)
            {
                match open_shared_texture(device, process, HANDLE(slot.source_handle as _)) {
                    Ok(texture) => opened[index] = Some((generation, texture)),
                    Err(open_error) => {
                        error = Some(format!("open shared slot {index}: {open_error}"));
                        return ConsumeOutcome::ReleaseFailed;
                    }
                }
            }
            let (_, shared) = opened[index].as_ref().expect("slot was opened");
            match latch_hook::acquire(&shared.mutex, READY, 0) {
                0 => {}
                WAIT_TIMEOUT_CODE => {
                    slot.transition(SlotState::Reading, SlotState::Ready);
                    return ConsumeOutcome::Timeout;
                }
                WAIT_ABANDONED_CODE => return ConsumeOutcome::Abandoned,
                code => {
                    error = Some(format!("AcquireSync(READY) failed: {code:#x}"));
                    return ConsumeOutcome::ReleaseFailed;
                }
            }
            if copy && !skip_copy {
                match owned_texture(owned, device, slot.width, slot.height, slot.dxgi_format) {
                    Ok(texture) => {
                        unsafe { context.CopyResource(&texture, &shared.texture) };
                        frame = Some(HookFrame {
                            texture,
                            width: slot.width,
                            height: slot.height,
                            timestamp_100ns: timestamp,
                        });
                    }
                    Err(texture_error) => error = Some(texture_error),
                }
            }
            let release = latch_hook::release_and_flush(&shared.mutex, context, FREE);
            if release != 0 {
                error = Some(format!("ReleaseSync(FREE) failed: {release:#x}"));
                return ConsumeOutcome::ReleaseFailed;
            }
            slot.transition(SlotState::Reading, SlotState::Free);
            ConsumeOutcome::Released
        });
        self.skipped += u64::from(report.skipped);
        if report.faulted {
            // Hand the generation back to the producer for a rebuild; never block on it.
            self.consumer_faults += 1;
            for slot in &control.slots {
                slot.set_state(SlotState::Faulted);
            }
            self.opened = [None, None];
            self.tracker.reset();
            if let Some(error) = error {
                eprintln!("hook consumer fault: {error}");
            }
            return Ok(None);
        }
        if frame.is_some() {
            self.delivered_first = true;
            // Diagnostic modes start only after the first frame, or the session would never start.
            if let Some(mode) = self.experiment.take() {
                unsafe {
                    &*(&control.experiment as *const u32 as *const std::sync::atomic::AtomicU32)
                }
                .store(mode, std::sync::atomic::Ordering::Release);
            }
        }
        match error {
            Some(error) => Err(error),
            None => Ok(frame),
        }
    }
}

impl Drop for HookSource {
    fn drop(&mut self) {
        unsafe {
            // Pause the hook; it stays loaded but touches no slot until an engine resumes it.
            (*self.control)
                .stop_flag()
                .store(1, std::sync::atomic::Ordering::Release);
            // Diagnostics never outlive the engine that asked for them.
            (*self.control)
                .perf_enabled_flag()
                .store(0, std::sync::atomic::Ordering::Release);
            (*(&(*self.control).experiment as *const u32 as *const std::sync::atomic::AtomicU32))
                .store(0, std::sync::atomic::Ordering::Release);
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.mapping);
            let _ = CloseHandle(self.event);
            let _ = CloseHandle(self.process);
        }
    }
}

fn owned_texture(
    owned: &mut Option<(u32, u32, u32, ID3D11Texture2D)>,
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: u32,
) -> Result<ID3D11Texture2D, String> {
    if let Some((w, h, f, texture)) = owned {
        if (*w, *h, *f) == (width, height, format) {
            return Ok(texture.clone());
        }
    }
    let description = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT(format as i32),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        // Matches WGC surfaces; the video processor rejects shader-resource-only inputs.
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&description, None, Some(&mut texture)) }
        .map_err(|error| error.to_string())?;
    let texture = texture.ok_or_else(|| "owned texture creation returned none".to_owned())?;
    unsafe { texture.SetEvictionPriority(DXGI_RESOURCE_PRIORITY_MAXIMUM.0) };
    *owned = Some((width, height, format, texture.clone()));
    Ok(texture)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_finished_d3d12_build_is_labelled_d3d12() {
        assert_eq!(hook_label(STEP_D3D12_READY), "d3d12-hook");
        // D3D11, OpenGL failure steps and unfinished D3D12 builds.
        for step in [0, 50, 51, 60, 68] {
            assert_eq!(hook_label(step), "d3d11-hook");
        }
    }
}
