use std::collections::VecDeque;
use std::ffi::{CStr, c_void};
use std::ptr::null_mut;
use std::slice;

use latch_shared::VideoCodec;
use mini_nvcodec::guids::{
    NV_ENC_AV1_PROFILE_MAIN_GUID, NV_ENC_CODEC_AV1_GUID, NV_ENC_CODEC_H264_GUID,
    NV_ENC_CODEC_HEVC_GUID, NV_ENC_H264_PROFILE_HIGH_GUID, NV_ENC_HEVC_PROFILE_MAIN_GUID,
    NV_ENC_HEVC_PROFILE_MAIN10_GUID, NV_ENC_PRESET_P4_GUID,
};
use mini_nvcodec::nvenc_sys::*;
use mini_nvcodec::{API_VERSION_LADDER, NvencApi, NvencApiVersion, require_nvenc};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_NV12, DXGI_FORMAT_P010, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::DXGI_RESOURCE_PRIORITY_MAXIMUM;
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{Interface, PCWSTR};

use crate::gpu::D3d11;
use crate::replay::{EncodedPacket, PacketKind, PacketMeta};

/// In-flight frames. The video thread submits frame N and only blocks when slot N % RING is still
/// in flight, i.e. frame N-RING has not completed; at 60 fps that is a 66 ms GPU budget.
const RING: usize = 4;
const COMPLETION_TIMEOUT_MS: u32 = 2_000;

// Methods are serialized by the capture worker; no D3D11 immediate context is used concurrently.
unsafe impl Send for NvencEncoder {}

struct Slot {
    texture: ID3D11Texture2D,
    registered: NV_ENC_REGISTERED_PTR,
    output: NV_ENC_OUTPUT_PTR,
    event: HANDLE,
    /// Mapped input while the frame is in flight; null when the slot is free.
    mapped: NV_ENC_INPUT_PTR,
    sequence: u64,
    duration_us: i64,
}

pub struct NvencEncoder {
    api: &'static NvencApi,
    session: *mut c_void,
    version: NvencApiVersion,
    d3d: D3d11,
    codec: VideoCodec,
    hdr: bool,
    slots: Vec<Slot>,
    in_flight: VecDeque<usize>,
    width: u32,
    height: u32,
    fps: u32,
    next_sequence: u64,
    sequence_header: Vec<u8>,
}

impl NvencEncoder {
    /// Asynchronous NVENC: completion events, `RING` frames in flight, packets returned in order
    /// as they complete (possibly a few frames after submission). `hdr` asks for HDR10 pictures;
    /// `choose_format` says what a graphics card gives that cannot encode what is wanted.
    pub fn new(
        d3d: D3d11,
        codec: VideoCodec,
        hdr: bool,
        width: u32,
        height: u32,
        fps: u32,
        bitrate: u32,
    ) -> Result<Self, String> {
        if width == 0
            || height == 0
            || width % 2 != 0
            || height % 2 != 0
            || fps == 0
            || bitrate == 0
        {
            return Err("NVENC requires nonzero even dimensions, FPS and bitrate".into());
        }
        let api = require_nvenc().map_err(|error| error.to_string())?;
        let (session, version) = open_session(api, &d3d)?;
        let mut encoder = Self {
            api,
            session,
            version,
            d3d,
            codec,
            hdr: false,
            slots: Vec::with_capacity(RING),
            in_flight: VecDeque::with_capacity(RING),
            width,
            height,
            fps,
            next_sequence: 0,
            sequence_header: Vec::new(),
        };
        let codecs = encoder.codecs()?;
        (encoder.codec, encoder.hdr) = choose_format(codec, hdr, |codec, deep| {
            codecs.contains(&codec_guid(codec))
                && (!deep || encoder.cap(codec, NV_ENC_CAPS::SUPPORT_10BIT_ENCODE) == Ok(1))
        });
        let max_width = encoder.encode_cap(NV_ENC_CAPS::WIDTH_MAX, "WIDTH_MAX")?;
        let max_height = encoder.encode_cap(NV_ENC_CAPS::HEIGHT_MAX, "HEIGHT_MAX")?;
        let max_width = test_max_encode_width(max_width)?;
        let (encode_width, encode_height) =
            fit_encode_dimensions(width, height, max_width, max_height)?;
        if (encode_width, encode_height) != (width, height) {
            eprintln!(
                "NVENC {} limit {max_width}x{max_height}: downscaling {width}x{height} to {encode_width}x{encode_height}",
                encoder.codec.label()
            );
        }
        encoder.width = encode_width;
        encoder.height = encode_height;
        encoder.initialize(bitrate)?;
        Ok(encoder)
    }

