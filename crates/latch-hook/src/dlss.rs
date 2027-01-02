//! What a game asks DLSS for, seen at the entry points of NVIDIA's `_nvngx.dll`: every way to use
//! DLSS (native or Streamline; D3D11, D3D12, Vulkan) ends there.
//!
//! The detours read a few numbers from the game's parameter object while the game's own call runs,
//! and pass the call on unchanged. No pointer of the game is followed after the call. Anything that
//! does not look as expected is left alone.
//!
//! No header of the DLSS SDK is used. Facts, from the public headers at github.com/NVIDIA/DLSS:
//! - Signatures: `nvsdk_ngx.h`, `nvsdk_ngx_vk.h`. Results: `nvsdk_ngx_defs.h` (1 = success,
//!   0xBADxxxxx = failure). Parameter names: `nvsdk_ngx_defs.h`, `_defs_dlssd.h`, `_defs_dlssg.h`.
//! - `NVSDK_NGX_Parameter` (`nvsdk_ngx_params.h`) has 8 `Set`, 8 `Get` and `Reset`, all virtual.
//!   The Microsoft compiler puts overloads in reverse order of declaration, so `Get(unsigned int *)`
//!   is entry 12. Checked against the driver's own objects: test `the_driver_has_the_expected_layout`.
#![allow(unsafe_op_in_unsafe_fn)]

use std::ffi::{CStr, c_char, c_void};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicPtr, AtomicU32, AtomicUsize, Ordering::*};

use minhook::MinHook;
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_PIN, GetModuleHandleExW, GetModuleHandleW, GetProcAddress,
};
use windows::core::{PCSTR, w};

use crate::{FrameRing, WANTED_DLSS, qpc_100ns};

const SUPER_RESOLUTION: u32 = 1;
const FRAME_GENERATION: u32 = 11;
const RAY_RECONSTRUCTION: u32 = 13;

const VTABLE_ENTRIES: usize = 17;
const GET_UNSIGNED: usize = 12;
const MAX_SIZE: u32 = 16384;
const MAX_GENERATED: u32 = 15;
/// A feature that was not evaluated for this long no longer decides what is shown.
const SOURCE_STALE_100NS: i64 = 2_500_000;

static RING: AtomicPtr<FrameRing> = AtomicPtr::new(std::ptr::null_mut());

/// Call about once a second from a thread of Latch, never from the game's. Installs the detours once
/// the reader asks for them (`WANTED_DLSS`) and the game has loaded the library.
pub fn dlss_poll(ring: &'static FrameRing) {
    static LOADED: AtomicBool = AtomicBool::new(false);
    static DONE: AtomicBool = AtomicBool::new(false);
    RING.store(std::ptr::from_ref(ring).cast_mut(), Release);
    if ring.wanted.load(Acquire) != WANTED_DLSS || DONE.load(Acquire) {
        return;
    }
    if unsafe { GetModuleHandleW(w!("_nvngx.dll")) }.is_err() {
        LOADED.store(false, Release);
        return;
    }
    // On the second sight only: at the first one the library may still be initialising.
    if LOADED.swap(true, AcqRel) && !DONE.swap(true, AcqRel) {
        let _ = unsafe { install() };
    }
}

type CreateFn = unsafe extern "C" fn(*mut c_void, u32, *const c_void, *mut *const c_void) -> u32;
type CreateOnDeviceFn =
    unsafe extern "C" fn(*mut c_void, *mut c_void, u32, *const c_void, *mut *const c_void) -> u32;
type EvaluateFn =
    unsafe extern "C" fn(*mut c_void, *const c_void, *const c_void, *const c_void) -> u32;

const HOOKS: usize = 7;
static ORIGINALS: [AtomicPtr<c_void>; HOOKS] =
    [const { AtomicPtr::new(std::ptr::null_mut()) }; HOOKS];

