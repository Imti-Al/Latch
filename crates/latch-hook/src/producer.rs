//! Producer-side control block and slot protocol shared by the DXGI hook and Vulkan layer.

use std::sync::atomic::Ordering;

use latch_shared::FramePacer;
use windows::Win32::Foundation::{HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::Graphics::Direct3D11::ID3D11Device;
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MapViewOfFile, PAGE_READWRITE,
};
use windows::Win32::System::Threading::{CreateEventW, SetEvent};
use windows::core::HSTRING;

use crate::d3d11_hook::{SharedControl, control_name, event_name};

pub fn vulkan_request_name(pid: u32) -> String {
    format!(r"Local\LatchVulkanRequest-{pid}")
}

/// Exists while the Vulkan layer knows that no Vulkan instance of the process can present.
pub fn vulkan_offscreen_name(pid: u32) -> String {
    format!(r"Local\LatchVulkanOffscreen-{pid}")
}

use crate::{ABI_VERSION, ProducerSharedTexture, SlotState, create_shared_texture_stepped};

pub struct ProducerSession {
    control: *mut SharedControl,
    event: HANDLE,
}

unsafe impl Send for ProducerSession {}
unsafe impl Sync for ProducerSession {}

impl ProducerSession {
    pub fn open() -> Result<Self, String> {
        unsafe {
            let pid = std::process::id();
            let event = CreateEventW(None, false, false, &HSTRING::from(event_name(pid)))
                .map_err(|error| error.to_string())?;
            let mapping = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                std::mem::size_of::<SharedControl>() as u32,
                &HSTRING::from(control_name(pid)),
            )
            .map_err(|error| error.to_string())?;
            let view = MapViewOfFile(
                mapping,
                FILE_MAP_ALL_ACCESS,
                0,
                0,
                std::mem::size_of::<SharedControl>(),
            );
            if view.Value.is_null() {
                return Err("MapViewOfFile failed".into());
            }
            // The mapping and event live for the process lifetime, like the DXGI hook's session.
            let control = view.Value.cast::<SharedControl>();
            (*control).abi_version = ABI_VERSION;
            Ok(Self { control, event })
        }
    }

    pub fn control(&self) -> *mut SharedControl {
        self.control
    }

    pub fn event(&self) -> HANDLE {
        self.event
    }

    pub fn fault(&self, code: u32) {
        unsafe {
            (*self.control)
                .faults_counter()
                .fetch_add(1, Ordering::Relaxed);
            (*self.control)
                .last_error_code()
                .store(code, Ordering::Release);
            let _ = SetEvent(self.event);
        }
    }
}

/// The common engine-stop check and fixed-rate admission used by every producer.
// shortcut: fixed 60 fps; make it engine-configurable through SharedControl with profiles.
pub fn select_frame(
    control: &SharedControl,
    pacer: &mut Option<FramePacer>,
    now: i64,
) -> Option<i64> {
    if control.stop_flag().load(Ordering::Acquire) != 0 {
        return None;
    }
    pacer
        .get_or_insert_with(|| FramePacer::new(60, now))
        .select_grid(now)
}

/// Claim a free descriptor. The caller owns Writing until it publishes or returns it to Free.
pub fn claim_slot(control: &SharedControl) -> Result<Option<usize>, u32> {
    if let Some(index) =
        (0..2).find(|&index| control.slots[index].transition(SlotState::Free, SlotState::Writing))
    {
        return Ok(Some(index));
    }
    if control
        .slots
        .iter()
        .any(|slot| slot.current_state() == SlotState::Faulted)
    {
        return Err(0xE000_0005);
    }
    control.dropped_counter().fetch_add(1, Ordering::Relaxed);
    Ok(None)
}

/// Create and describe a new two-slot generation on an existing D3D11 device.
pub fn create_slots(
    generation: u64,
    control: &mut SharedControl,
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<[ProducerSharedTexture; 2], u32> {
    let mut create = || {
        create_shared_texture_stepped(device, width, height, format).map_err(|(step, error)| {
            control.last_step = step;
            error.code().0 as u32
        })
    };
    let slots = [create()?, create()?];
    describe_slots(
        generation,
        control,
        [&slots[0], &slots[1]],
        width,
        height,
        format,
    );
    Ok(slots)
}

/// Announce two textures to the engine as the slots of a new generation.
pub fn describe_slots(
    generation: u64,
    control: &mut SharedControl,
    slots: [&ProducerSharedTexture; 2],
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) {
    for (descriptor, shared) in control.slots.iter_mut().zip(slots) {
        descriptor.set_state(SlotState::Writing);
        descriptor.width = width;
        descriptor.height = height;
        descriptor.dxgi_format = format.0 as u32;
        descriptor.source_handle = shared.handle.0 as u64;
        descriptor.sequence = 0;
        descriptor.timestamp_100ns = 0;
        descriptor
            .generation_atomic()
            .store(generation, Ordering::Release);
        descriptor.set_state(SlotState::Free);
    }
}

/// Publish after the GPU release has been queued, then wake the engine consumer.
pub fn publish_slot(
    control: &mut SharedControl,
    event: HANDLE,
    index: usize,
    sequence: &mut u64,
    timestamp_100ns: i64,
) {
    let descriptor = &mut control.slots[index];
    descriptor.sequence = *sequence;
    descriptor.timestamp_100ns = timestamp_100ns;
    descriptor.set_state(SlotState::Ready);
    *sequence += 1;
    unsafe {
        let _ = SetEvent(event);
    }
}