    /// What it really encodes.
    pub fn codec(&self) -> VideoCodec {
        self.codec
    }

    /// Whether it encodes HDR10 pictures (P010, BT.2020, PQ).
    pub fn hdr(&self) -> bool {
        self.hdr
    }

    fn buffer_format(&self) -> NV_ENC_BUFFER_FORMAT {
        if self.hdr {
            NV_ENC_BUFFER_FORMAT::YUV420_10BIT
        } else {
            NV_ENC_BUFFER_FORMAT::NV12
        }
    }

    pub fn sequence_header(&self) -> &[u8] {
        &self.sequence_header
    }

    pub fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// The NV12 (HDR: P010) surface the next `encode` call will submit; fill it before calling `encode`.
    pub fn input_texture(&self) -> ID3D11Texture2D {
        self.slots[self.next_slot()].texture.clone()
    }

    /// Fills the next input surface with the picture submitted last.
    pub fn repeat_input(&self) {
        let last = self.next_sequence.wrapping_sub(1) % RING as u64;
        let last = &self.slots[last as usize].texture;
        unsafe { self.d3d.context.CopyResource(&self.input_texture(), last) };
    }

    pub fn d3d(&self) -> &D3d11 {
        &self.d3d
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.d3d.device
    }

    pub fn context(&self) -> &ID3D11DeviceContext {
        &self.d3d.context
    }

    pub fn negotiated_version(&self) -> (u32, u32) {
        self.version.major_minor()
    }

    pub fn upload_test_pattern(&self) {
        let pixels = self.width as usize * self.height as usize;
        let mut nv12 = vec![64u8; pixels * 3 / 2];
        nv12[pixels..].fill(128);
        unsafe {
            self.d3d.context.UpdateSubresource(
                &self.slots[self.next_slot()].texture,
                0,
                None,
                nv12.as_ptr().cast(),
                self.width,
                pixels as u32,
            );
        }
    }

    /// Sequence number the next `encode` call will assign (matches `PacketMeta::sequence`).
    pub fn next_sequence(&self) -> u64 {
        self.next_sequence
    }

    fn next_slot(&self) -> usize {
        (self.next_sequence % RING as u64) as usize
    }

    /// Submits the current input surface (sequence = returned order) and returns every packet
    /// that has completed so far, in submission order. Blocks only when the ring is full.
    pub fn encode(
        &mut self,
        timestamp_us: i64,
        duration_us: i64,
        force_idr: bool,
    ) -> Result<Vec<EncodedPacket>, String> {
        if timestamp_us < 0 || duration_us <= 0 {
            return Err(
                "NVENC packet timestamps must be nonnegative with positive durations".into(),
            );
        }
        let mut packets = Vec::new();
        let index = self.next_slot();
        while !self.slots[index].mapped.is_null() {
            self.collect_front(true, &mut packets)?;
        }
        let mut mapped: NV_ENC_MAP_INPUT_RESOURCE = unsafe { std::mem::zeroed() };
        mapped.version = self.version.map_input_resource_ver();
        mapped.registeredResource = self.slots[index].registered;
        check(
            self.api,
            self.session,
            unsafe { (self.api.nvEncMapInputResource)(self.session, &mut mapped) },
            "nvEncMapInputResource",
        )?;
        if mapped.mappedBufferFmt != self.buffer_format() {
            unsafe { (self.api.nvEncUnmapInputResource)(self.session, mapped.mappedResource) };
            return Err("NVENC mapped an unexpected input format".into());
        }
        let sequence = self.next_sequence;
        let mut picture: NV_ENC_PIC_PARAMS = unsafe { std::mem::zeroed() };
        picture.version = self.version.pic_params_ver();
        picture.inputWidth = self.width;
        picture.inputHeight = self.height;
        picture.inputTimeStamp = timestamp_us as u64;
        picture.inputDuration = duration_us as u64;
        picture.inputBuffer = mapped.mappedResource;
        picture.outputBitstream = self.slots[index].output;
        picture.completionEvent = self.slots[index].event.0;
        picture.bufferFmt = self.buffer_format();
        picture.pictureStruct = NV_ENC_PIC_STRUCT::FRAME;
        picture.pictureType = NV_ENC_PIC_TYPE::P;
        picture.encodePicFlags = if force_idr || sequence == 0 {
            NV_ENC_PIC_FLAG_FORCEIDR
        } else {
            0
        };
        let status = unsafe { (self.api.nvEncEncodePicture)(self.session, &mut picture) };
        // No B-frames or lookahead: every submission produces its own output.
        if let Err(error) = check(self.api, self.session, status, "nvEncEncodePicture") {
            unsafe { (self.api.nvEncUnmapInputResource)(self.session, mapped.mappedResource) };
            return Err(error);
        }
        let slot = &mut self.slots[index];
        slot.mapped = mapped.mappedResource;
        slot.sequence = sequence;
        slot.duration_us = duration_us;
        self.in_flight.push_back(index);
        self.next_sequence += 1;
        while self.collect_front(false, &mut packets)? {}
        Ok(packets)
    }

