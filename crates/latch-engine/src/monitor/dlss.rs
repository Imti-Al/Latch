//! What the monitor shows about DLSS: from the block that the hook writes while the game uses it, and
//! from the libraries a process has loaded, which also works without the hook.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::path::Path;
use std::sync::atomic::Ordering::{Acquire, Relaxed};

use latch_hook::DlssBlock;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE};
use windows::Win32::Storage::FileSystem::{
    GetFileVersionInfoSizeW, GetFileVersionInfoW, VS_FIXEDFILEINFO, VerQueryValueW,
};
use windows::Win32::System::ProcessStatus::{
    EnumProcessModulesEx, GetModuleFileNameExW, LIST_MODULES_ALL,
};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ};
use windows::core::{HSTRING, w};

use super::values::{DlssValues, Upscaling};

const SECOND: i64 = 10_000_000;
const ACTIVE: i64 = 2 * SECOND;

/// A copy of the hook's block.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Snapshot {
    pub super_resolution: i64,
    pub ray_reconstruction: i64,
    pub frame_generation: i64,
    pub render: (u32, u32),
    pub output: (u32, u32),
    pub quality: u32,
    pub preset: u32,
    pub generated: u32,
    pub rendered: u64,
}

impl Snapshot {
    pub fn read(block: &DlssBlock) -> Self {
        // The times first: they are written last.
        Self {
            super_resolution: block.super_resolution.load(Acquire),
            ray_reconstruction: block.ray_reconstruction.load(Acquire),
            frame_generation: block.frame_generation.load(Acquire),
            render: (
                block.render_width.load(Relaxed),
                block.render_height.load(Relaxed),
            ),
            output: (
                block.output_width.load(Relaxed),
                block.output_height.load(Relaxed),
            ),
            quality: block.quality.load(Relaxed),
            preset: block.preset.load(Relaxed),
            generated: block.generated.load(Relaxed),
            rendered: block.rendered.load(Relaxed),
        }
    }
}

/// Turns copies of the block into what is shown. One for each game.
#[derive(Debug, Default)]
pub struct Reader {
    /// (time, rendered frames) of the last second.
    counts: VecDeque<(i64, u64)>,
}

impl Reader {
    /// `now` is QPC in 100 ns, as in the block. `None` when there is nothing to show.
    pub fn values(
        &mut self,
        snapshot: Option<Snapshot>,
        now: i64,
        libraries: &Libraries,
    ) -> Option<DlssValues> {
        let block = snapshot.unwrap_or_default();
        let in_use = |time: i64| time > 0 && now - time < ACTIVE;
        let upscaling = if in_use(block.ray_reconstruction)
            && block.ray_reconstruction >= block.super_resolution
        {
            Some(Upscaling::RayReconstruction)
        } else if in_use(block.super_resolution) {
            let native = block.render == block.output && block.render != (0, 0);
            Some(if block.quality == 6 || native {
                Upscaling::Dlaa
            } else {
                Upscaling::SuperResolution
            })
        } else {
            None
        };
        let generating = in_use(block.frame_generation) && block.generated > 0;

        let Libraries {
            super_resolution,
            ray_reconstruction,
            frame_generation,
        } = libraries;
        let version = match upscaling {
            Some(Upscaling::RayReconstruction) => ray_reconstruction.as_ref(),
            Some(_) => super_resolution.as_ref(),
            None if generating => frame_generation.as_ref(),
            None => super_resolution
                .as_ref()
                .or(ray_reconstruction.as_ref())
                .or(frame_generation.as_ref()),
        }
        .map(ToString::to_string);

        let rendered_fps = if upscaling.is_some() || generating {
            self.rendered_fps(now, block.rendered)
        } else {
            self.counts.clear();
            None
        };
        if version.is_none() && upscaling.is_none() && !generating {
            return None;
        }
        let mut values = DlssValues {
            version,
            active: upscaling,
            frame_generation: generating.then_some(block.generated + 1),
            rendered_fps,
            ..Default::default()
        };
        if let Some(upscaling) = upscaling {
            let size = |size: (u32, u32)| (size.0 > 0 && size.1 > 0).then_some(size);
            values.mode = if upscaling == Upscaling::Dlaa {
                Some("DLAA".into())
            } else {
                mode(block.quality).map(Into::into)
            };
            values.preset = preset(block.preset);
            values.render_size = size(block.render);
            values.output_size = size(block.output);
        }
        Some(values)
    }

    /// Over the last second; `None` in the first half second.
    fn rendered_fps(&mut self, now: i64, rendered: u64) -> Option<f32> {
        if self
            .counts
            .back()
            .is_some_and(|(time, count)| *time > now || *count > rendered)
        {
            self.counts.clear();
        }
        self.counts.push_back((now, rendered));
        while self
            .counts
            .get(1)
            .is_some_and(|next| now - next.0 >= SECOND)
        {
            self.counts.pop_front();
        }
        let (time, count) = *self.counts.front()?;
        let elapsed = now - time;
        (elapsed >= SECOND / 2)
            .then(|| ((rendered - count) as f64 * SECOND as f64 / elapsed as f64) as f32)
    }
}

