//! Draws the pictures of another Latch process (performance monitor, status indicators) into the
//! game's back buffer, after the capture copy and before the original present.
//!
//! They arrive in shared memory (`Local\LatchMonitor-{pid}`) with an event for changes. A thread of
//! the hook (`serve`) uploads them with the `Painter` of the game's API and hands them to the thread
//! that presents, which only draws: it never waits, changes nothing of the game's state and keeps no
//! back buffer. Without a picture a present costs a few atomic loads.
#![allow(unsafe_op_in_unsafe_fn)]

mod d3d11;
mod d3d12;
pub(crate) mod gl;

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, AtomicU32, AtomicU64, Ordering, fence};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Foundation::{
    CloseHandle, E_NOINTERFACE, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0,
};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM_SRGB,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_R8G8B8A8_UNORM_SRGB, DXGI_FORMAT_R10G10B10A2_UNORM,
    DXGI_FORMAT_R16G16B16A16_FLOAT,
};
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_DEVICE_REMOVED, IDXGISwapChain};
use windows::Win32::System::Memory::{
    FILE_MAP_ALL_ACCESS, MapViewOfFile, OpenFileMappingW, UnmapViewOfFile,
};
use windows::Win32::System::Threading::{
    CreateEventW, INFINITE, OpenProcess, PROCESS_SYNCHRONIZE, SetEvent, WaitForMultipleObjects,
};
use windows::core::{HSTRING, Interface};

pub(crate) use d3d12::before_resize;

use crate::d3d11_hook::qpc_100ns;

pub const MONITOR_VERSION: u32 = 2;
/// The monitor and the status indicators, which can have different corners.
pub const MONITOR_PICTURES: usize = 2;
/// Room for the pixels (BGRA, premultiplied, tightly packed) behind the header: those of the first
/// visible picture, directly followed by those of the second.
pub const MONITOR_PIXEL_BYTES: usize = 8 << 20;

pub fn monitor_name(pid: u32) -> String {
    format!(r"Local\LatchMonitor-{pid}")
}

pub fn monitor_event_name(pid: u32) -> String {
    format!(r"Local\LatchMonitorEvent-{pid}")
}

#[repr(C)]
#[derive(Default)]
pub struct MonitorPicture {
    pub visible: AtomicU32,
    /// Another number whenever the pixels are others; the hook uploads them only then.
    pub change: AtomicU32,
    /// Top left corner in back buffer pixels.
    pub x: AtomicI32,
    pub y: AtomicI32,
    pub width: AtomicU32,
    pub height: AtomicU32,
}

/// Written by the monitor's process, except for the block of the hook.
#[repr(C)]
pub struct MonitorHeader {
    pub version: u32,
    /// The process that supplies the pictures; they go when it ends.
    pub owner: u32,
    /// Odd while the pictures or their pixels change.
    pub sequence: AtomicU32,
    pub pictures: [MonitorPicture; MONITOR_PICTURES],
    pub reserved: u32,

    /// Written by the hook.
    pub draws: AtomicU64,
    pub uploads: AtomicU32,
    pub error: AtomicU32,
    /// Render thread time spent here, 100 ns: sum and longest.
    pub draw_time: AtomicU64,
    pub draw_time_max: AtomicU64,
    pub format: AtomicU32,

    /// Written by the monitor's process: SDR white of an HDR display in nits, 0 = SDR display.
    /// Signal the event after a change.
    pub white_nits: AtomicU32,
    /// Nonzero: the game's 10-bit pictures are HDR10. DXGI cannot tell this from 10-bit SDR; the
    /// engine finds out by comparison (`hdr.rs`).
    pub hdr10: AtomicU32,
    pub reserved2: u32,
}

/// For an HDR10 game whose display does not tell its white.
const USUAL_WHITE_NITS: u32 = 203;
/// Linear 1.0 of scRGB, white of an SDR display.
const SCRGB_NITS: u32 = 80;

/// How the target's pixels are to be written.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Coding {
    Srgb,
    /// Linear light, with white at so many nits.
    Scrgb(u32),
    Hdr10(u32),
}

