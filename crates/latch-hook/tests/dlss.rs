//! The DLSS detours in a program that loads a stand-in for `_nvngx.dll` late, as games do.
#![cfg(windows)]

use std::ffi::{CStr, c_char, c_void};
use std::path::Path;
use std::process::Command;
use std::ptr::null;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering::*};
use std::time::Duration;

use latch_hook::{FrameRing, WANTED_DLSS, WANTED_FRAMES, dlss_poll, qpc_100ns};
use windows::Win32::Foundation::HMODULE;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::core::{HSTRING, PCSTR};

const CONTEXT: usize = 0x1111;
const DEVICE: usize = 0x2222;
const CALLBACK: usize = 0x3333;
const SR: u32 = 1;
const FG: u32 = 11;
const RR: u32 = 13;

type Create = unsafe extern "C" fn(usize, u32, *const c_void, *mut *const c_void) -> u32;
type Create1 = unsafe extern "C" fn(usize, usize, u32, *const c_void, *mut *const c_void) -> u32;
type Evaluate = unsafe extern "C" fn(usize, *const c_void, *const c_void, usize) -> u32;
type Allocate = unsafe extern "C" fn(*mut *const c_void) -> u32;
type Set = unsafe extern "C" fn(*const c_void, *const c_char, u64) -> u32;

fn export(module: HMODULE, name: &CStr) -> usize {
    unsafe { GetProcAddress(module, PCSTR(name.as_ptr().cast())) }.expect("export") as usize
}

/// `T` is the type of the exported function.
fn function<T: Copy>(module: HMODULE, name: &CStr) -> T {
    assert_eq!(size_of::<T>(), size_of::<usize>());
    unsafe { std::mem::transmute_copy(&export(module, name)) }
}

fn parameters(module: HMODULE, values: &[(&CStr, u32)]) -> usize {
    let mut object = null();
    unsafe { function::<Allocate>(module, c"NVSDK_NGX_D3D12_AllocateParameters")(&mut object) };
    set(object as usize, values);
    object as usize
}

fn set(object: usize, values: &[(&CStr, u32)]) {
    for (name, value) in values {
        unsafe {
            let vtable = *(object as *const *const usize);
            let set = std::mem::transmute::<usize, Set>(*vtable.add(4));
            set(object as *const c_void, name.as_ptr(), *value as u64);
        }
    }
}

static FOREIGN_CALLS: AtomicU32 = AtomicU32::new(0);

extern "C" fn foreign() -> u32 {
    FOREIGN_CALLS.fetch_add(1, Relaxed);
    1
}