/// All or nothing; not tried again after a failure.
unsafe fn install() -> Result<(), String> {
    let detours: [(&CStr, *mut c_void); HOOKS] = [
        (c"NVSDK_NGX_D3D11_CreateFeature", create::<0> as *mut c_void),
        (c"NVSDK_NGX_D3D12_CreateFeature", create::<1> as *mut c_void),
        (
            c"NVSDK_NGX_VULKAN_CreateFeature",
            create::<2> as *mut c_void,
        ),
        (
            c"NVSDK_NGX_VULKAN_CreateFeature1",
            create_on_device::<3> as *mut c_void,
        ),
        (
            c"NVSDK_NGX_D3D11_EvaluateFeature",
            evaluate::<4> as *mut c_void,
        ),
        (
            c"NVSDK_NGX_D3D12_EvaluateFeature",
            evaluate::<5> as *mut c_void,
        ),
        (
            c"NVSDK_NGX_VULKAN_EvaluateFeature",
            evaluate::<6> as *mut c_void,
        ),
    ];
    // Pinned: a detour must not outlive the code it replaces if the game unloads the library.
    let mut module = HMODULE::default();
    GetModuleHandleExW(GET_MODULE_HANDLE_EX_FLAG_PIN, w!("_nvngx.dll"), &mut module)
        .map_err(|error| error.to_string())?;
    IMAGE.set(module.0 as usize).ok_or("unexpected image")?;

    let mut targets = Vec::with_capacity(HOOKS);
    for (index, (name, detour)) in detours.into_iter().enumerate() {
        let Some(target) = GetProcAddress(module, PCSTR(name.as_ptr().cast())) else {
            continue; // An older driver has no Vulkan or no `CreateFeature1`.
        };
        let target = target as usize as *mut c_void;
        let created = if IMAGE.is_code(target as usize) {
            MinHook::create_hook(target, detour).map_err(|error| format!("{name:?}: {error:?}"))
        } else {
            Err(format!("{name:?} is not in the library"))
        };
        match created {
            Ok(original) => {
                ORIGINALS[index].store(original, Release);
                targets.push(target);
            }
            Err(error) => {
                for target in targets {
                    let _ = MinHook::remove_hook(target);
                }
                return Err(error);
            }
        }
    }
    // Queued, so that the game's threads are stopped once.
    let enabled = targets
        .iter()
        .try_for_each(|target| MinHook::queue_enable_hook(*target))
        .and_then(|()| MinHook::apply_queued());
    enabled.map_err(|error| {
        // Not removed: a thread may already be inside a detour.
        for target in targets {
            let _ = MinHook::disable_hook(target);
        }
        format!("enable: {error:?}")
    })
}

/// Address ranges of the pinned library.
struct Image {
    start: AtomicUsize,
    end: AtomicUsize,
    code_start: AtomicUsize,
    code_end: AtomicUsize,
}

static IMAGE: Image = Image {
    start: AtomicUsize::new(0),
    end: AtomicUsize::new(0),
    code_start: AtomicUsize::new(0),
    code_end: AtomicUsize::new(0),
};

impl Image {
    /// From the headers of a loaded module (PE format, learn.microsoft.com/windows/win32/debug/pe-format).
    unsafe fn set(&self, base: usize) -> Option<()> {
        let u16_at = |offset: usize| ((base + offset) as *const u16).read_unaligned() as usize;
        let u32_at = |offset: usize| ((base + offset) as *const u32).read_unaligned() as usize;
        let header = u32_at(0x3c);
        if u16_at(0) != 0x5a4d || header > 0x800 || u32_at(header) != 0x4550 {
            return None;
        }
        let size = u32_at(header + 24 + 56);
        let sections = header + 24 + u16_at(header + 20);
        let (mut first, mut last) = (usize::MAX, 0);
        for section in (0..u16_at(header + 6)).map(|index| sections + 40 * index) {
            const EXECUTE: usize = 0x2000_0000;
            if u32_at(section + 36) & EXECUTE != 0 {
                let start = u32_at(section + 12);
                first = first.min(start);
                last = last.max(start + u32_at(section + 8));
            }
        }
        if first >= last || last > size {
            return None;
        }
        self.start.store(base, Relaxed);
        self.end.store(base + size, Relaxed);
        self.code_start.store(base + first, Relaxed);
        self.code_end.store(base + last, Relaxed);
        Some(())
    }

