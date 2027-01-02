//! Stands in for `_nvngx.dll` in `tests/dlss.rs`: the same exports, and parameter objects with the
//! entry order of the real ones. Every export checks that its arguments arrived unchanged.

use std::collections::HashMap;
use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};

const SUCCESS: u32 = 1;
const FAILURE: u32 = 0xbad0_0000;
const CONTEXT: usize = 0x1111;
const DEVICE: usize = 0x2222;
const CALLBACK: usize = 0x3333;

#[repr(C)]
struct Parameters {
    vtable: &'static Vtable,
    values: Mutex<HashMap<CString, u64>>,
}

type Entry = unsafe extern "C" fn(*const Parameters, *const c_char, *mut c_void) -> u32;

#[repr(C)]
struct Vtable([Entry; 17]);

unsafe extern "C" fn set(
    object: *const Parameters,
    name: *const c_char,
    value: *mut c_void,
) -> u32 {
    let (object, name) = unsafe { (&*object, CStr::from_ptr(name)) };
    let mut values = object.values.lock().unwrap();
    values.insert(name.to_owned(), value as u64 & 0xffff_ffff);
    SUCCESS
}

unsafe extern "C" fn get(object: *const Parameters, name: *const c_char, out: *mut c_void) -> u32 {
    let (object, name) = unsafe { (&*object, CStr::from_ptr(name)) };
    match object.values.lock().unwrap().get(name) {
        Some(value) => {
            unsafe { out.cast::<u32>().write(*value as u32) };
            SUCCESS
        }
        None => FAILURE | 0x10,
    }
}

static WRONG_ENTRY: AtomicU32 = AtomicU32::new(0);

unsafe extern "C" fn other(_: *const Parameters, _: *const c_char, _: *mut c_void) -> u32 {
    WRONG_ENTRY.fetch_add(1, Ordering::Relaxed);
    FAILURE
}

/// Only what the hook and the test use: `Set(unsigned int)` is entry 4, `Get(unsigned int *)` 12.
static VTABLE: Vtable = {
    let mut entries: [Entry; 17] = [other; 17];
    entries[4] = set;
    entries[12] = get;
    Vtable(entries)
};

#[unsafe(no_mangle)]
unsafe extern "C" fn NVSDK_NGX_D3D12_AllocateParameters(out: *mut *const c_void) -> u32 {
    let object = Box::leak(Box::new(Parameters {
        vtable: &VTABLE,
        values: Mutex::default(),
    }));
    unsafe { out.write(std::ptr::from_ref(object).cast()) };
    SUCCESS
}

/// Calls of a method that the hook must not use.
#[unsafe(no_mangle)]
extern "C" fn fake_wrong_entries() -> u32 {
    WRONG_ENTRY.load(Ordering::Relaxed)
}

fn create(context: usize, out: *mut *const c_void) -> u32 {
    if context != CONTEXT || out.is_null() {
        return FAILURE | 5;
    }
    unsafe { out.write(std::ptr::from_ref(Box::leak(Box::new(0u32))).cast()) };
    SUCCESS
}

/// The numbers returned for good calls differ by export, to see that each reaches its own original.
fn evaluate(context: usize, handle: *const c_void, callback: usize, result: u32) -> u32 {
    if context != CONTEXT || handle.is_null() || callback != CALLBACK {
        return FAILURE | 5;
    }
    result
}

macro_rules! exports {
    ($create:ident, $evaluate:ident, $result:literal) => {
        #[unsafe(no_mangle)]
        unsafe extern "C" fn $create(
            context: usize,
            _feature: u32,
            _parameters: *const c_void,
            out: *mut *const c_void,
        ) -> u32 {
            create(context, out)
        }

        #[unsafe(no_mangle)]
        unsafe extern "C" fn $evaluate(
            context: usize,
            handle: *const c_void,
            _parameters: *const c_void,
            callback: usize,
        ) -> u32 {
            evaluate(context, handle, callback, $result)
        }
    };
}

exports!(
    NVSDK_NGX_D3D11_CreateFeature,
    NVSDK_NGX_D3D11_EvaluateFeature,
    1
);
exports!(
    NVSDK_NGX_D3D12_CreateFeature,
    NVSDK_NGX_D3D12_EvaluateFeature,
    2
);
exports!(
    NVSDK_NGX_VULKAN_CreateFeature,
    NVSDK_NGX_VULKAN_EvaluateFeature,
    3
);

#[unsafe(no_mangle)]
unsafe extern "C" fn NVSDK_NGX_VULKAN_CreateFeature1(
    device: usize,
    context: usize,
    _feature: u32,
    _parameters: *const c_void,
    out: *mut *const c_void,
) -> u32 {
    if device != DEVICE {
        return FAILURE | 5;
    }
    create(context, out)
}