impl Coding {
    pub fn new(format: DXGI_FORMAT, white_nits: u32, hdr10: bool) -> Option<Self> {
        match format {
            DXGI_FORMAT_R8G8B8A8_UNORM
            | DXGI_FORMAT_B8G8R8A8_UNORM
            | DXGI_FORMAT_R8G8B8A8_UNORM_SRGB
            | DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => Some(Self::Srgb),
            DXGI_FORMAT_R10G10B10A2_UNORM if hdr10 => Some(Self::hdr10(white_nits)),
            DXGI_FORMAT_R10G10B10A2_UNORM => Some(Self::Srgb),
            DXGI_FORMAT_R16G16B16A16_FLOAT => Some(Self::Scrgb(white(white_nits, SCRGB_NITS))),
            _ => None,
        }
    }

    pub fn hdr10(white_nits: u32) -> Self {
        Self::Hdr10(white(white_nits, USUAL_WHITE_NITS))
    }
}

fn white(nits: u32, unknown: u32) -> u32 {
    match nits {
        0 => unknown,
        nits => nits.clamp(SCRGB_NITS, 1000),
    }
}

/// Drawing with one graphics API. `build` and `upload` run on the hook's thread, everything else on
/// the thread that presents, so what they make must be usable from both, and is dropped on either.
pub trait Painter: 'static {
    /// Device and format to draw on.
    type Target;
    /// What stays the same between pictures on one target.
    type Pipeline;
    /// The pixels of one picture.
    type Image: Clone + PartialEq;

    /// `None`: no way to draw on this target.
    fn coding(target: &Self::Target, white_nits: u32, hdr10: bool) -> Option<Coding>;
    /// # Safety
    /// The target's device exists.
    unsafe fn build(target: &Self::Target, coding: Coding) -> Result<Self::Pipeline, u32>;
    /// The pixels must be ready for drawing on return.
    /// # Safety
    /// The pipeline's device exists.
    unsafe fn upload(
        pipeline: &Self::Pipeline,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> Result<Self::Image, u32>;
    /// The GPU is done with what was drawn up to `last_use`. For APIs that do not keep things alive
    /// for the GPU themselves.
    fn idle(_pipeline: &Self::Pipeline, _last_use: u64) -> bool {
        true
    }
}

#[derive(Clone, PartialEq)]
pub struct Image<I> {
    pub image: I,
    change: u32,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

pub type Images<I> = [Option<Image<I>>; MONITOR_PICTURES];

/// Names a target: device and format.
pub type Key = (u64, u32);

/// What is drawn over one frame.
pub struct Picture<P: Painter> {
    key: Key,
    pub pipeline: Arc<P::Pipeline>,
    pub images: Images<P::Image>,
    /// Set by the drawing, for `Painter::idle`.
    pub last_use: u64,
}

/// The side of the thread that presents.
pub struct Render<P: Painter> {
    picture: Option<Picture<P>>,
    /// No longer drawn, but the GPU may still use them.
    retired: Vec<Picture<P>>,
    /// The target last asked for, so each is asked for once.
    requested: Option<Key>,
    /// `HIDDEN` when `picture` was taken.
    hidden: u32,
}

/// Where the pictures of one API pass from the hook's thread to the one that presents.
pub struct Stage<P: Painter> {
    /// Hand-over that never waits: the newest replaces one that was not taken.
    new: AtomicPtr<Picture<P>>,
    /// Out of use. The hook's thread frees them, which can take half a millisecond.
    old: Mutex<Vec<Picture<P>>>,
    /// Only contended by a game that presents on two threads.
    render: Mutex<Render<P>>,
    /// `render` has references to drop when `ACTIVE` ends.
    holding: AtomicBool,
}

// See `Painter`: everything in it can be used from both threads.
unsafe impl<P: Painter> Send for Picture<P> {}

struct Signal(HANDLE);
unsafe impl Send for Signal {}
unsafe impl Sync for Signal {}

static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Counts how often the pictures were hidden: what the render side has from before is out of date,
/// even if they are back before its next present.
static HIDDEN: AtomicU32 = AtomicU32::new(0);
static CHANGED: OnceLock<Signal> = OnceLock::new();
static HEADER: AtomicPtr<MonitorHeader> = AtomicPtr::new(std::ptr::null_mut());
static NEW_REQUEST: AtomicPtr<Box<dyn Supply>> = AtomicPtr::new(std::ptr::null_mut());
/// The current target; only the hook's thread uses it, `withdraw` takes it away.
static SUPPLIER: Mutex<Option<Box<Box<dyn Supply>>>> = Mutex::new(None);

impl<P: Painter> Default for Stage<P> {
    fn default() -> Self {
        Self::new()
    }
}

impl<P: Painter> Stage<P> {
    pub const fn new() -> Self {
        Self {
            new: AtomicPtr::new(std::ptr::null_mut()),
            old: Mutex::new(Vec::new()),
            render: Mutex::new(Render {
                picture: None,
                retired: Vec::new(),
                requested: None,
                hidden: 0,
            }),
            holding: AtomicBool::new(false),
        }
    }