    /// Returns every packet already complete without waiting for unfinished frames.
    pub fn collect_finished(&mut self) -> Result<Vec<EncodedPacket>, String> {
        let mut packets = Vec::new();
        while self.collect_front(false, &mut packets)? {}
        Ok(packets)
    }

    /// Waits for every in-flight frame (session end / before finalizing outputs).
    pub fn flush(&mut self) -> Result<Vec<EncodedPacket>, String> {
        let mut packets = Vec::new();
        while self.collect_front(true, &mut packets)? {}
        Ok(packets)
    }

    /// Collects the oldest in-flight frame if complete (or after waiting when `wait`).
    fn collect_front(
        &mut self,
        wait: bool,
        packets: &mut Vec<EncodedPacket>,
    ) -> Result<bool, String> {
        let Some(&index) = self.in_flight.front() else {
            return Ok(false);
        };
        let timeout = if wait { COMPLETION_TIMEOUT_MS } else { 0 };
        if unsafe { WaitForSingleObject(self.slots[index].event, timeout) } != WAIT_OBJECT_0 {
            return if wait {
                Err("NVENC frame did not complete within 2 s".into())
            } else {
                Ok(false)
            };
        }
        self.in_flight.pop_front();
        let packet = self.lock_packet(index);
        let slot = &mut self.slots[index];
        let unmap = check(
            self.api,
            self.session,
            unsafe { (self.api.nvEncUnmapInputResource)(self.session, slot.mapped) },
            "nvEncUnmapInputResource",
        );
        slot.mapped = null_mut();
        packets.push(packet?);
        unmap?;
        Ok(true)
    }

    fn codecs(&self) -> Result<Vec<GUID>, String> {
        let mut count = 0;
        let status = unsafe { (self.api.nvEncGetEncodeGUIDCount)(self.session, &mut count) };
        check(self.api, self.session, status, "nvEncGetEncodeGUIDCount")?;
        let mut guids = vec![NV_ENC_CODEC_H264_GUID; count as usize];
        let status = unsafe {
            (self.api.nvEncGetEncodeGUIDs)(self.session, guids.as_mut_ptr(), count, &mut count)
        };
        check(self.api, self.session, status, "nvEncGetEncodeGUIDs")?;
        guids.truncate(count as usize);
        Ok(guids)
    }

    fn cap(&self, codec: VideoCodec, cap: NV_ENC_CAPS) -> Result<i32, String> {
        let mut params: NV_ENC_CAPS_PARAM = unsafe { std::mem::zeroed() };
        params.version = self.version.caps_param_ver();
        params.capsToQuery = cap;
        let mut value = 0;
        check(
            self.api,
            self.session,
            unsafe {
                (self.api.nvEncGetEncodeCaps)(
                    self.session,
                    codec_guid(codec),
                    &mut params,
                    &mut value,
                )
            },
            "nvEncGetEncodeCaps",
        )?;
        Ok(value)
    }

    fn encode_cap(&self, cap: NV_ENC_CAPS, name: &'static str) -> Result<u32, String> {
        let value = self
            .cap(self.codec, cap)
            .map_err(|error| format!("{error} ({name})"))?;
        u32::try_from(value)
            .ok()
            .filter(|value| *value > 0)
            .ok_or_else(|| {
                format!(
                    "NVENC {} {name} returned invalid value {value}",
                    self.codec.label()
                )
            })
    }