/// `NVSDK_NGX_PerfQuality_Value` + 1.
fn mode(quality: u32) -> Option<&'static str> {
    Some(match quality {
        1 => "Performance",
        2 => "Balanced",
        3 => "Quality",
        4 => "Ultra Performance",
        5 => "Ultra Quality",
        6 => "DLAA",
        _ => return None,
    })
}

fn preset(hint: u32) -> Option<char> {
    (1..=26)
        .contains(&hint)
        .then(|| (b'A' + hint as u8 - 1) as char)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub [u16; 4]);

/// "310.4", "310.9.16": as NVIDIA writes them, without zeros at the end.
impl std::fmt::Display for Version {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(formatter, "{}.{}", self.0[0], self.0[1])?;
        let used = self.0.iter().rposition(|part| *part != 0).unwrap_or(0);
        for part in &self.0[2..used.max(1) + 1] {
            write!(formatter, ".{part}")?;
        }
        Ok(())
    }
}

/// The DLSS libraries that a process has loaded.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Libraries {
    pub super_resolution: Option<Version>,
    pub ray_reconstruction: Option<Version>,
    pub frame_generation: Option<Version>,
}

impl Libraries {
    /// Lists the modules of the process and reads files: every few seconds is enough. Empty for a
    /// process that may not be inspected.
    pub fn of(pid: u32) -> Self {
        let mut libraries = Self::default();
        for path in modules(pid) {
            let Some(kind) = kind(&path) else { continue };
            let version = file_version(Path::new(&path));
            let library = match kind {
                Kind::SuperResolution => &mut libraries.super_resolution,
                Kind::RayReconstruction => &mut libraries.ray_reconstruction,
                Kind::FrameGeneration => &mut libraries.frame_generation,
            };
            // NGX can load the game's file and a newer one of the driver; it uses the newer one.
            *library = (*library).max(version);
        }
        libraries
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    SuperResolution,
    RayReconstruction,
    FrameGeneration,
}

/// The game's own file, or one that the driver downloaded:
/// `...\NVIDIA\NGX\models\dlss\versions\20317440\files\160_E658700.bin`.
fn kind(path: &str) -> Option<Kind> {
    let path = path.to_ascii_lowercase();
    match path.rsplit('\\').next()? {
        "nvngx_dlss.dll" => return Some(Kind::SuperResolution),
        "nvngx_dlssd.dll" => return Some(Kind::RayReconstruction),
        "nvngx_dlssg.dll" => return Some(Kind::FrameGeneration),
        _ => {}
    }
    match path.split_once(r"\ngx\models\")?.1.split('\\').next()? {
        "dlss" => Some(Kind::SuperResolution),
        "dlssd" => Some(Kind::RayReconstruction),
        "dlssg" => Some(Kind::FrameGeneration),
        _ => None,
    }
}

fn modules(pid: u32) -> Vec<String> {
    unsafe {
        let Ok(process) = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid)
        else {
            return Vec::new();
        };
        let paths = module_paths(process);
        let _ = CloseHandle(process);
        paths
    }
}

unsafe fn module_paths(process: HANDLE) -> Vec<String> {
    let mut handles = vec![HMODULE::default(); 1024];
    let mut needed = 0u32;
    let listed = unsafe {
        EnumProcessModulesEx(
            process,
            handles.as_mut_ptr(),
            (handles.len() * size_of::<HMODULE>()) as u32,
            &mut needed,
            LIST_MODULES_ALL,
        )
    };
    if listed.is_err() {
        return Vec::new();
    }
    handles.truncate(needed as usize / size_of::<HMODULE>());
    handles
        .iter()
        .map(|module| {
            let mut path = [0u16; 1024];
            let length = unsafe { GetModuleFileNameExW(Some(process), Some(*module), &mut path) };
            String::from_utf16_lossy(&path[..length as usize])
        })
        .collect()
}