    /// Draws over the frame that is about to be presented. `draw` returns false if it had nothing to
    /// draw with yet; `start`: when the work for this began.
    pub fn present(&self, start: i64, draw: impl FnOnce(&mut Render<P>) -> Result<bool, u32>) {
        let Ok(mut render) = self.render.try_lock() else {
            return;
        };
        self.holding.store(true, Ordering::Relaxed);
        let hidden = HIDDEN.load(Ordering::Acquire);
        if render.hidden != hidden {
            render.forget();
            render.hidden = hidden;
        }
        if let Some(picture) = take(&self.new) {
            render.retire();
            render.picture = Some(*picture);
        }
        if !render.retired.is_empty()
            && let Ok(mut old) = self.old.try_lock()
        {
            old.extend(render.take_idle());
        }
        match draw(&mut render) {
            Ok(true) => {
                if let Some(header) = header() {
                    let time = (qpc_100ns() - start) as u64;
                    header.draws.fetch_add(1, Ordering::Relaxed);
                    header.draw_time.fetch_add(time, Ordering::Relaxed);
                    header.draw_time_max.fetch_max(time, Ordering::Relaxed);
                }
            }
            Ok(false) => {}
            Err(code) => report(code),
        }
    }

    /// After the monitor went: gives up the references to the game's device.
    pub fn release(&self) {
        if !self.holding.load(Ordering::Relaxed) {
            return;
        }
        if let Ok(mut render) = self.render.try_lock() {
            render.forget();
            drop(render.take_idle());
            self.free_old();
            self.holding
                .store(!render.retired.is_empty(), Ordering::Relaxed);
        }
    }

    /// Every picture that the GPU may still use. Not for a present: it can wait for one.
    pub fn each(&self, visit: impl FnMut(&Picture<P>)) {
        if let Ok(render) = self.render.lock() {
            render.picture.iter().chain(&render.retired).for_each(visit);
        }
    }

    /// For a device or target that is about to go. Not for a present, as `each`.
    pub fn reset(&self) {
        if let Ok(mut render) = self.render.lock() {
            render.forget();
            drop(render.take_idle());
            self.free_old();
        }
    }

    fn free_old(&self) {
        if let Ok(mut old) = self.old.lock() {
            old.clear();
        }
    }
}

impl<P: Painter> Render<P> {
    /// The picture for this target. If there is none, asks the hook's thread for it.
    pub fn picture(
        &mut self,
        stage: &'static Stage<P>,
        key: Key,
        target: impl FnOnce() -> P::Target,
    ) -> Option<&mut Picture<P>> {
        if self.picture.as_ref().is_none_or(|old| old.key != key) {
            self.retire();
            if self.requested != Some(key) {
                self.requested = Some(key);
                if let Some(header) = header() {
                    header.format.store(key.1, Ordering::Relaxed);
                }
                let supplier = Supplier {
                    stage,
                    key,
                    target: target(),
                    pipeline: None,
                    images: Default::default(),
                };
                put(&NEW_REQUEST, Box::new(supplier) as Box<dyn Supply>);
                if let Some(changed) = CHANGED.get() {
                    unsafe {
                        let _ = SetEvent(changed.0);
                    }
                }
            }
        }
        self.picture.as_mut()
    }