    fn is_code(&self, address: usize) -> bool {
        (self.code_start.load(Relaxed)..self.code_end.load(Relaxed)).contains(&address)
    }

    /// A table of the library whose entries are all functions of the library.
    unsafe fn is_vtable(&self, address: usize) -> bool {
        address % 8 == 0
            && address >= self.start.load(Relaxed)
            && address.saturating_add(VTABLE_ENTRIES * 8) <= self.end.load(Relaxed)
            && !self.is_code(address)
            && (0..VTABLE_ENTRIES).all(|entry| self.is_code(*(address as *const usize).add(entry)))
    }
}

/// The game's `NVSDK_NGX_Parameter`, only for the length of its call.
#[derive(Clone, Copy)]
struct Parameters(*const c_void);

impl Parameters {
    /// `None` for an object that is not the library's own (a wrapper of the game or of a mod).
    unsafe fn new(object: *const c_void) -> Option<Self> {
        (!object.is_null() && object as usize % 8 == 0 && IMAGE.is_vtable(*object.cast::<usize>()))
            .then_some(Self(object))
    }

    unsafe fn get(self, name: &CStr) -> Option<u32> {
        type Get = unsafe extern "C" fn(*const c_void, *const c_char, *mut u64) -> u32;
        let vtable = *self.0.cast::<*const usize>();
        let get = std::mem::transmute::<usize, Get>(*vtable.add(GET_UNSIGNED));
        // Room for the widest type.
        let mut value = 0u64;
        (get(self.0, name.as_ptr(), &mut value) == 1).then_some(value as u32)
    }

    unsafe fn size(self, width: &CStr, height: &CStr) -> Option<(u32, u32)> {
        let size = (self.get(width)?, self.get(height)?);
        let valid = 1..=MAX_SIZE;
        (valid.contains(&size.0) && valid.contains(&size.1)).then_some(size)
    }
}

/// What a feature is created with. Sizes 0 = unknown; `quality` and `preset` as in `DlssBlock`.
#[derive(Clone, Copy, Default)]
struct Request {
    kind: u32,
    render: (u32, u32),
    output: (u32, u32),
    quality: u32,
    preset: u32,
}

impl Request {
    unsafe fn read(parameters: Parameters, kind: u32) -> Self {
        let mut request = Self {
            kind,
            ..Default::default()
        };
        if kind != SUPER_RESOLUTION && kind != RAY_RECONSTRUCTION {
            return request;
        }
        request.render = parameters.size(c"Width", c"Height").unwrap_or_default();
        request.output = parameters
            .size(c"OutWidth", c"OutHeight")
            .unwrap_or_default();
        // By quality value: its hint for super resolution and for ray reconstruction.
        const HINTS: [(&CStr, &CStr); 6] = [
            (
                c"DLSS.Hint.Render.Preset.Performance",
                c"RayReconstruction.Hint.Render.Preset.Performance",
            ),
            (
                c"DLSS.Hint.Render.Preset.Balanced",
                c"RayReconstruction.Hint.Render.Preset.Balanced",
            ),
            (
                c"DLSS.Hint.Render.Preset.Quality",
                c"RayReconstruction.Hint.Render.Preset.Quality",
            ),
            (
                c"DLSS.Hint.Render.Preset.UltraPerformance",
                c"RayReconstruction.Hint.Render.Preset.UltraPerformance",
            ),
            (
                c"DLSS.Hint.Render.Preset.UltraQuality",
                c"RayReconstruction.Hint.Render.Preset.UltraQuality",
            ),
            (
                c"DLSS.Hint.Render.Preset.DLAA",
                c"RayReconstruction.Hint.Render.Preset.DLAA",
            ),
        ];
        if let Some(quality) = parameters.get(c"PerfQualityValue")
            && let Some(hints) = HINTS.get(quality as usize)
        {
            request.quality = quality + 1;
            let hint = if kind == SUPER_RESOLUTION {
                hints.0
            } else {
                hints.1
            };
            request.preset = parameters
                .get(hint)
                .filter(|preset| *preset <= 26)
                .unwrap_or(0);
        }
        request
    }