#[test]
fn dlss_requests_arrive_in_the_ring() {
    let ring: &'static FrameRing = Box::leak(Box::new(unsafe { std::mem::zeroed() }));
    let block = &ring.dlss;
    let size = |width: &AtomicU32, height: &AtomicU32| (width.load(Relaxed), height.load(Relaxed));
    std::thread::spawn(move || {
        loop {
            dlss_poll(ring);
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    ring.wanted.store(WANTED_DLSS, Release);
    std::thread::sleep(Duration::from_millis(50));

    // Not a Cargo target: `cargo test` does not build libraries for a test.
    let library = Path::new(env!("CARGO_TARGET_TMPDIR")).join("_nvngx.dll");
    let source = Path::new(env!("CARGO_MANIFEST_DIR")).join(r"tests\fake_nvngx\lib.rs");
    let built = Command::new("rustc")
        .args(["--edition=2024", "--crate-type=cdylib", "-o"])
        .args([&library, &source])
        .status();
    assert!(built.unwrap().success());

    ring.wanted.store(WANTED_FRAMES, Release);
    let module = unsafe { LoadLibraryW(&HSTRING::from(library.as_path())) }.unwrap();
    let code = export(module, c"NVSDK_NGX_D3D12_EvaluateFeature");
    let first_bytes = || unsafe { (code as *const [u8; 5]).read_volatile() };
    let untouched = first_bytes();

    let create = function::<Create>(module, c"NVSDK_NGX_D3D12_CreateFeature");
    let evaluate = function::<Evaluate>(module, c"NVSDK_NGX_D3D12_EvaluateFeature");
    let new_feature = |kind, object: usize| {
        let mut handle = null();
        let result = unsafe { create(CONTEXT, kind, object as *const c_void, &mut handle) };
        assert_eq!(result, 1);
        handle as usize
    };
    let run = move |handle: usize, object: usize| {
        let (handle, object) = (handle as *const c_void, object as *const c_void);
        assert_eq!(unsafe { evaluate(CONTEXT, handle, object, CALLBACK) }, 2);
    };

    let quality = parameters(
        module,
        &[
            (c"Width", 1706),
            (c"Height", 960),
            (c"OutWidth", 2560),
            (c"OutHeight", 1440),
            (c"PerfQualityValue", 2),
            (c"DLSS.Hint.Render.Preset.Quality", 11),
            (c"DLSS.Hint.Render.Preset.DLAA", 6),
        ],
    );
    let early = new_feature(SR, quality);

    // Not asked for: the library stays as it is.
    std::thread::sleep(Duration::from_millis(100));
    run(early, quality);
    assert_eq!(first_bytes(), untouched);
    assert_eq!(block.rendered.load(Relaxed), 0);

    ring.wanted.store(WANTED_DLSS, Release);
    for _ in 0..200 {
        if first_bytes() != untouched {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_ne!(first_bytes(), untouched, "not installed");
    std::thread::sleep(Duration::from_millis(50));

    // A feature from before the detours.
    run(early, quality);
    assert_eq!(size(&block.render_width, &block.render_height), (1706, 960));
    assert_eq!(
        size(&block.output_width, &block.output_height),
        (2560, 1440)
    );
    assert_eq!(size(&block.quality, &block.preset), (3, 11));
    assert_eq!(block.rendered.load(Relaxed), 1);
    assert!((qpc_100ns() - block.super_resolution.load(Relaxed)) < 10_000_000);

    // Upscaling and frame generation from two threads: rendered frames are counted once.
    let generation = parameters(module, &[(c"DLSSG.MultiFrameCount", 3)]);
    let generator = new_feature(FG, generation);
    let done = &AtomicBool::new(false);
    let evaluated = std::thread::scope(|scope| {
        let upscale = scope.spawn(move || {
            let mut count = 0;
            while !done.load(Acquire) {
                set(quality, &[(c"DLSS.Render.Subrect.Dimensions.Width", 1600)]);
                set(quality, &[(c"DLSS.Render.Subrect.Dimensions.Height", 900)]);
                run(early, quality);
                count += 1;
                std::thread::yield_now();
            }
            count
        });
        scope.spawn(move || {
            for _ in 0..2000 {
                for index in 1..=3 {
                    set(generation, &[(c"DLSSG.MultiFrameIndex", index)]);
                    run(generator, generation);
                }
            }
            done.store(true, Release);
        });
        upscale.join().unwrap()
    });
    assert_eq!(block.rendered.load(Relaxed), 1 + evaluated);
    assert_eq!(block.generated.load(Relaxed), 3);
    assert_ne!(block.frame_generation.load(Relaxed), 0);
    assert_eq!(size(&block.render_width, &block.render_height), (1600, 900));

    // Frame generation alone counts too, by its first generated frame.
    std::thread::sleep(Duration::from_millis(400));
    let before = block.rendered.load(Relaxed);
    for _ in 0..10 {
        for index in 1..=3 {
            set(generation, &[(c"DLSSG.MultiFrameIndex", index)]);
            run(generator, generation);
        }
    }
    assert_eq!(block.rendered.load(Relaxed), before + 10);

    // The other APIs, each through its own original.
    let denoised = parameters(
        module,
        &[
            (c"Width", 1920),
            (c"Height", 1080),
            (c"OutWidth", 1920),
            (c"OutHeight", 1080),
            (c"PerfQualityValue", 5),
            (c"RayReconstruction.Hint.Render.Preset.DLAA", 4),
        ],
    );
    let object = denoised as *const c_void;
    let mut handle = null();
    let result = unsafe {
        let create = function::<Create1>(module, c"NVSDK_NGX_VULKAN_CreateFeature1");
        create(DEVICE, CONTEXT, RR, object, &mut handle)
    };
    assert_eq!(result, 1);
    let result = unsafe {
        let evaluate = function::<Evaluate>(module, c"NVSDK_NGX_VULKAN_EvaluateFeature");
        evaluate(CONTEXT, handle, object, CALLBACK)
    };
    assert_eq!(result, 3);
    assert_ne!(block.ray_reconstruction.load(Relaxed), 0);
    assert_eq!(
        size(&block.output_width, &block.output_height),
        (1920, 1080)
    );
    assert_eq!(size(&block.quality, &block.preset), (6, 4));
    let result = unsafe {
        let create = function::<Create>(module, c"NVSDK_NGX_D3D11_CreateFeature");
        create(CONTEXT, SR, object, &mut handle);
        let evaluate = function::<Evaluate>(module, c"NVSDK_NGX_D3D11_EvaluateFeature");
        evaluate(CONTEXT, handle, object, CALLBACK)
    };
    assert_eq!(result, 1);

    // Failed calls, missing objects and objects of somebody else change nothing.
    let before = block.rendered.load(Relaxed);
    let foreign_table = [foreign as extern "C" fn() -> u32 as usize; 17];
    let foreign_object = [foreign_table.as_ptr() as usize; 2];
    unsafe {
        let handle = early as *const c_void;
        let quality = quality as *const c_void;
        assert_eq!(evaluate(0, handle, quality, CALLBACK), 0xbad0_0005);
        assert_eq!(evaluate(CONTEXT, null(), quality, CALLBACK), 0xbad0_0005);
        assert_eq!(evaluate(CONTEXT, handle, null(), CALLBACK), 2);
        let foreign = foreign_object.as_ptr().cast();
        assert_eq!(evaluate(CONTEXT, handle, foreign, CALLBACK), 2);
    }
    assert_eq!(FOREIGN_CALLS.load(Relaxed), 0);
    assert_eq!(block.rendered.load(Relaxed), before);

    // No longer asked for: the detours only pass calls on.
    ring.wanted.store(WANTED_FRAMES, Release);
    run(early, quality);
    assert_eq!(block.rendered.load(Relaxed), before);
    let wrong_entries = function::<extern "C" fn() -> u32>(module, c"fake_wrong_entries");
    assert_eq!(wrong_entries(), 0);
}