    fn retire(&mut self) {
        self.retired.extend(self.picture.take());
    }

    fn forget(&mut self) {
        self.retire();
        self.requested = None;
    }

    fn take_idle(&mut self) -> Vec<Picture<P>> {
        let idle = |old: &Picture<P>| P::idle(&old.pipeline, old.last_use);
        let (idle, busy) = std::mem::take(&mut self.retired)
            .into_iter()
            .partition(idle);
        self.retired = busy;
        idle
    }
}

/// The hook thread's side of a target.
trait Supply: Send {
    /// Hands over the pictures as they are now.
    unsafe fn supply(&mut self, header: &MonitorHeader, pixels: &mut Vec<u8>) -> Result<(), u32>;
}

struct Supplier<P: Painter> {
    stage: &'static Stage<P>,
    key: Key,
    target: P::Target,
    pipeline: Option<(Coding, Arc<P::Pipeline>)>,
    images: Images<P::Image>,
}

// See `Painter`.
unsafe impl<P: Painter> Send for Supplier<P> {}

impl<P: Painter> Supply for Supplier<P> {
    unsafe fn supply(&mut self, header: &MonitorHeader, pixels: &mut Vec<u8>) -> Result<(), u32> {
        self.stage.free_old();
        let white = header.white_nits.load(Ordering::Relaxed);
        let hdr10 = header.hdr10.load(Ordering::Relaxed) != 0;
        let coding = P::coding(&self.target, white, hdr10).ok_or(0xE000_0014u32)?;
        let pipeline = match &self.pipeline {
            Some((old, pipeline)) if *old == coding => pipeline.clone(),
            _ => {
                let new = Arc::new(P::build(&self.target, coding)?);
                self.pipeline = Some((coding, new.clone()));
                self.images = Default::default();
                new
            }
        };
        let new = load(header, &self.images, pixels, |width, height, pixels| {
            header.uploads.fetch_add(1, Ordering::Relaxed);
            P::upload(&pipeline, width, height, pixels)
        })?;
        // `None`: the picture was changing; its writer signals again.
        if let Some(images) = new.filter(|new| *new != self.images) {
            self.images = images.clone();
            put(
                &self.stage.new,
                Picture {
                    key: self.key,
                    pipeline,
                    images,
                    last_use: 0,
                },
            );
        }
        Ok(())
    }
}

impl<P: Painter> Drop for Supplier<P> {
    fn drop(&mut self) {
        drop(take(&self.stage.new));
    }
}

fn put<T>(place: &AtomicPtr<T>, value: T) {
    drop(swap(place, Box::into_raw(Box::new(value))));
}

fn take<T>(place: &AtomicPtr<T>) -> Option<Box<T>> {
    if place.load(Ordering::Relaxed).is_null() {
        return None;
    }
    swap(place, std::ptr::null_mut())
}

fn swap<T>(place: &AtomicPtr<T>, value: *mut T) -> Option<Box<T>> {
    let old = place.swap(value, Ordering::AcqRel);
    (!old.is_null()).then(|| unsafe { Box::from_raw(old) })
}

fn header() -> Option<&'static MonitorHeader> {
    // The view is never unmapped.
    unsafe { HEADER.load(Ordering::Acquire).as_ref() }
}

fn report(code: u32) {
    if let Some(header) = header() {
        header.error.store(code, Ordering::Relaxed);
    }
}