    /// For a feature created before the detours were there. A parameter object that was used for
    /// several features does not tell which one this is: `None`.
    unsafe fn infer(parameters: Parameters) -> Option<Self> {
        let upscales = parameters.get(c"OutWidth").is_some();
        let generates = parameters.get(c"DLSSG.MultiFrameCount").is_some();
        let kind = match (upscales, generates) {
            (true, false) if parameters.get(c"DLSS.Denoise.Mode").unwrap_or(0) != 0 => {
                RAY_RECONSTRUCTION
            }
            (true, false) => SUPER_RESOLUTION,
            (false, true) => FRAME_GENERATION,
            _ => return None,
        };
        Some(Self::read(parameters, kind))
    }
}

/// The features created last. No lock: each entry is written before the game knows the handle.
struct Feature {
    handle: AtomicUsize,
    values: [AtomicU32; 7],
}

const FEATURES: usize = 32;
static CREATED: [Feature; FEATURES] = [const {
    Feature {
        handle: AtomicUsize::new(0),
        values: [const { AtomicU32::new(0) }; 7],
    }
}; FEATURES];

fn remember(handle: usize, request: Request) {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    // The library may give the address of a released feature to a new one.
    let feature = CREATED
        .iter()
        .find(|feature| feature.handle.load(Relaxed) == handle)
        .unwrap_or_else(|| &CREATED[NEXT.fetch_add(1, Relaxed) % FEATURES]);
    feature.handle.store(0, Release);
    let values = [
        request.kind,
        request.render.0,
        request.render.1,
        request.output.0,
        request.output.1,
        request.quality,
        request.preset,
    ];
    for (to, from) in feature.values.iter().zip(values) {
        to.store(from, Release);
    }
    feature.handle.store(handle, Release);
}

fn recall(handle: usize) -> Option<Request> {
    let feature = CREATED
        .iter()
        .find(|feature| feature.handle.load(Acquire) == handle)?;
    let [kind, width, height, out_width, out_height, quality, preset] =
        std::array::from_fn(|index| feature.values[index].load(Acquire));
    // Replaced meanwhile.
    (feature.handle.load(Acquire) == handle).then_some(Request {
        kind,
        render: (width, height),
        output: (out_width, out_height),
        quality,
        preset,
    })
}

fn succeeded(result: u32) -> bool {
    result & 0xfff0_0000 != 0xbad0_0000
}

/// Before the original call, `created` after it.
unsafe fn creating(feature: u32, parameters: *const c_void) -> Request {
    match Parameters::new(parameters) {
        Some(parameters) => Request::read(parameters, feature),
        None => Request {
            kind: feature,
            ..Default::default()
        },
    }
}

unsafe fn created(result: u32, request: Request, handle: *mut *const c_void) {
    if succeeded(result) && !handle.is_null() && !(*handle).is_null() {
        remember(*handle as usize, request);
    }
}

unsafe extern "C" fn create<const HOOK: usize>(
    context: *mut c_void,
    feature: u32,
    parameters: *const c_void,
    handle: *mut *const c_void,
) -> u32 {
    let original = std::mem::transmute::<*mut c_void, CreateFn>(ORIGINALS[HOOK].load(Acquire));
    let request = creating(feature, parameters);
    let result = original(context, feature, parameters, handle);
    created(result, request, handle);
    result
}

