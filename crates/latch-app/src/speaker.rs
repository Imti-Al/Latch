//! Sound output for the player and the clock its picture follows (48 kHz stereo f32).

use std::time::Instant;

use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, IAudioClock, IAudioRenderClient,
    IMMDeviceEnumerator, MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};

pub const RATE: i64 = 48_000;
/// Sound handed over ahead of time. Long enough to survive a slow frame, short enough for the volume.
const BUFFER: i64 = RATE / 5;

struct Device {
    client: IAudioClient,
    render: IAudioRenderClient,
    clock: IAudioClock,
    /// Units per second of `clock`.
    frequency: u64,
    buffer: i64,
}

impl Device {
    // shortcut: stays on the output that was the default when it opened; follow
    // default changes if users switch devices while watching.
    fn open() -> windows::core::Result<Self> {
        let format = WAVEFORMATEX {
            wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
            nChannels: 2,
            nSamplesPerSec: RATE as u32,
            nAvgBytesPerSec: RATE as u32 * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };
        unsafe {
            let devices: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
            let client: IAudioClient = devices
                .GetDefaultAudioEndpoint(eRender, eConsole)?
                .Activate(CLSCTX_ALL, None)?;
            client.Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                BUFFER * 10_000_000 / RATE,
                0,
                &format,
                None,
            )?;
            let clock: IAudioClock = client.GetService()?;
            Ok(Self {
                render: client.GetService()?,
                frequency: clock.GetFrequency()?.max(1),
                buffer: i64::from(client.GetBufferSize()?),
                clock,
                client,
            })
        }
    }

    /// Samples heard so far. The device reports in steps of about 10 ms, so the time since its
    /// report is added while it runs.
    fn played(&self, running: bool) -> windows::core::Result<i64> {
        let (mut position, mut reported) = (0, 0);
        unsafe { self.clock.GetPosition(&mut position, Some(&mut reported)) }?;
        let played = (u128::from(position) * RATE as u128 / u128::from(self.frequency)) as i64;
        if !running || position == 0 {
            return Ok(played);
        }
        let (mut now, mut per_second) = (0, 0);
        unsafe {
            QueryPerformanceCounter(&mut now)?;
            QueryPerformanceFrequency(&mut per_second)?;
        }
        let now = i128::from(now) * 10_000_000 / i128::from(per_second.max(1));
        let since = (now - i128::from(reported)).clamp(0, 500_000) as i64;
        Ok(played + since * RATE / 10_000_000)
    }
}

/// Plays to the Windows default output; without a usable one it keeps the same time in silence.
pub struct Speaker {
    device: Option<Device>,
    running: Option<Instant>,
    /// Without a device: samples "heard" before `running`.
    silent: i64,
    written: i64,
    played: i64,
}

impl Speaker {
    /// Needs COM on the calling thread.
    pub fn open() -> Self {
        Self::with(Device::open().ok())
    }

    pub fn silent() -> Self {
        Self::with(None)
    }

    fn with(device: Option<Device>) -> Self {
        Self {
            device,
            running: None,
            silent: 0,
            written: 0,
            played: 0,
        }
    }

    pub fn start(&mut self) -> windows::core::Result<()> {
        if self.running.is_none() {
            if let Some(device) = &self.device {
                unsafe { device.client.Start() }?;
            }
            self.running = Some(Instant::now());
        }
        Ok(())
    }

    pub fn stop(&mut self) -> windows::core::Result<()> {
        if let Some(since) = self.running.take() {
            self.silent += samples_since(since);
            if let Some(device) = &self.device {
                unsafe { device.client.Stop() }?;
            }
        }
        Ok(())
    }

    /// Stops, forgets what was written and counts from zero again.
    pub fn reset(&mut self) -> windows::core::Result<()> {
        self.stop()?;
        (self.silent, self.written, self.played) = (0, 0, 0);
        match &self.device {
            Some(device) => unsafe { device.client.Reset() },
            None => Ok(()),
        }
    }

    /// Samples that fit now.
    pub fn free(&mut self) -> windows::core::Result<usize> {
        let free = match &self.device {
            Some(device) => {
                device.buffer - i64::from(unsafe { device.client.GetCurrentPadding() }?)
            }
            None => BUFFER - (self.written - self.played()?),
        };
        Ok(free.max(0) as usize)
    }

    /// At most `free` samples.
    pub fn write(&mut self, samples: &[[f32; 2]], volume: f32) -> windows::core::Result<()> {
        if samples.is_empty() {
            return Ok(());
        }
        if let Some(device) = &self.device {
            let count = samples.len() as u32;
            unsafe {
                let target = device.render.GetBuffer(count)?.cast::<[f32; 2]>();
                for (index, sample) in samples.iter().enumerate() {
                    let sample = sample.map(|value| (value * volume).clamp(-1.0, 1.0));
                    target.add(index).write_unaligned(sample);
                }
                device.render.ReleaseBuffer(count, 0)?;
            }
        }
        self.written += samples.len() as i64;
        Ok(())
    }

    /// Samples heard since the last reset; never runs backwards or past what was written.
    pub fn played(&mut self) -> windows::core::Result<i64> {
        let played = match &self.device {
            Some(device) => device.played(self.running.is_some())?,
            None => self.silent + self.running.map_or(0, samples_since),
        };
        self.played = played.min(self.written).max(self.played);
        Ok(self.played)
    }
}

fn samples_since(start: Instant) -> i64 {
    (start.elapsed().as_micros() as i64) * RATE / 1_000_000
}