/// The hook's own thread: sleeps until the monitor's process or the render thread signals.
/// # Safety
/// Only one thread may do this, and the module must stay loaded.
pub unsafe fn serve() {
    let pid = std::process::id();
    let Ok(event) = CreateEventW(None, false, false, &HSTRING::from(monitor_event_name(pid)))
    else {
        return;
    };
    // The hook and the Vulkan layer in one process: the first one draws.
    if GetLastError() == ERROR_ALREADY_EXISTS {
        let _ = CloseHandle(event);
        return;
    }
    let _ = CHANGED.set(Signal(event));
    let mut owner = (0u32, HANDLE::default());
    let mut pixels = Vec::new();
    loop {
        let handles = [event, owner.1];
        let count = if owner.1.is_invalid() { 1 } else { 2 };
        let woke = WaitForMultipleObjects(&handles[..count], false, INFINITE);
        if woke.0 == WAIT_OBJECT_0.0 + 1 {
            let _ = CloseHandle(owner.1);
            owner = (0, HANDLE::default());
            hide();
            continue;
        } else if woke != WAIT_OBJECT_0 {
            hide();
            return;
        }
        let Some(header) = open_header(pid) else {
            continue;
        };
        if header.owner != owner.0 {
            if !owner.1.is_invalid() {
                let _ = CloseHandle(owner.1);
            }
            owner = match OpenProcess(PROCESS_SYNCHRONIZE, false, header.owner) {
                Ok(handle) => (header.owner, handle),
                Err(_) => (0, HANDLE::default()),
            };
        }
        let visible = |picture: &MonitorPicture| picture.visible.load(Ordering::Acquire) != 0;
        if owner.1.is_invalid() || !header.pictures.iter().any(visible) {
            hide();
            continue;
        }
        ACTIVE.store(true, Ordering::Release);
        let Ok(mut supplier) = SUPPLIER.lock() else {
            return;
        };
        if let Some(request) = take(&NEW_REQUEST) {
            *supplier = Some(request);
        }
        // Without one the next present tells the device and format.
        if let Some(supplier) = &mut *supplier
            && let Err(code) = supplier.supply(header, &mut pixels)
        {
            report(code);
        }
    }
}

/// Do not keep a device alive that the game may want to end. The thread that presents drops its
/// references with the next present.
fn hide() {
    if let Ok(mut supplier) = SUPPLIER.lock() {
        drop(take(&NEW_REQUEST));
        *supplier = None;
    }
    HIDDEN.fetch_add(1, Ordering::Release);
    ACTIVE.store(false, Ordering::Release);
}

/// The D3D device is lost: gives up everything that refers to it.
pub(crate) fn device_lost() {
    // First: a present that is drawing can still ask the hook's thread for a picture.
    d3d11::STAGE.reset();
    d3d12::STAGE.reset();
    withdraw();
}

#[link(name = "ntdll", kind = "raw-dylib")]
unsafe extern "system" {
    fn RtlDllShutdownInProgress() -> u8;
}

/// For an API whose objects must not outlive the game's device: waits until the hook's thread has let
/// go of it. Not for a present, unless the device is lost.
pub fn withdraw() {
    // At the end of a process the hook's thread may be gone in the middle of its work.
    while unsafe { RtlDllShutdownInProgress() } == 0 {
        if let Ok(mut supplier) = SUPPLIER.try_lock() {
            drop(take(&NEW_REQUEST));
            *supplier = None;
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
}

unsafe fn open_header(pid: u32) -> Option<&'static MonitorHeader> {
    if let Some(header) = header() {
        return Some(header);
    }
    let name = HSTRING::from(monitor_name(pid));
    // The hook's handle keeps the name, so later processes of the monitor open the same mapping.
    let mapping = OpenFileMappingW(FILE_MAP_ALL_ACCESS.0, false, &name).ok()?;
    let size = std::mem::size_of::<MonitorHeader>() + MONITOR_PIXEL_BYTES;
    let view = MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, size);
    let header = view.Value.cast::<MonitorHeader>();
    if header.is_null() || (*header).version != MONITOR_VERSION {
        if !header.is_null() {
            let _ = UnmapViewOfFile(view);
        }
        let _ = CloseHandle(mapping);
        return None;
    }
    HEADER.store(header, Ordering::Release);
    Some(&*header)
}

