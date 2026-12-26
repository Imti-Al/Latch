use std::fs::{File, OpenOptions, create_dir_all};
use std::io::{Seek, SeekFrom, Write};
use std::mem::size_of;
use std::path::Path;
use std::slice;

use serde::Serialize;

use crate::aac::AacEncoder;
use crate::mux::{MkvMuxer, source_title};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::StructuredStorage::PropVariantToStringAlloc;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize, STGM_READ,
};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::PCWSTR;

/// 48 kHz stereo f32 `WAVEFORMATEX`, the format every capture is converted to.
pub fn capture_format() -> Vec<u8> {
    let format = WAVEFORMATEX {
        wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
        nChannels: 2,
        nSamplesPerSec: 48_000,
        nAvgBytesPerSec: 48_000 * 8,
        nBlockAlign: 8,
        wBitsPerSample: 32,
        cbSize: 0,
    };
    unsafe { slice::from_raw_parts((&raw const format).cast::<u8>(), size_of::<WAVEFORMATEX>()) }
        .to_vec()
}

fn default_device_id(flow: EDataFlow) -> Option<String> {
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.ok()?;
    let device = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }.ok()?;
    let id = unsafe { device.GetId() }.ok()?;
    let text = unsafe { id.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(id.0.cast())) };
    text
}

/// Active endpoints of one direction as (id, friendly name).
fn endpoint_names(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
) -> Result<Vec<(IMMDevice, String)>, String> {
    let collection = unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) }
        .map_err(|error| error.to_string())?;
    let count = unsafe { collection.GetCount() }.map_err(|error| error.to_string())?;
    let mut devices = Vec::new();
    for index in 0..count {
        let device = unsafe { collection.Item(index) }.map_err(|error| error.to_string())?;
        let name = friendly_name(&device).unwrap_or_default();
        devices.push((device, name));
    }
    Ok(devices)
}

