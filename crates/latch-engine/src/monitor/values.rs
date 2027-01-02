//! What the monitor shows, from whichever source; `None` is not shown, never guessed.

/// From the frame times of the game.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FrameValues {
    /// Frames of the last second.
    pub fps: f32,
    /// Average of the last second.
    pub frame_ms: f32,
    /// Over the last 60 s.
    pub average_fps: Option<f32>,
    /// Mean of the slowest 1 % and 0.1 % of the last 60 s; `None` until there are enough frames.
    pub low_1: Option<f32>,
    pub low_01: Option<f32>,
    /// Longest frame of the last 10 s.
    pub longest_ms: Option<f32>,
    /// Oldest first, evenly spaced over the last 10 s: the longest frame time in each step, in ms.
    /// 0 = nothing was presented then.
    pub graph: Vec<f32>,
}

/// Memory in bytes, load in percent (0 to 100).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct HardwareValues {
    pub gpu_load: Option<f32>,
    pub gpu_celsius: Option<u32>,
    pub gpu_mhz: Option<u32>,
    pub gpu_watts: Option<f32>,
    pub vram_used: Option<u64>,
    pub vram_total: Option<u64>,
    pub vram_game: Option<u64>,
    /// As in Task Manager.
    pub cpu_load: Option<f32>,
    pub busiest_core: Option<f32>,
    pub ram_used: Option<u64>,
    pub ram_total: Option<u64>,
    pub ram_game: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Upscaling {
    SuperResolution,
    Dlaa,
    RayReconstruction,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct DlssValues {
    /// File version of the loaded library, e.g. "310.4".
    pub version: Option<String>,
    /// Only while the game really uses it; `None` with a version means "loaded".
    pub active: Option<Upscaling>,
    /// "Quality", "Balanced", ...
    pub mode: Option<String>,
    /// "K"; `None` for the default.
    pub preset: Option<char>,
    pub render_size: Option<(u32, u32)>,
    pub output_size: Option<(u32, u32)>,
    /// 2 = one generated frame for each rendered one.
    pub frame_generation: Option<u32>,
    pub rendered_fps: Option<f32>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Values {
    pub frames: Option<FrameValues>,
    pub hardware: HardwareValues,
    /// Size of the game's back buffer.
    pub resolution: Option<(u32, u32)>,
    pub dlss: Option<DlssValues>,
}

/// The status indicators that are on now.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Indicators {
    /// Seconds.
    pub recording: Option<u64>,
    /// The recording gets no picture.
    pub capture_lost: bool,
    pub replay: bool,
    pub microphone: bool,
}

/// One drawn picture: BGRA, premultiplied alpha, rows without gaps.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub pixels: Vec<u8>,
}