    fn initialize(&mut self, bitrate: u32) -> Result<(), String> {
        let mut preset: NV_ENC_PRESET_CONFIG = unsafe { std::mem::zeroed() };
        preset.version = self.version.preset_config_ver();
        preset.presetCfg.version = self.version.config_ver();
        check(
            self.api,
            self.session,
            unsafe {
                (self.api.nvEncGetEncodePresetConfigEx)(
                    self.session,
                    codec_guid(self.codec),
                    NV_ENC_PRESET_P4_GUID,
                    NV_ENC_TUNING_INFO::LOW_LATENCY,
                    &mut preset,
                )
            },
            "nvEncGetEncodePresetConfigEx",
        )?;
        let mut config = preset.presetCfg;
        config.gopLength = self.fps * 2;
        config.frameIntervalP = 1;
        config.frameFieldMode = NV_ENC_PARAMS_FRAME_FIELD_MODE::FRAME;
        config.mvPrecision = NV_ENC_MV_PRECISION::DEFAULT;
        config.rcParams.rateControlMode = NV_ENC_PARAMS_RC_MODE::VBR;
        config.rcParams.averageBitRate = bitrate;
        config.rcParams.maxBitRate = bitrate;
        config.rcParams.vbvBufferSize = bitrate;
        // The preset has set the rest for 8-bit 4:2:0.
        match self.codec {
            VideoCodec::H264 => {
                config.profileGUID = NV_ENC_H264_PROFILE_HIGH_GUID;
                config.encodeCodecConfig.h264Config.idrPeriod = config.gopLength;
            }
            VideoCodec::Hevc => {
                config.profileGUID = NV_ENC_HEVC_PROFILE_MAIN_GUID;
                config.encodeCodecConfig.hevcConfig.idrPeriod = config.gopLength;
            }
            VideoCodec::Av1 => {
                config.profileGUID = NV_ENC_AV1_PROFILE_MAIN_GUID;
                config.encodeCodecConfig.av1Config.idrPeriod = config.gopLength;
                // Decoders take the header only from the stream, and a replay starts at any key picture.
                unsafe { config.encodeCodecConfig.av1Config.set_repeatSeqHdr(1) };
            }
        }
        if self.hdr {
            set_hdr10(&mut config, self.codec, self.version);
        }

        let mut initialize: NV_ENC_INITIALIZE_PARAMS = unsafe { std::mem::zeroed() };
        initialize.version = self.version.initialize_params_ver();
        initialize.encodeGUID = codec_guid(self.codec);
        initialize.presetGUID = NV_ENC_PRESET_P4_GUID;
        initialize.encodeWidth = self.width;
        initialize.encodeHeight = self.height;
        initialize.darWidth = self.width;
        initialize.darHeight = self.height;
        initialize.frameRateNum = self.fps;
        initialize.frameRateDen = 1;
        initialize.enablePTD = 1;
        initialize.enableEncodeAsync = 1;
        initialize.encodeConfig = &mut config;
        initialize.maxEncodeWidth = self.width;
        initialize.maxEncodeHeight = self.height;
        initialize.tuningInfo = NV_ENC_TUNING_INFO::LOW_LATENCY;
        initialize.bufferFormat = self.buffer_format();
        check(
            self.api,
            self.session,
            unsafe { (self.api.nvEncInitializeEncoder)(self.session, &mut initialize) },
            "nvEncInitializeEncoder",
        )?;

        for _ in 0..RING {
            let slot = self.create_slot()?;
            self.slots.push(slot);
        }

        let mut payload = vec![0u8; 1024];
        let mut written = 0u32;
        let mut sequence: NV_ENC_SEQUENCE_PARAM_PAYLOAD = unsafe { std::mem::zeroed() };
        sequence.version = self.version.sequence_param_payload_ver();
        sequence.inBufferSize = payload.len() as u32;
        sequence.spsppsBuffer = payload.as_mut_ptr().cast();
        sequence.outSPSPPSPayloadSize = &mut written;
        check(
            self.api,
            self.session,
            unsafe { (self.api.nvEncGetSequenceParams)(self.session, &mut sequence) },
            "nvEncGetSequenceParams",
        )?;
        payload.truncate(written as usize);
        self.sequence_header = payload;
        Ok(())
    }