/// Case-insensitive name match; an exact match wins over a partial one.
fn find_device(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
    wanted: &str,
) -> Result<IMMDevice, String> {
    let wanted_lower = wanted.to_lowercase();
    let devices = endpoint_names(enumerator, flow)?;
    let exact = devices
        .iter()
        .position(|(_, name)| name.to_lowercase() == wanted_lower);
    let partial = devices
        .iter()
        .position(|(_, name)| name.to_lowercase().contains(&wanted_lower));
    match exact.or(partial) {
        Some(index) => Ok(devices[index].0.clone()),
        None => Err(format!(
            "no audio device matching {wanted:?}; available: {}",
            devices
                .iter()
                .map(|(_, name)| name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

fn friendly_name(device: &IMMDevice) -> Option<String> {
    let store = unsafe { device.OpenPropertyStore(STGM_READ) }.ok()?;
    let value = unsafe { store.GetValue(&PKEY_Device_FriendlyName) }.ok()?;
    let name = unsafe { PropVariantToStringAlloc(&value) }.ok()?;
    let text = unsafe { name.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(name.0.cast())) };
    text
}

/// Runs `work` with COM initialised on this thread.
pub(crate) fn with_com<T>(work: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .map_err(|error| error.to_string())?;
    let _com = ComGuard;
    work()
}

/// Every active endpoint with its direction and the Windows default marker, for `--audio-devices`.
pub fn list_endpoints() -> Result<Vec<(String, String, bool)>, String> {
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .map_err(|error| error.to_string())?;
    let _com = ComGuard;
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|error| error.to_string())?;
    let mut all = Vec::new();
    for (flow, label) in [(eRender, "output"), (eCapture, "input")] {
        let default = default_device_id(flow);
        for (device, name) in endpoint_names(&enumerator, flow)? {
            let id = unsafe { device.GetId() }.ok().and_then(|id| {
                let text = unsafe { id.to_string() }.ok();
                unsafe { CoTaskMemFree(Some(id.0.cast())) };
                text
            });
            all.push((label.to_owned(), name, id.is_some() && id == default));
        }
    }
    Ok(all)
}

/// Listens to one endpoint for `seconds` and returns its peak level, for `--audio-level`.
pub fn measure_level(
    microphone: bool,
    wanted: Option<&str>,
    seconds: u64,
) -> Result<(String, f32), String> {
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .map_err(|error| error.to_string())?;
    let _com = ComGuard;
    let mut audio = if microphone {
        WasapiAudio::microphone(wanted)?
    } else {
        WasapiAudio::system_loopback(wanted)?
    };
    let name = audio.device_name().to_owned();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    let mut peak = 0f32;
    while std::time::Instant::now() < deadline {
        audio.drain(100, |packet| {
            let samples = unsafe {
                slice::from_raw_parts(packet.data.as_ptr().cast::<f32>(), packet.data.len() / 4)
            };
            peak = samples
                .iter()
                .fold(peak, |peak, sample| peak.max(sample.abs()));
            Ok(())
        })?;
    }
    Ok((name, peak))
}

/// Plays a quiet 880 Hz tone to a named output endpoint for `seconds` (diagnostic: lets
/// `--audio-level` show which capture sees which Wave Link channel).
pub fn play_tone(wanted: &str, seconds: u64) -> Result<String, String> {
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .map_err(|error| error.to_string())?;
    let _com = ComGuard;
    let enumerator: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
            .map_err(|error| error.to_string())?;
    let device = find_device(&enumerator, eRender, wanted)?;
    let name = friendly_name(&device).unwrap_or_default();
    let client = unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }
        .map_err(|error| error.to_string())?;
    let format = capture_format();
    unsafe {
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                10_000_000,
                0,
                format.as_ptr().cast::<WAVEFORMATEX>(),
                None,
            )
            .map_err(|error| error.to_string())?;
    }
    let render =
        unsafe { client.GetService::<IAudioRenderClient>() }.map_err(|error| error.to_string())?;
    let size = unsafe { client.GetBufferSize() }.map_err(|error| error.to_string())?;
    unsafe { client.Start() }.map_err(|error| error.to_string())?;
    let mut phase = 0f32;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    while std::time::Instant::now() < deadline {
        let padding = unsafe { client.GetCurrentPadding() }.map_err(|error| error.to_string())?;
        let free = size - padding;
        if free > 0 {
            let buffer = unsafe { render.GetBuffer(free) }.map_err(|error| error.to_string())?;
            let samples =
                unsafe { slice::from_raw_parts_mut(buffer.cast::<f32>(), free as usize * 2) };
            for frame in samples.chunks_mut(2) {
                let value = (phase * std::f32::consts::TAU).sin() * 0.25;
                frame[0] = value;
                frame[1] = value;
                phase = (phase + 880.0 / 48_000.0).fract();
            }
            unsafe { render.ReleaseBuffer(free, 0) }.map_err(|error| error.to_string())?;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    unsafe { client.Stop() }.ok();
    Ok(name)
}

pub struct WasapiAudio {
    flow: EDataFlow,
    device_id: Option<String>,
    pinned: bool,
    name: String,
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: HANDLE,
    format: Vec<u8>,
    block_align: u16,
    started: bool,
    silence: Option<SilenceKeeper>,
}

/// WASAPI loopback delivers nothing while the endpoint is silent, which would leave the system
/// track empty or full of holes. Rendering silence on the same endpoint keeps loopback clocked by
/// the device, so silent periods arrive as real (zero) packets with device timestamps.
struct SilenceKeeper {
    client: IAudioClient,
    render: IAudioRenderClient,
    buffer_frames: u32,
}

impl SilenceKeeper {
    fn new(device: &IMMDevice) -> Result<Self, String> {
        let client = unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }
            .map_err(|error| error.to_string())?;
        let format = unsafe { client.GetMixFormat() }.map_err(|error| error.to_string())?;
        // 1 s buffer, topped up on every drain (at most every 100 ms).
        let result =
            unsafe { client.Initialize(AUDCLNT_SHAREMODE_SHARED, 0, 10_000_000, 0, format, None) };
        unsafe { CoTaskMemFree(Some(format.cast())) };
        result.map_err(|error| error.to_string())?;
        let buffer_frames = unsafe { client.GetBufferSize() }.map_err(|error| error.to_string())?;
        let render = unsafe { client.GetService::<IAudioRenderClient>() }
            .map_err(|error| error.to_string())?;
        let keeper = Self {
            client,
            render,
            buffer_frames,
        };
        keeper.top_up()?;
        unsafe { keeper.client.Start() }.map_err(|error| error.to_string())?;
        Ok(keeper)
    }

    fn top_up(&self) -> Result<(), String> {
        let padding =
            unsafe { self.client.GetCurrentPadding() }.map_err(|error| error.to_string())?;
        let free = self.buffer_frames.saturating_sub(padding);
        if free > 0 {
            unsafe {
                self.render
                    .GetBuffer(free)
                    .map_err(|error| error.to_string())?;
                self.render
                    .ReleaseBuffer(free, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)
                    .map_err(|error| error.to_string())?;
            }
        }
        Ok(())
    }
}

impl Drop for SilenceKeeper {
    fn drop(&mut self) {
        let _ = unsafe { self.client.Stop() };
    }
}

impl WasapiAudio {
    /// The system-audio source. `None` = loopback of the Windows default output. A name picks an
    /// output (loopback) or, failing that, an input: virtual mixers such as Wave Link's "Rec Mix"
    /// are input endpoints that already combine the right channels.
    pub fn system_loopback(wanted: Option<&str>) -> Result<Self, String> {
        let Some(name) = wanted else {
            return Self::new(eRender, AUDCLNT_STREAMFLAGS_LOOPBACK, None);
        };
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                .map_err(|error| error.to_string())?;
        let render = find_device(&enumerator, eRender, name);
        if render.is_ok() {
            return Self::new(eRender, AUDCLNT_STREAMFLAGS_LOOPBACK, wanted);
        }
        match find_device(&enumerator, eCapture, name) {
            Ok(_) => Self::new(eCapture, 0, wanted),
            Err(input) => Err(format!("{}; {input}", render.err().unwrap_or_default())),
        }
    }

    pub fn microphone(wanted: Option<&str>) -> Result<Self, String> {
        Self::new(eCapture, 0, wanted)
    }

    pub fn device_name(&self) -> &str {
        &self.name
    }

    fn new(flow: EDataFlow, extra_flags: u32, wanted: Option<&str>) -> Result<Self, String> {
        let enumerator: IMMDeviceEnumerator =
            unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                .map_err(|error| error.to_string())?;
        let device = match wanted {
            Some(wanted) => find_device(&enumerator, flow, wanted)?,
            None => unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
                .map_err(|error| error.to_string())?,
        };
        let name = friendly_name(&device).unwrap_or_else(|| "unknown device".into());
        let client = unsafe { device.Activate::<IAudioClient>(CLSCTX_ALL, None) }
            .map_err(|error| error.to_string())?;
        // WASAPI converts whatever the device runs at (mono mic, 44.1 kHz, ...) to one format.
        let format = capture_format();
        let block_align = 8;
        unsafe {
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                        | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                        | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                        | extra_flags,
                    200_000,
                    0,
                    format.as_ptr().cast::<WAVEFORMATEX>(),
                    None,
                )
                .map_err(|error| error.to_string())?;
        }
        let event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
            .map_err(|error| error.to_string())?;
        unsafe { client.SetEventHandle(event) }.map_err(|error| error.to_string())?;
        let capture = unsafe { client.GetService::<IAudioCaptureClient>() }
            .map_err(|error| error.to_string())?;
        let silence = if extra_flags & AUDCLNT_STREAMFLAGS_LOOPBACK != 0 {
            Some(SilenceKeeper::new(&device)?)
        } else {
            None
        };
        unsafe { client.Start() }.map_err(|error| error.to_string())?;
        Ok(Self {
            flow,
            // A pinned device is not swapped when the Windows default changes.
            device_id: match wanted {
                Some(_) => None,
                None => default_device_id(flow),
            },
            pinned: wanted.is_some(),
            name,
            client,
            capture,
            event,
            format,
            block_align,
            started: true,
            silence,
        })
    }

    /// False once Windows has moved the default device elsewhere.
    pub fn is_default(&self) -> bool {
        self.pinned || default_device_id(self.flow) == self.device_id
    }

    pub fn format(&self) -> &[u8] {
        &self.format
    }

    pub fn drain(
        &mut self,
        timeout_ms: u32,
        mut consume: impl FnMut(AudioPacket) -> Result<(), String>,
    ) -> Result<usize, String> {
        if let Some(silence) = &self.silence {
            silence.top_up()?;
        }
        let wait = unsafe { WaitForSingleObject(self.event, timeout_ms) };
        if wait != WAIT_OBJECT_0 {
            return Ok(0);
        }
        let mut count = 0;
        loop {
            let mut data = std::ptr::null_mut();
            let mut frames = 0;
            let mut flags = 0;
            let mut device_position = 0;
            let mut qpc_100ns = 0;
            unsafe {
                self.capture
                    .GetBuffer(
                        &mut data,
                        &mut frames,
                        &mut flags,
                        Some(&mut device_position),
                        Some(&mut qpc_100ns),
                    )
                    .map_err(|error| error.to_string())?;
            }
            if frames == 0 {
                break;
            }
            let bytes = frames as usize * self.block_align as usize;
            let payload = if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 {
                vec![0; bytes]
            } else {
                if data.is_null() {
                    unsafe { self.capture.ReleaseBuffer(frames) }
                        .map_err(|error| error.to_string())?;
                    return Err("WASAPI returned a null audio buffer".into());
                }
                unsafe { slice::from_raw_parts(data, bytes) }.to_vec()
            };
            let packet = AudioPacket {
                data: payload,
                frames,
                device_position,
                qpc_100ns,
                flags,
            };
            let result = consume(packet);
            unsafe { self.capture.ReleaseBuffer(frames) }.map_err(|error| error.to_string())?;
            result?;
            count += 1;
        }
        Ok(count)
    }
}

impl Drop for WasapiAudio {
    fn drop(&mut self) {
        if self.started {
            if let Err(error) = unsafe { self.client.Stop() } {
                eprintln!("WASAPI stop failed: {error}");
            }
        }
        if let Err(error) = unsafe { CloseHandle(self.event) } {
            eprintln!("WASAPI event close failed: {error}");
        }
    }
}

#[derive(Debug)]
pub struct AudioPacket {
    pub data: Vec<u8>,
    pub frames: u32,
    pub device_position: u64,
    pub qpc_100ns: u64,
    pub flags: u32,
}

#[derive(Serialize)]
pub struct AudioSpikeResult {
    pub output: String,
    pub buffers: usize,
    pub frames: u64,
    pub first_qpc_100ns: Option<u64>,
    pub last_qpc_100ns: Option<u64>,
    pub timestamp_errors: u64,
    pub discontinuities: u64,
}

pub fn capture_wav(output: &Path, microphone: bool) -> Result<AudioSpikeResult, String> {
    let parent = output
        .parent()
        .ok_or_else(|| "output path needs a parent directory".to_owned())?;
    create_dir_all(parent).map_err(|error| error.to_string())?;
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .map_err(|error| error.to_string())?;
    let _com = ComGuard;
    let mut audio = if microphone {
        WasapiAudio::microphone(None)?
    } else {
        WasapiAudio::system_loopback(None)?
    };
    let mut wav = WavFile::new(output, audio.format())?;
    let mut result = AudioSpikeResult {
        output: output.display().to_string(),
        buffers: 0,
        frames: 0,
        first_qpc_100ns: None,
        last_qpc_100ns: None,
        timestamp_errors: 0,
        discontinuities: 0,
    };
    while result.buffers < 50 {
        let received = audio.drain(5_000, |packet| {
            result.frames += u64::from(packet.frames);
            result.first_qpc_100ns.get_or_insert(packet.qpc_100ns);
            result.last_qpc_100ns = Some(packet.qpc_100ns);
            result.timestamp_errors +=
                u64::from((packet.flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0) as u8);
            result.discontinuities += u64::from(
                (packet.flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0) as u8,
            );
            wav.write(&packet.data)
        })?;
        if received == 0 {
            break;
        }
        result.buffers += received;
    }
    wav.finish()?;
    Ok(result)
}

pub fn capture_aac(output: &Path, microphone: bool) -> Result<AudioSpikeResult, String> {
    let parent = output
        .parent()
        .ok_or_else(|| "output path needs a parent directory".to_owned())?;
    create_dir_all(parent).map_err(|error| error.to_string())?;
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
        .ok()
        .map_err(|error| error.to_string())?;
    let _com = ComGuard;
    let mut audio = if microphone {
        WasapiAudio::microphone(None)?
    } else {
        WasapiAudio::system_loopback(None)?
    };
    let mut encoder = AacEncoder::new(1, audio.format())?;
    let mut muxer = MkvMuxer::new_audio(
        output,
        vec![(source_title(microphone), encoder.parameters())],
    )?;
    let mut result = AudioSpikeResult {
        output: output.display().to_string(),
        buffers: 0,
        frames: 0,
        first_qpc_100ns: None,
        last_qpc_100ns: None,
        timestamp_errors: 0,
        discontinuities: 0,
    };
    while result.buffers < 50 {
        let received = audio.drain(5_000, |packet| {
            result.frames += u64::from(packet.frames);
            result.first_qpc_100ns.get_or_insert(packet.qpc_100ns);
            result.last_qpc_100ns = Some(packet.qpc_100ns);
            result.timestamp_errors +=
                u64::from((packet.flags & AUDCLNT_BUFFERFLAGS_TIMESTAMP_ERROR.0 as u32 != 0) as u8);
            result.discontinuities += u64::from(
                (packet.flags & AUDCLNT_BUFFERFLAGS_DATA_DISCONTINUITY.0 as u32 != 0) as u8,
            );
            for packet in encoder.encode(&packet)? {
                muxer.write_audio(&packet)?;
            }
            Ok(())
        })?;
        if received == 0 {
            break;
        }
        result.buffers += received;
    }
    for packet in encoder.flush()? {
        muxer.write_audio(&packet)?;
    }
    muxer.finalize()?;
    Ok(result)
}

struct WavFile {
    file: File,
    format_len: u32,
    data_size_offset: u64,
    data_bytes: u32,
}

impl WavFile {
    fn new(path: &Path, format: &[u8]) -> Result<Self, String> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(path)
            .map_err(|error| format!("cannot create {}: {error}", path.display()))?;
        file.write_all(b"RIFF\0\0\0\0WAVEfmt ")
            .map_err(|error| error.to_string())?;
        file.write_all(&(format.len() as u32).to_le_bytes())
            .map_err(|error| error.to_string())?;
        file.write_all(format).map_err(|error| error.to_string())?;
        file.write_all(b"data\0\0\0\0")
            .map_err(|error| error.to_string())?;
        Ok(Self {
            file,
            format_len: format.len() as u32,
            data_size_offset: 24 + format.len() as u64,
            data_bytes: 0,
        })
    }

    fn write(&mut self, data: &[u8]) -> Result<(), String> {
        self.file
            .write_all(data)
            .map_err(|error| error.to_string())?;
        self.data_bytes = self
            .data_bytes
            .checked_add(data.len() as u32)
            .ok_or_else(|| "WAV exceeds 4 GiB".to_owned())?;
        Ok(())
    }

    fn finish(mut self) -> Result<(), String> {
        self.file
            .seek(SeekFrom::Start(4))
            .map_err(|error| error.to_string())?;
        self.file
            .write_all(&(20 + self.format_len + self.data_bytes).to_le_bytes())
            .map_err(|error| error.to_string())?;
        self.file
            .seek(SeekFrom::Start(self.data_size_offset))
            .map_err(|error| error.to_string())?;
        self.file
            .write_all(&self.data_bytes.to_le_bytes())
            .map_err(|error| error.to_string())?;
        self.file.flush().map_err(|error| error.to_string())
    }
}

struct ComGuard;

impl Drop for ComGuard {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}