unsafe extern "C" fn create_on_device<const HOOK: usize>(
    device: *mut c_void,
    context: *mut c_void,
    feature: u32,
    parameters: *const c_void,
    handle: *mut *const c_void,
) -> u32 {
    let original =
        std::mem::transmute::<*mut c_void, CreateOnDeviceFn>(ORIGINALS[HOOK].load(Acquire));
    let request = creating(feature, parameters);
    let result = original(device, context, feature, parameters, handle);
    created(result, request, handle);
    result
}

unsafe extern "C" fn evaluate<const HOOK: usize>(
    context: *mut c_void,
    handle: *const c_void,
    parameters: *const c_void,
    callback: *const c_void,
) -> u32 {
    let original = std::mem::transmute::<*mut c_void, EvaluateFn>(ORIGINALS[HOOK].load(Acquire));
    let seen = observe(handle, parameters);
    let result = original(context, handle, parameters, callback);
    if succeeded(result)
        && let Some(seen) = seen
    {
        seen.publish(handle as usize);
    }
    result
}

struct Evaluation {
    ring: &'static FrameRing,
    request: Request,
    /// Generated frames for each rendered one, and which of them this is.
    generated: u32,
    index: u32,
}

unsafe fn observe(handle: *const c_void, parameters: *const c_void) -> Option<Evaluation> {
    let ring = RING.load(Acquire).as_ref()?;
    if ring.wanted.load(Relaxed) != WANTED_DLSS || handle.is_null() {
        return None;
    }
    let parameters = Parameters::new(parameters)?;
    let mut request = match recall(handle as usize) {
        Some(request) => request,
        None => Request::infer(parameters)?,
    };
    let (mut generated, mut index) = (0, 0);
    match request.kind {
        SUPER_RESOLUTION | RAY_RECONSTRUCTION => {
            // With dynamic resolution the size of this frame, not of the feature.
            if let Some(size) = parameters.size(
                c"DLSS.Render.Subrect.Dimensions.Width",
                c"DLSS.Render.Subrect.Dimensions.Height",
            ) {
                request.render = size;
            }
        }
        FRAME_GENERATION => {
            // Not set by games from before multi frame generation: one frame.
            generated = parameters.get(c"DLSSG.MultiFrameCount").unwrap_or(1).max(1);
            index = parameters.get(c"DLSSG.MultiFrameIndex").unwrap_or(0);
            if generated > MAX_GENERATED {
                return None;
            }
        }
        _ => return None,
    }
    Some(Evaluation {
        ring,
        request,
        generated,
        index,
    })
}

/// The one feature that counts rendered frames, so that a second view (mirror, split screen) or frame
/// generation next to an upscaler counts nothing twice. Upscalers go first: they run once per frame.
struct Source {
    handle: AtomicUsize,
    upscaler: AtomicBool,
    time: AtomicI64,
    index: AtomicU32,
}

static SOURCE: Source = Source {
    handle: AtomicUsize::new(0),
    upscaler: AtomicBool::new(false),
    time: AtomicI64::new(0),
    index: AtomicU32::new(u32::MAX),
};

impl Source {
    fn is(&self, handle: usize, upscaler: bool, now: i64) -> bool {
        let current = self.handle.load(Acquire);
        if current != handle {
            let stale = now - self.time.load(Relaxed) > SOURCE_STALE_100NS;
            if !(stale || upscaler && !self.upscaler.load(Relaxed))
                || self
                    .handle
                    .compare_exchange(current, handle, AcqRel, Relaxed)
                    .is_err()
            {
                return false;
            }
            self.upscaler.store(upscaler, Relaxed);
            self.index.store(u32::MAX, Relaxed);
        }
        self.time.store(now, Relaxed);
        true
    }

    /// Whether a generated frame is the first one after a rendered frame.
    fn starts(&self, index: u32) -> bool {
        index <= self.index.swap(index, Relaxed)
    }
}