fn pixel_bytes(width: u32, height: u32) -> Option<usize> {
    let bytes = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    (1..=MONITOR_PIXEL_BYTES).contains(&bytes).then_some(bytes)
}

/// The pictures as they are now, with those of `old` that have not changed. `None` while they change.
unsafe fn load<I: Clone>(
    header: &MonitorHeader,
    old: &Images<I>,
    pixels: &mut Vec<u8>,
    upload: impl Fn(u32, u32, &[u8]) -> Result<I, u32>,
) -> Result<Option<Images<I>>, u32> {
    const REFUSED: u32 = 0xE000_0011;
    struct Place {
        change: u32,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        /// In `pixels`, if it has to be uploaded.
        copy: Option<usize>,
    }
    let before = header.sequence.load(Ordering::Acquire);
    if before % 2 != 0 {
        return Ok(None);
    }
    let source = std::ptr::from_ref(header).add(1).cast::<u8>();
    let mut offset = 0usize;
    let mut places = [const { None }; MONITOR_PICTURES];
    pixels.clear();
    for ((picture, old), place) in header.pictures.iter().zip(old).zip(&mut places) {
        if picture.visible.load(Ordering::Relaxed) == 0 {
            continue;
        }
        let change = picture.change.load(Ordering::Relaxed);
        let width = picture.width.load(Ordering::Relaxed);
        let height = picture.height.load(Ordering::Relaxed);
        let bytes = pixel_bytes(width, height).ok_or(REFUSED)?;
        let end = offset
            .checked_add(bytes)
            .filter(|end| *end <= MONITOR_PIXEL_BYTES)
            .ok_or(REFUSED)?;
        let same = old
            .as_ref()
            .is_some_and(|old| (old.change, old.width, old.height) == (change, width, height));
        let copy = (!same).then(|| {
            let start = pixels.len();
            pixels.extend_from_slice(std::slice::from_raw_parts(source.add(offset), bytes));
            start
        });
        *place = Some(Place {
            change,
            x: picture.x.load(Ordering::Relaxed),
            y: picture.y.load(Ordering::Relaxed),
            width,
            height,
            copy,
        });
        offset = end;
    }
    fence(Ordering::Acquire);
    if header.sequence.load(Ordering::Relaxed) != before {
        return Ok(None);
    }
    let mut images = <[Option<Image<I>>; MONITOR_PICTURES]>::default();
    for ((place, old), new) in places.into_iter().zip(old).zip(&mut images) {
        let Some(place) = place else {
            continue;
        };
        let image = match (place.copy, old) {
            (None, Some(old)) => old.image.clone(),
            (copy, _) => {
                let start = copy.ok_or(REFUSED)?;
                let bytes = pixel_bytes(place.width, place.height).ok_or(REFUSED)?;
                upload(place.width, place.height, &pixels[start..start + bytes])?
            }
        };
        *new = Some(Image {
            image,
            change: place.change,
            x: place.x,
            y: place.y,
            width: place.width,
            height: place.height,
        });
    }
    Ok(Some(images))
}

fn code(error: windows::core::Error) -> u32 {
    error.code().0 as u32
}

/// A picture is supplied, whether or not it is on screen yet.
pub fn active() -> bool {
    ACTIVE.load(Ordering::Acquire)
}

/// Called on the game's render thread for every Present; `main`: of the main swapchain. Returns
/// whether the frame has the picture now.
pub(crate) unsafe fn on_present(this: *mut c_void, main: bool) -> bool {
    if !active() {
        d3d11::STAGE.release();
        d3d12::STAGE.release();
        return false;
    }
    if !main {
        return false;
    }
    let start = qpc_100ns();
    let Some(swapchain) = IDXGISwapChain::from_raw_borrowed(&this) else {
        return false;
    };
    let mut drawn = Ok(false);
    let mut note = |result| {
        drawn = result;
        result
    };
    match swapchain.GetBuffer::<ID3D11Texture2D>(0) {
        Ok(target) => d3d11::STAGE.present(start, |render| note(d3d11::draw(render, &target))),
        // D3D12 swapchains have no such buffer.
        Err(error) if error.code() == E_NOINTERFACE => {
            d3d12::STAGE.present(start, |render| note(d3d12::draw(render, swapchain)));
        }
        Err(error) => report(code(error)),
    }
    if drawn == Err(DXGI_ERROR_DEVICE_REMOVED.0 as u32) {
        crate::d3d12_hook::device_lost();
    }
    drawn == Ok(true)
}