    fn create_slot(&self) -> Result<Slot, String> {
        let format = if self.hdr {
            DXGI_FORMAT_P010
        } else {
            DXGI_FORMAT_NV12
        };
        let texture = create_input_texture(&self.d3d.device, self.width, self.height, format)?;
        let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(|error| error.to_string())?;
        let mut slot = Slot {
            texture,
            registered: null_mut(),
            output: null_mut(),
            event,
            mapped: null_mut(),
            sequence: 0,
            duration_us: 0,
        };
        let mut register: NV_ENC_REGISTER_RESOURCE = unsafe { std::mem::zeroed() };
        register.version = self.version.register_resource_ver();
        register.resourceType = NV_ENC_INPUT_RESOURCE_TYPE::DIRECTX;
        register.width = self.width;
        register.height = self.height;
        register.resourceToRegister = slot.texture.as_raw();
        register.bufferFormat = self.buffer_format();
        register.bufferUsage = NV_ENC_BUFFER_USAGE::INPUT_IMAGE;
        let registered = check(
            self.api,
            self.session,
            unsafe { (self.api.nvEncRegisterResource)(self.session, &mut register) },
            "nvEncRegisterResource",
        );
        slot.registered = register.registeredResource;
        let mut output: NV_ENC_CREATE_BITSTREAM_BUFFER = unsafe { std::mem::zeroed() };
        output.version = self.version.create_bitstream_buffer_ver();
        let created = registered.and_then(|()| {
            check(
                self.api,
                self.session,
                unsafe { (self.api.nvEncCreateBitstreamBuffer)(self.session, &mut output) },
                "nvEncCreateBitstreamBuffer",
            )
        });
        slot.output = output.bitstreamBuffer;
        let mut event_params: NV_ENC_EVENT_PARAMS = unsafe { std::mem::zeroed() };
        event_params.version = self.version.event_params_ver();
        event_params.completionEvent = slot.event.0;
        let result = created.and_then(|()| {
            check(
                self.api,
                self.session,
                unsafe { (self.api.nvEncRegisterAsyncEvent)(self.session, &mut event_params) },
                "nvEncRegisterAsyncEvent",
            )
        });
        if let Err(error) = result {
            self.release_slot(&slot, false);
            return Err(error);
        }
        Ok(slot)
    }

    fn release_slot(&self, slot: &Slot, event_registered: bool) {
        unsafe {
            if !slot.mapped.is_null() {
                (self.api.nvEncUnmapInputResource)(self.session, slot.mapped);
            }
            if event_registered {
                let mut event_params: NV_ENC_EVENT_PARAMS = std::mem::zeroed();
                event_params.version = self.version.event_params_ver();
                event_params.completionEvent = slot.event.0;
                (self.api.nvEncUnregisterAsyncEvent)(self.session, &mut event_params);
            }
            if !slot.registered.is_null() {
                (self.api.nvEncUnregisterResource)(self.session, slot.registered);
            }
            if !slot.output.is_null() {
                (self.api.nvEncDestroyBitstreamBuffer)(self.session, slot.output);
            }
            let _ = CloseHandle(slot.event);
        }
    }

    fn lock_packet(&self, index: usize) -> Result<EncodedPacket, String> {
        let slot = &self.slots[index];
        let mut lock: NV_ENC_LOCK_BITSTREAM = unsafe { std::mem::zeroed() };
        lock.version = self.version.lock_bitstream_ver();
        lock.outputBitstream = slot.output;
        check(
            self.api,
            self.session,
            unsafe { (self.api.nvEncLockBitstream)(self.session, &mut lock) },
            "nvEncLockBitstream",
        )?;
        let data = unsafe {
            slice::from_raw_parts(
                lock.bitstreamBufferPtr.cast::<u8>(),
                lock.bitstreamSizeInBytes as usize,
            )
        }
        .to_vec();
        let packet = EncodedPacket::new(
            PacketMeta {
                kind: PacketKind::Video,
                track: 0,
                codec_generation: 1,
                sequence: slot.sequence,
                pts: lock.outputTimeStamp as i64,
                dts: lock.outputTimeStamp as i64,
                duration: if lock.outputDuration == 0 {
                    slot.duration_us
                } else {
                    lock.outputDuration as i64
                },
                keyframe: lock.pictureType == NV_ENC_PIC_TYPE::IDR,
                discontinuity: false,
            },
            data,
        );
        check(
            self.api,
            self.session,
            unsafe { (self.api.nvEncUnlockBitstream)(self.session, slot.output) },
            "nvEncUnlockBitstream",
        )?;
        Ok(packet)
    }
}

impl Drop for NvencEncoder {
    fn drop(&mut self) {
        // Let in-flight frames finish before tearing down their resources.
        let _ = self.flush();
        for slot in &self.slots {
            self.release_slot(slot, true);
        }
        unsafe {
            (self.api.nvEncDestroyEncoder)(self.session);
        }
    }
}

fn codec_guid(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => NV_ENC_CODEC_H264_GUID,
        VideoCodec::Hevc => NV_ENC_CODEC_HEVC_GUID,
        VideoCodec::Av1 => NV_ENC_CODEC_AV1_GUID,
    }
}