fn file_version(path: &Path) -> Option<Version> {
    let path = HSTRING::from(path);
    unsafe {
        let size = GetFileVersionInfoSizeW(&path, None);
        if size == 0 {
            return None;
        }
        let mut data = vec![0u8; size as usize];
        GetFileVersionInfoW(&path, None, size, data.as_mut_ptr().cast()).ok()?;
        let (mut value, mut length) = (std::ptr::null_mut::<c_void>(), 0u32);
        if !VerQueryValueW(data.as_ptr().cast(), w!("\\"), &mut value, &mut length).as_bool()
            || (length as usize) < size_of::<VS_FIXEDFILEINFO>()
        {
            return None;
        }
        let info = value.cast::<VS_FIXEDFILEINFO>().read_unaligned();
        let (high, low) = (info.dwFileVersionMS, info.dwFileVersionLS);
        Some(Version([
            (high >> 16) as u16,
            high as u16,
            (low >> 16) as u16,
            low as u16,
        ]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 100 * SECOND;

    fn quality() -> Snapshot {
        Snapshot {
            super_resolution: NOW - SECOND / 10,
            render: (1706, 960),
            output: (2560, 1440),
            quality: 3,
            preset: 11,
            ..Default::default()
        }
    }

    fn show(snapshot: Snapshot) -> Option<DlssValues> {
        Reader::default().values(Some(snapshot), NOW, &Libraries::default())
    }

    #[test]
    fn an_evaluation_of_the_last_two_seconds_is_shown() {
        let values = show(quality()).unwrap();
        assert_eq!(values.active, Some(Upscaling::SuperResolution));
        assert_eq!(values.mode.as_deref(), Some("Quality"));
        assert_eq!(values.preset, Some('K'));
        assert_eq!(values.render_size, Some((1706, 960)));
        assert_eq!(values.output_size, Some((2560, 1440)));
        assert_eq!(values.frame_generation, None);
        let old = Snapshot {
            super_resolution: NOW - ACTIVE,
            ..quality()
        };
        assert_eq!(show(old), None);
        assert_eq!(show(Snapshot::default()), None);
    }

    #[test]
    fn native_size_is_dlaa_and_the_later_upscaler_wins() {
        let native = Snapshot {
            render: (2560, 1440),
            quality: 0,
            preset: 0,
            ..quality()
        };
        let values = show(native).unwrap();
        assert_eq!(values.active, Some(Upscaling::Dlaa));
        assert_eq!(values.mode.as_deref(), Some("DLAA"));
        assert_eq!(values.preset, None);
        let both = Snapshot {
            ray_reconstruction: NOW,
            ..quality()
        };
        let values = show(both).unwrap();
        assert_eq!(values.active, Some(Upscaling::RayReconstruction));
        assert_eq!(values.mode.as_deref(), Some("Quality"));
    }

    #[test]
    fn frame_generation_without_an_upscaler_shows_only_the_factor() {
        let values = show(Snapshot {
            super_resolution: 0,
            frame_generation: NOW,
            generated: 3,
            ..quality()
        })
        .unwrap();
        assert_eq!(values.active, None);
        assert_eq!(values.frame_generation, Some(4));
        assert_eq!((values.mode, values.render_size), (None, None));
    }

    #[test]
    fn rendered_fps_covers_the_last_second() {
        let mut reader = Reader::default();
        let mut at = |tenths: i64, rendered| {
            let now = NOW + tenths * SECOND / 10;
            let snapshot = Snapshot {
                super_resolution: now,
                rendered,
                ..quality()
            };
            let values = reader.values(Some(snapshot), now, &Libraries::default());
            values.unwrap().rendered_fps
        };
        assert_eq!(at(0, 1000), None);
        assert_eq!(at(4, 1024), None);
        assert_eq!(at(10, 1060), Some(60.0));
        // 60 fps before, 120 fps now.
        assert_eq!(at(20, 1180), Some(120.0));
        // Another game, or the same one started again.
        assert_eq!(at(21, 5), None);
    }

    #[test]
    fn loaded_libraries_are_known_without_the_hook() {
        let libraries = Libraries {
            super_resolution: Some(Version([310, 4, 0, 0])),
            ray_reconstruction: Some(Version([310, 9, 16, 0])),
            frame_generation: None,
        };
        let shown = |snapshot| Reader::default().values(snapshot, NOW, &libraries).unwrap();
        let values = shown(None);
        assert_eq!(values.version.as_deref(), Some("310.4"));
        assert_eq!(values.active, None);
        let denoised = Snapshot {
            ray_reconstruction: NOW,
            ..quality()
        };
        assert_eq!(shown(Some(denoised)).version.as_deref(), Some("310.9.16"));
        assert_eq!(Version([3, 0, 0, 0]).to_string(), "3.0");
        assert_eq!(Version([3, 1, 0, 2]).to_string(), "3.1.0.2");
    }

    #[test]
    fn libraries_are_recognised_by_file_or_driver_folder() {
        let model =
            |name| format!(r"C:\ProgramData\NVIDIA\NGX\models\{name}\versions\1\files\1.bin");
        assert_eq!(kind(r"D:\Game\NVNGX_DLSS.dll"), Some(Kind::SuperResolution));
        assert_eq!(kind(&model("dlssg")), Some(Kind::FrameGeneration));
        assert_eq!(kind(&model("dlssd")), Some(Kind::RayReconstruction));
        assert_eq!(kind(&model("sl_dlss_0")), None);
        assert_eq!(kind(r"D:\Game\sl.dlss.dll"), None);
    }

    #[test]
    fn modules_and_versions_of_a_process_are_read() {
        let paths = modules(std::process::id());
        let kernel = paths
            .iter()
            .find(|path| path.to_ascii_lowercase().ends_with(r"\kernel32.dll"))
            .unwrap();
        assert!(file_version(Path::new(kernel)).unwrap().0[0] >= 6);
        assert_eq!(Libraries::of(std::process::id()), Libraries::default());
    }
}