/// A plain view of an sRGB buffer: blended in sRGB codes, the panel looks the same as over any other
/// SDR game.
fn view_format(format: DXGI_FORMAT) -> Option<DXGI_FORMAT> {
    match format {
        DXGI_FORMAT_R8G8B8A8_UNORM_SRGB => Some(DXGI_FORMAT_R8G8B8A8_UNORM),
        DXGI_FORMAT_B8G8R8A8_UNORM_SRGB => Some(DXGI_FORMAT_B8G8R8A8_UNORM),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coding_of_targets() {
        let ten = DXGI_FORMAT_R10G10B10A2_UNORM;
        let deep = DXGI_FORMAT_R16G16B16A16_FLOAT;
        assert_eq!(Coding::new(ten, 240, false), Some(Coding::Srgb));
        assert_eq!(Coding::new(ten, 240, true), Some(Coding::Hdr10(240)));
        assert_eq!(Coding::new(ten, 0, true), Some(Coding::Hdr10(203)));
        assert_eq!(Coding::new(deep, 0, false), Some(Coding::Scrgb(80)));
        assert_eq!(Coding::new(deep, 240, false), Some(Coding::Scrgb(240)));
        assert_eq!(Coding::new(DXGI_FORMAT(0), 0, false), None);
    }

    #[test]
    fn only_changed_pictures_are_uploaded() {
        unsafe {
            let mut block = vec![0u64; (size_of::<MonitorHeader>() + MONITOR_PIXEL_BYTES) / 8];
            let header = &mut *block.as_mut_ptr().cast::<MonitorHeader>();
            for picture in &mut header.pictures {
                *picture = MonitorPicture {
                    visible: 1.into(),
                    width: 8.into(),
                    height: 4.into(),
                    ..Default::default()
                };
            }
            let (count, serial) = (std::cell::Cell::new(0), std::cell::Cell::new(0));
            let load = |header: &MonitorHeader, old: &Images<u32>| {
                count.set(0);
                let new = super::load(header, old, &mut Vec::new(), |width, height, pixels| {
                    assert_eq!(pixels.len() as u32, width * height * 4);
                    count.set(count.get() + 1);
                    Ok(serial.replace(serial.get() + 1))
                });
                (new, count.get())
            };
            let (first, uploads) = load(header, &Images::default());
            let first = first.unwrap().unwrap();
            assert_eq!(uploads, 2);
            let (second, uploads) = load(header, &first);
            assert!(second.unwrap().unwrap() == first && uploads == 0);

            header.pictures[1].change = 1.into();
            header.pictures[0].x = 5.into();
            let (third, uploads) = load(header, &first);
            let third = third.unwrap().unwrap();
            assert_eq!(uploads, 1);
            assert!(third[0].as_ref().unwrap().image == first[0].as_ref().unwrap().image);
            assert_eq!(third[0].as_ref().unwrap().x, 5);

            header.pictures[0].visible = 0.into();
            let (one, uploads) = load(header, &third);
            assert!(one.unwrap().unwrap()[0].is_none() && uploads == 0);

            // Together too large, and sizes whose product overflows.
            header.pictures[0].visible = 1.into();
            (header.pictures[0].width, header.pictures[0].height) = (2048.into(), 1024.into());
            assert!(load(header, &third).0.is_err());
            (header.pictures[0].width, header.pictures[0].height) =
                (u32::MAX.into(), u32::MAX.into());
            assert!(load(header, &third).0.is_err());
            header.sequence = 1.into();
            assert!(load(header, &third).0.is_ok_and(|images| images.is_none()));
        }
    }
}