/// The codec to encode with and whether in HDR; `can` says whether the graphics card has a codec, in 10
/// bits or not. HDR needs HEVC or AV1. Without a 10-bit encoder pictures are SDR in the wished codec.
fn choose_format(
    codec: VideoCodec,
    hdr: bool,
    can: impl Fn(VideoCodec, bool) -> bool,
) -> (VideoCodec, bool) {
    if hdr {
        let wished = match codec {
            VideoCodec::H264 => VideoCodec::Hevc,
            other => other,
        };
        for choice in [wished, VideoCodec::Hevc] {
            if can(choice, true) {
                if choice != codec {
                    eprintln!("HDR pictures are encoded in {}", choice.label());
                }
                return (choice, true);
            }
        }
        eprintln!("this graphics card cannot encode HDR pictures: recording SDR");
    }
    if can(codec, false) {
        return (codec, false);
    }
    eprintln!(
        "this graphics card cannot encode {}: using H.264",
        codec.label()
    );
    (VideoCodec::H264, false)
}

/// 10 bits, BT.2020 primaries and matrix, PQ, limited range. The place of the colour samples stays
/// unspecified, which means left, where the converter puts them.
fn set_hdr10(config: &mut NV_ENC_CONFIG, codec: VideoCodec, version: NvencApiVersion) {
    // The fields for the depth moved with 12.2; those of the other versions are reserved.
    let fields = version >= NvencApiVersion::V12_2;
    match codec {
        VideoCodec::H264 => {}
        VideoCodec::Hevc => {
            config.profileGUID = NV_ENC_HEVC_PROFILE_MAIN10_GUID;
            let hevc = unsafe { &mut config.encodeCodecConfig.hevcConfig };
            if fields {
                hevc.inputBitDepth = NV_ENC_BIT_DEPTH::DEPTH_10;
                hevc.outputBitDepth = NV_ENC_BIT_DEPTH::DEPTH_10;
            } else {
                hevc.set_pixelBitDepthMinus8(2);
            }
            let vui = &mut hevc.hevcVUIParameters;
            vui.videoSignalTypePresentFlag = 1;
            vui.videoFormat = NV_ENC_VUI_VIDEO_FORMAT::UNSPECIFIED;
            vui.videoFullRangeFlag = 0;
            vui.colourDescriptionPresentFlag = 1;
            vui.colourPrimaries = NV_ENC_VUI_COLOR_PRIMARIES::BT2020;
            vui.transferCharacteristics = NV_ENC_VUI_TRANSFER_CHARACTERISTIC::SMPTE2084;
            vui.colourMatrix = NV_ENC_VUI_MATRIX_COEFFS::BT2020_NCL;
        }
        VideoCodec::Av1 => {
            let av1 = unsafe { &mut config.encodeCodecConfig.av1Config };
            if fields {
                av1.inputBitDepth = NV_ENC_BIT_DEPTH::DEPTH_10;
                av1.outputBitDepth = NV_ENC_BIT_DEPTH::DEPTH_10;
            } else {
                av1.set_inputPixelBitDepthMinus8_12x(2);
                av1.set_pixelBitDepthMinus8_12x(2);
            }
            av1.colorPrimaries = NV_ENC_VUI_COLOR_PRIMARIES::BT2020;
            av1.transferCharacteristics = NV_ENC_VUI_TRANSFER_CHARACTERISTIC::SMPTE2084;
            av1.matrixCoefficients = NV_ENC_VUI_MATRIX_COEFFS::BT2020_NCL;
            av1.colorRange = 0;
        }
    }
}

/// Creating a function list sets the interface version for the whole process: FFmpeg cannot open an encoder
/// while a test in another thread opens one of ours.
#[cfg(test)]
static OPENING: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn open_session(
    api: &'static NvencApi,
    d3d: &D3d11,
) -> Result<(*mut c_void, NvencApiVersion), String> {
    #[cfg(test)]
    let _opening = OPENING.lock();
    for version in API_VERSION_LADDER
        .into_iter()
        .filter(|version| *version <= api.created_with)
    {
        let mut parameters: NV_ENC_OPEN_ENCODE_SESSION_EX_PARAMS = unsafe { std::mem::zeroed() };
        parameters.version = version.open_encode_session_ex_params_ver();
        parameters.deviceType = NV_ENC_DEVICE_TYPE::DIRECTX;
        parameters.device = d3d.device_ptr();
        parameters.apiVersion = version.nvencapi_version();
        api.create_function_list(version)
            .map_err(|status| format!("NVENC function-list creation failed: {status:?}"))?;
        let mut session = null_mut();
        let status = unsafe { (api.nvEncOpenEncodeSessionEx)(&mut parameters, &mut session) };
        if status == NVENCSTATUS::SUCCESS {
            return Ok((session, version));
        }
        if status != NVENCSTATUS::ERR_INVALID_VERSION {
            return Err(format!("nvEncOpenEncodeSessionEx failed: {status:?}"));
        }
    }
    Err("no NVENC session API version was accepted".into())
}