impl Evaluation {
    /// shortcut: the values are separate atomics, so a reader can see the width of one frame with the
    /// height of the next; a sequence number is needed if that ever shows.
    fn publish(&self, handle: usize) {
        let (block, request, now) = (&self.ring.dlss, &self.request, qpc_100ns());
        if request.kind == FRAME_GENERATION {
            block.generated.store(self.generated, Relaxed);
            block.frame_generation.store(now, Release);
            if SOURCE.is(handle, false, now) && SOURCE.starts(self.index) {
                block.rendered.fetch_add(1, Relaxed);
            }
            return;
        }
        if !SOURCE.is(handle, true, now) {
            return;
        }
        block.render_width.store(request.render.0, Relaxed);
        block.render_height.store(request.render.1, Relaxed);
        block.output_width.store(request.output.0, Relaxed);
        block.output_height.store(request.output.1, Relaxed);
        block.quality.store(request.quality, Relaxed);
        block.preset.store(request.preset, Relaxed);
        block.rendered.fetch_add(1, Relaxed);
        let time = if request.kind == SUPER_RESOLUTION {
            &block.super_resolution
        } else {
            &block.ray_reconstruction
        };
        time.store(now, Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::LibraryLoader::LoadLibraryW;
    use windows::core::HSTRING;

    /// Creates parameter objects with the installed driver's library, which needs no game and no GPU
    /// work, and reads them back as the detours do.
    #[test]
    #[ignore = "needs an NVIDIA driver"]
    fn the_driver_has_the_expected_layout() {
        let store = r"C:\Windows\System32\DriverStore\FileRepository";
        let library = std::fs::read_dir(store)
            .unwrap()
            .filter_map(|entry| Some(entry.ok()?.path().join("_nvngx.dll")))
            .find(|path| path.exists())
            .expect("no NVIDIA driver");
        unsafe {
            let module = LoadLibraryW(&HSTRING::from(library.as_path())).unwrap();
            install().unwrap();
            for api in ["D3D11", "D3D12", "VULKAN"] {
                let export = |name: &str| {
                    let name = format!("NVSDK_NGX_{api}_{name}\0");
                    GetProcAddress(module, PCSTR(name.as_ptr())).unwrap() as usize
                };
                type Allocate = unsafe extern "C" fn(*mut *const c_void) -> u32;
                type Set<T> = unsafe extern "C" fn(*const c_void, *const c_char, T);
                let allocate = std::mem::transmute::<usize, Allocate>(export("AllocateParameters"));
                let mut object = std::ptr::null();
                assert_eq!(allocate(&mut object), 1);
                let vtable = *object.cast::<*const usize>();
                let set_unsigned = std::mem::transmute::<usize, Set<u32>>(*vtable.add(4));
                let set_int = std::mem::transmute::<usize, Set<i32>>(*vtable.add(3));
                for (name, value) in [
                    (c"Width", 1280),
                    (c"Height", 720),
                    (c"OutWidth", 2560),
                    (c"OutHeight", 1440),
                    (c"DLSS.Hint.Render.Preset.Quality", 11),
                ] {
                    set_unsigned(object, name.as_ptr(), value);
                }
                set_int(object, c"PerfQualityValue".as_ptr(), 2);

                let parameters = Parameters::new(object).expect("vtable refused");
                assert_eq!(parameters.get(c"Missing"), None);
                let request = Request::infer(parameters).unwrap();
                assert_eq!(request.kind, SUPER_RESOLUTION);
                assert_eq!(request.render, (1280, 720));
                assert_eq!(request.output, (2560, 1440));
                assert_eq!((request.quality, request.preset), (3, 11));

                // Without a device the library refuses: the answer comes through the detour.
                let evaluate = std::mem::transmute::<usize, EvaluateFn>(export("EvaluateFeature"));
                let null = std::ptr::null_mut();
                assert!(!succeeded(evaluate(null, null, object, null)));
            }
        }
    }
}