fn create_input_texture(
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
) -> Result<ID3D11Texture2D, String> {
    let description = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture = None;
    unsafe { device.CreateTexture2D(&description, None, Some(&mut texture)) }
        .map_err(|error| format!("encoder texture creation failed: {error}"))?;
    let texture =
        texture.ok_or_else(|| "encoder texture creation returned no texture".to_owned())?;
    unsafe { texture.SetEvictionPriority(DXGI_RESOURCE_PRIORITY_MAXIMUM.0) };
    Ok(texture)
}

fn test_max_encode_width(actual: u32) -> Result<u32, String> {
    let Some(value) = std::env::var_os("LATCH_TEST_MAX_ENCODE_WIDTH") else {
        return Ok(actual);
    };
    // Test-only override for exercising downscaling without a physically wider display.
    let value = value
        .into_string()
        .map_err(|_| "LATCH_TEST_MAX_ENCODE_WIDTH is not valid Unicode".to_owned())?
        .parse::<u32>()
        .map_err(|_| "LATCH_TEST_MAX_ENCODE_WIDTH must be a positive integer".to_owned())?;
    if value < 2 {
        return Err("LATCH_TEST_MAX_ENCODE_WIDTH must be at least 2".into());
    }
    Ok(actual.min(value))
}

fn fit_encode_dimensions(
    width: u32,
    height: u32,
    max_width: u32,
    max_height: u32,
) -> Result<(u32, u32), String> {
    if max_width < 2 || max_height < 2 {
        return Err(format!(
            "NVENC maximum size {max_width}x{max_height} is too small"
        ));
    }
    let scale = (max_width as f64 / width as f64)
        .min(max_height as f64 / height as f64)
        .min(1.0);
    let width = ((width as f64 * scale) as u32 & !1).max(2);
    let height = ((height as f64 * scale) as u32 & !1).max(2);
    Ok((width, height))
}

fn check(
    api: &NvencApi,
    session: *mut c_void,
    status: NVENCSTATUS,
    call: &'static str,
) -> Result<(), String> {
    if status == NVENCSTATUS::SUCCESS {
        return Ok(());
    }
    let detail = unsafe { (api.nvEncGetLastErrorString)(session) };
    let detail = if detail.is_null() {
        String::new()
    } else {
        unsafe { CStr::from_ptr(detail) }
            .to_string_lossy()
            .into_owned()
    };
    Err(format!("{call} failed: {status:?}{detail}"))
}

#[cfg(test)]
mod tests {
    use ffmpeg_next::{Dictionary, codec, color, encoder, format};
    use latch_shared::VideoCodec;
    use latch_shared::matching::{matching_encoder, same_decoding};

    use super::{
        NV_ENC_BIT_DEPTH, NV_ENC_CONFIG, NvencApiVersion, NvencEncoder, OPENING, choose_format,
        fit_encode_dimensions, set_hdr10,
    };
    use crate::gpu::D3d11;

    /// Otherwise clips saved in the app start at a key picture instead of the marked one.
    #[test]
    fn the_clip_encoder_makes_pictures_for_this_encoders_header() {
        ffmpeg_next::init().unwrap();
        let formats = [
            (VideoCodec::H264, false),
            (VideoCodec::Hevc, false),
            (VideoCodec::Av1, false),
            (VideoCodec::Hevc, true),
            (VideoCodec::Av1, true),
        ];
        for (width, height, bitrate) in [
            (640, 360, 8_000_000),
            (1920, 1080, 20_000_000),
            (2560, 1440, 60_000_000),
            (3440, 1440, 20_000_000),
            (3840, 2160, 100_000_000),
            // No multiple of the block sizes.
            (1366, 768, 8_000_000),
        ] {
            for (codec, hdr) in formats {
                let d3d = D3d11::new_nvidia().unwrap();
                let latch = NvencEncoder::new(d3d, codec, hdr, width, height, 60, bitrate).unwrap();
                if (latch.codec(), latch.hdr()) != (codec, hdr) {
                    // This graphics card cannot record it either.
                    continue;
                }
                let (name, options) = matching_encoder(codec, hdr);
                let encoder = encoder::find_by_name(name).unwrap();
                let context = codec::context::Context::new_with_codec(encoder);
                let mut clip = context.encoder().video().unwrap();
                clip.set_width(width);
                clip.set_height(height);
                clip.set_format(if hdr {
                    format::Pixel::P010LE
                } else {
                    format::Pixel::YUV420P
                });
                if hdr {
                    clip.set_colorspace(color::Space::BT2020NCL);
                    clip.set_color_range(color::Range::MPEG);
                    unsafe {
                        let raw = clip.as_mut_ptr();
                        (*raw).color_primaries = color::Primaries::BT2020.into();
                        (*raw).color_trc = color::TransferCharacteristic::SMPTE2084.into();
                    }
                }
                clip.set_time_base((1, 1000));
                clip.set_frame_rate(Some((60, 1)));
                clip.set_max_b_frames(0);
                clip.set_gop(120);
                clip.set_flags(codec::Flags::GLOBAL_HEADER);
                let opening = OPENING.lock();
                let clip = clip
                    .open_with(Dictionary::from_iter(options.iter().copied()))
                    .unwrap();
                drop(opening);
                let header = unsafe {
                    let raw = clip.as_ptr();
                    std::slice::from_raw_parts((*raw).extradata, (*raw).extradata_size as usize)
                };
                assert!(
                    same_decoding(codec, latch.sequence_header(), header),
                    "{} {width}x{height} HDR {hdr}: {:02x?} {header:02x?}",
                    codec.label(),
                    latch.sequence_header()
                );
            }
        }
    }

    #[test]
    fn hdr_takes_a_10_bit_encoder_or_becomes_sdr() {
        use VideoCodec::{Av1, H264, Hevc};
        let all: &[(VideoCodec, bool)] = &[
            (H264, false),
            (Hevc, false),
            (Hevc, true),
            (Av1, false),
            (Av1, true),
        ];
        let choose = |codec, hdr, card: &[(VideoCodec, bool)]| {
            choose_format(codec, hdr, |codec, deep| card.contains(&(codec, deep)))
        };
        for codec in [H264, Hevc, Av1] {
            assert_eq!(choose(codec, false, all), (codec, false));
            // Only 8 bits: as without the setting.
            let old = [(H264, false), (Hevc, false), (Av1, false)];
            assert_eq!(choose(codec, true, &old), (codec, false));
        }
        assert_eq!(choose(H264, true, all), (Hevc, true));
        assert_eq!(choose(Hevc, true, all), (Hevc, true));
        assert_eq!(choose(Av1, true, all), (Av1, true));
        assert_eq!(choose(Av1, true, &all[..3]), (Hevc, true));
        assert_eq!(choose(Av1, true, &all[..2]), (H264, false));
        assert_eq!(choose(Hevc, true, &all[..1]), (H264, false));
    }

    #[test]
    fn the_depth_goes_where_the_negotiated_version_has_it() {
        for version in mini_nvcodec::API_VERSION_LADDER {
            let new = version >= NvencApiVersion::V12_2;
            let depth = NV_ENC_BIT_DEPTH(if new { 10 } else { 0 });
            let old = if new { 0 } else { 2 };
            let mut config: NV_ENC_CONFIG = unsafe { std::mem::zeroed() };
            set_hdr10(&mut config, VideoCodec::Hevc, version);
            let hevc = unsafe { config.encodeCodecConfig.hevcConfig };
            assert_eq!((hevc.inputBitDepth, hevc.outputBitDepth), (depth, depth));
            assert_eq!(hevc.pixelBitDepthMinus8(), old);
            let mut config: NV_ENC_CONFIG = unsafe { std::mem::zeroed() };
            set_hdr10(&mut config, VideoCodec::Av1, version);
            let av1 = unsafe { config.encodeCodecConfig.av1Config };
            assert_eq!((av1.inputBitDepth, av1.outputBitDepth), (depth, depth));
            assert_eq!(av1.inputPixelBitDepthMinus8_12x(), old);
            assert_eq!(av1.pixelBitDepthMinus8_12x(), old);
        }
    }

    #[test]
    fn encoder_dimensions_fit_h264_caps_with_even_aspect_preserving_sizes() {
        assert_eq!(fit_encode_dimensions(640, 360, 4096, 4096), Ok((640, 360)));
        assert_eq!(
            fit_encode_dimensions(5120, 1440, 4096, 4096),
            Ok((4096, 1152))
        );
        assert_eq!(
            fit_encode_dimensions(1440, 5120, 4096, 4096),
            Ok((1152, 4096))
        );
        assert_eq!(fit_encode_dimensions(640, 360, 320, 4096), Ok((320, 180)));
        let size = fit_encode_dimensions(1000, 502, 321, 4096).unwrap();
        assert_eq!(size, (320, 160));
        assert!(fit_encode_dimensions(640, 360, 0, 4096).is_err());
    }
}
