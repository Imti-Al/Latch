//! Recordings and screenshots on disk (ARCHITECTURE s6), one folder per game.

use std::fs::OpenOptions;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use latch_shared::{
    EngineConfig, ExportAudio, has_project, is_favourite, keep_original_name, latch_name,
    original_name, project_file,
};
use slint::{Rgb8Pixel, Rgba8Pixel, SharedPixelBuffer};
use windows::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, ERROR_CANCELLED, ERROR_FILE_EXISTS, FILETIME, HWND, SIZE, SYSTEMTIME,
};
use windows::Win32::Graphics::Gdi::{
    BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
    GetObjectW, HBITMAP, ReleaseDC,
};
use windows::Win32::Storage::EnhancedStorage::PKEY_Media_Duration;
use windows::Win32::Storage::FileSystem::{
    DELETE, GetDiskFreeSpaceExW, MOVE_FILE_FLAGS, MoveFileExW,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::System::SystemInformation::GetLocalTime;
use windows::Win32::System::Time::{FileTimeToSystemTime, SystemTimeToTzSpecificLocalTime};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FO_DELETE, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FOF_WANTNUKEWARNING,
    FOLDERID_Videos, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM, FOS_PICKFOLDERS, FileOpenDialog,
    IFileOpenDialog, IShellItem2, IShellItemImageFactory, KF_FLAG_DEFAULT,
    SHCreateItemFromParsingName, SHFILEOPSTRUCTW, SHFileOperationW, SHGetKnownFolderPath,
    SIGDN_FILESYSPATH, SIIGBF_ICONONLY, SIIGBF_THUMBNAILONLY, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::{HSTRING, Interface, PCWSTR, w};

use crate::preview::hdr_picture;
use crate::trim::{check_name, clip_source};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Recording,
    Replay,
    /// Saved from another recording in the player.
    Clip,
    /// An MP4 of a whole recording, or with a name of its own.
    Export,
    Screenshot,
}

impl Kind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Recording => "Recording",
            Self::Replay => "Replay",
            Self::Clip => "Clip",
            Self::Export => "Export",
            Self::Screenshot => "Screenshot",
        }
    }

    pub fn edit(self) -> bool {
        matches!(self, Self::Clip | Self::Export)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Recording {
    pub path: PathBuf,
    pub game: String,
    /// The file's name without its extension.
    pub name: String,
    /// The name Latch gave the file, if it was renamed here; else `name`. Type, time and source come
    /// from it.
    pub original: String,
    pub kind: Kind,
    /// Of clips and exports: the name of the recording they were made from.
    pub source: Option<String>,
    /// Local time as in Latch's file names (`yyyy-MM-dd_HH-mm-ss`); sorts by time.
    pub created: String,
    pub bytes: u64,
    pub modified: SystemTime,
    /// Another process (the engine while writing, or a player) holds the file.
    pub busy: bool,
    pub favourite: bool,
    /// The storage limit counts it and may delete it (`storage.rs` of the engine).
    pub limited: bool,
}

/// What the library needs of the settings.
pub struct Settings {
    pub root: PathBuf,
    /// The user chose the folder, so it is not one that Latch has yet to make.
    pub own: bool,
    /// What an export does with several audio tracks.
    pub export_audio: ExportAudio,
    /// Bytes; 0 for no limit.
    pub storage_limit: u64,
}

/// The engine answers when it runs; otherwise its settings file is read (never written), so the
/// library works without the engine.
pub fn settings() -> Result<Settings, String> {
    let config = latch_shared::fetch_config().or_else(|_| saved_config())?;
    Ok(Settings {
        root: output_folder(&config.output_directory)?,
        own: Path::new(config.output_directory.trim()).is_absolute(),
        export_audio: config.export_audio,
        storage_limit: u64::from(config.storage_limit_gb) << 30,
    })
}

fn saved_config() -> Result<EngineConfig, String> {
    let appdata = std::env::var_os("APPDATA").ok_or("APPDATA is not set")?;
    match std::fs::read_to_string(Path::new(&appdata).join(r"Latch\config.json")) {
        Ok(text) => serde_json::from_str(&text).map_err(|error| format!("config.json: {error}")),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(EngineConfig::default()),
        Err(error) => Err(format!("config.json: {error}")),
    }
}

/// The folder the engine writes to, by the same rule: an absolute folder, else `Videos\Latch`.
pub fn output_folder(configured: &str) -> Result<PathBuf, String> {
    let configured = PathBuf::from(configured.trim());
    if configured.is_absolute() {
        return Ok(configured);
    }
    let known = unsafe { SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None) }
        .map_err(|error| error.to_string())?;
    let videos = unsafe { known.to_string() };
    unsafe { CoTaskMemFree(Some(known.0.cast())) };
    Ok(PathBuf::from(videos.map_err(|error| error.to_string())?).join("Latch"))
}

/// Why no file can be shown: a title and what to do.
pub type Problem = (&'static str, String);

/// The files, or what is wrong with their folder.
pub fn read(settings: &Settings) -> Result<Vec<Recording>, Problem> {
    let root = &settings.root;
    let missing = |what: &str| {
        let text = format!("{} was not found. {what}", root.display());
        ("The library folder is missing", text)
    };
    let drive = root.ancestors().last().unwrap_or(root);
    match std::fs::metadata(root) {
        Err(error) if settings.own && error.kind() == std::io::ErrorKind::NotFound => {
            Err(missing(if drive.exists() {
                "Move it back or choose another one. Otherwise the next recording makes a new one."
            } else {
                "Connect its drive and try again, or choose another folder."
            }))
        }
        _ => scan(root).map_err(|error| ("The library folder cannot be read", error)),
    }
}

/// All files one folder below `root`, in no order. A missing root is an empty library.
pub fn scan(root: &Path) -> Result<Vec<Recording>, String> {
    let folders = match std::fs::read_dir(root) {
        Ok(folders) => folders,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(format!("{}: {error}", root.display())),
    };
    let mut found = Vec::new();
    for folder in folders.flatten() {
        // `file_type` does not follow links, so a junction cannot pull in files from elsewhere.
        if !folder.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let game = folder.file_name().to_string_lossy().into_owned();
        // One unreadable folder must not hide the rest.
        let Ok(files) = std::fs::read_dir(folder.path()) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            let Ok(info) = file.metadata() else { continue };
            let is = |wanted| {
                path.extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case(wanted))
            };
            let picture = is("png");
            let mp4 = is("mp4");
            if !info.is_file() || !(picture || mp4 || is("mkv")) {
                continue;
            }
            let name = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let original = original_name(&path).unwrap_or_else(|| name.clone());
            let (kind, source) = match picture {
                true => (Kind::Screenshot, None),
                false => describe(&game, &original, mp4),
            };
            // The name of a clip or an export has the time of its recording.
            let stamp = latch_name(&game, &original).filter(|_| !kind.edit());
            let created = match &stamp {
                Some(stamp) => stamp.stamp.to_owned(),
                None => local_stamp(Some(info.last_write_time())),
            };
            let favourite = is_favourite(&path);
            found.push(Recording {
                busy: busy(&path),
                game: game.clone(),
                // By the present name: the engine counts and deletes no file that lacks Latch's.
                limited: latch_name(&game, &name).is_some()
                    && !mp4
                    && !picture
                    && !favourite
                    && !has_project(&path),
                name,
                original,
                kind,
                source,
                created,
                bytes: info.len(),
                modified: info.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                favourite,
                path,
            });
        }
    }
    Ok(found)
}

/// What a video is and which recording it was made from.
fn describe(game: &str, name: &str, mp4: bool) -> (Kind, Option<String>) {
    if let Some(source) = clip_source(name) {
        return (Kind::Clip, Some(source.to_owned()));
    }
    let latch = latch_name(game, name);
    match (mp4, latch) {
        (true, latch) => (Kind::Export, latch.map(|_| name.to_owned())),
        (false, Some(name)) if name.replay => (Kind::Replay, None),
        _ => (Kind::Recording, None),
    }
}

/// A file time (100 ns since 1601), or now, as local time in the form of Latch's file names.
pub fn local_stamp(time: Option<u64>) -> String {
    let mut local = SYSTEMTIME::default();
    unsafe {
        match time {
            None => local = GetLocalTime(),
            Some(time) => {
                let time = FILETIME {
                    dwLowDateTime: time as u32,
                    dwHighDateTime: (time >> 32) as u32,
                };
                let mut utc = SYSTEMTIME::default();
                let _ = FileTimeToSystemTime(&time, &mut utc)
                    .and_then(|()| SystemTimeToTzSpecificLocalTime(None, &utc, &mut local));
            }
        }
    }
    format!(
        "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        local.wYear, local.wMonth, local.wDay, local.wHour, local.wMinute, local.wSecond
    )
}

/// Free space and size of the drive that holds `root`, which may not exist yet.
pub fn drive(root: &Path) -> Option<(u64, u64)> {
    let existing = root.ancestors().find(|folder| folder.exists())?;
    let (mut free, mut size) = (0, 0);
    unsafe {
        GetDiskFreeSpaceExW(
            &HSTRING::from(existing.as_os_str()),
            Some(&mut free),
            Some(&mut size),
            None,
        )
    }
    .ok()?;
    Some((free, size))
}

/// True when Windows would refuse to delete the file now. Asking for DELETE access with full sharing
/// disturbs nobody and fails exactly when a holder (FFmpeg's writer, most players) forbids deletion.
fn busy(path: &Path) -> bool {
    OpenOptions::new()
        .access_mode(DELETE.0)
        .share_mode(7)
        .open(path)
        .is_err()
}

/// Moves one recording to the Recycle Bin. Windows asks first if it could only delete it for good.
pub fn recycle(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Err("The file no longer exists.".into());
    }
    if busy(path) {
        return Err("The file is in use (still being written or playing).".into());
    }
    let from: Vec<u16> = path.as_os_str().encode_wide().chain([0, 0]).collect();
    let mut operation = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        fFlags: (FOF_ALLOWUNDO
            | FOF_NOCONFIRMATION
            | FOF_NOERRORUI
            | FOF_SILENT
            | FOF_WANTNUKEWARNING)
            .0 as u16,
        ..Default::default()
    };
    let code = unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        SHFileOperationW(&mut operation)
    };
    if operation.fAnyOperationsAborted.as_bool() {
        return Err("Not deleted.".into());
    }
    if code != 0 || path.exists() {
        return Err(format!("Windows could not delete the file (0x{code:X})."));
    }
    Ok(())
}

/// Gives a file another name (without extension) in its folder and returns its new path. Never replaces
/// a file.
pub fn rename(path: &Path, game: &str, name: &str) -> Result<PathBuf, String> {
    let name = name.trim();
    let stem = path.file_stem().unwrap_or_default().to_string_lossy();
    if name == stem {
        return Ok(path.to_owned());
    }
    check_name(name)?;
    if !path.exists() {
        return Err("The file no longer exists.".into());
    }
    if busy(path) {
        return Err("The file is in use (still being written or playing).".into());
    }
    let mut file = name.to_owned();
    if let Some(extension) = path.extension() {
        file = format!("{file}.{}", extension.to_string_lossy());
    }
    let new = path.with_file_name(file);
    let project = has_project(path);
    // A change of upper and lower case finds the same project.
    let lower = |path: &Path| path.to_string_lossy().to_lowercase();
    let same = lower(path) == lower(&new);
    if !same && has_project(&new) {
        return Err("There is already a project for a recording with this name.".into());
    }
    if latch_name(game, &stem).is_some() || clip_source(&stem).is_some() {
        // Drives without streams lose the type and time, which must not stop the rename.
        let _ = keep_original_name(path, &stem);
    }
    let (from, to) = (
        HSTRING::from(path.as_os_str()),
        HSTRING::from(new.as_os_str()),
    );
    // Without the replace flag, unlike `std::fs::rename`. A change of upper and lower case is allowed.
    match unsafe { MoveFileExW(&from, &to, MOVE_FILE_FLAGS(0)) } {
        Ok(()) => {
            if project && let Err(error) = std::fs::rename(project_file(path), project_file(&new)) {
                let _ = unsafe { MoveFileExW(&to, &from, MOVE_FILE_FLAGS(0)) };
                return Err(format!("Its project could not be renamed: {error}"));
            }
            Ok(new)
        }
        Err(error)
            if [ERROR_ALREADY_EXISTS, ERROR_FILE_EXISTS]
                .iter()
                .any(|exists| error.code() == exists.to_hresult()) =>
        {
            Err("There is already a file with this name.".into())
        }
        Err(error) => Err(format!(
            "The file could not be renamed: {}",
            error.message()
        )),
    }
}

pub fn pick_picture(owner: Option<isize>) -> Result<Option<PathBuf>, String> {
    pick(owner, false)
}

pub fn pick_folder(owner: Option<isize>) -> Result<Option<PathBuf>, String> {
    pick(owner, true)
}

/// Windows' dialog to choose a picture or a folder, modal to the window `owner` (an `HWND`); `None` if
/// cancelled. Blocks until it is closed, so call it on a worker thread.
fn pick(owner: Option<isize>, folder: bool) -> Result<Option<PathBuf>, String> {
    let failed = |error: windows::core::Error| {
        format!("The file dialog could not be opened: {}", error.message())
    };
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let dialog: IFileOpenDialog =
            CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER).map_err(failed)?;
        if !folder {
            dialog
                .SetFileTypes(&[COMDLG_FILTERSPEC {
                    pszName: w!("Pictures"),
                    pszSpec: w!("*.png;*.jpg;*.jpeg;*.bmp;*.webp"),
                }])
                .map_err(failed)?;
        }
        let kind = if folder {
            FOS_PICKFOLDERS
        } else {
            FOS_FILEMUSTEXIST
        };
        let options = dialog.GetOptions().map_err(failed)?;
        dialog
            .SetOptions(options | FOS_FORCEFILESYSTEM | kind)
            .map_err(failed)?;
        let owner = owner.map(|window| HWND(window as *mut _));
        match dialog.Show(owner) {
            Ok(()) => {}
            Err(error) if error.code() == ERROR_CANCELLED.to_hresult() => return Ok(None),
            Err(error) => return Err(failed(error)),
        }
        let chosen = dialog
            .GetResult()
            .and_then(|item| item.GetDisplayName(SIGDN_FILESYSPATH))
            .map_err(failed)?;
        let path = chosen.to_string();
        CoTaskMemFree(Some(chosen.0.cast()));
        Ok(Some(PathBuf::from(
            path.map_err(|error| error.to_string())?,
        )))
    }
}

/// Asks Windows about a file. Can take a moment for a new one; call it off the UI thread.
fn shell_item(path: &Path) -> Option<IShellItem2> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        SHCreateItemFromParsingName(&HSTRING::from(path.as_os_str()), None).ok()
    }
}

/// The length of a finished video.
pub fn duration(path: &Path) -> Option<Duration> {
    // In units of 100 ns.
    let ticks = unsafe { shell_item(path)?.GetUInt64(&PKEY_Media_Duration) }.ok()?;
    (ticks > 0).then(|| Duration::from_nanos(ticks * 100))
}

/// A small picture of the file with exactly this size, on black. Windows makes and caches it, except of HDR
/// recordings, which it shows flat and pale.
pub fn picture(path: &Path, width: u32, height: u32) -> Option<SharedPixelBuffer<Rgb8Pixel>> {
    let video = path.extension().is_some_and(|extension| {
        extension.eq_ignore_ascii_case("mkv") || extension.eq_ignore_ascii_case("mp4")
    });
    let hdr = video.then(|| hdr_picture(path, (width, height))).flatten();
    hdr.or_else(|| shell_picture(path, width, height))
}

fn shell_picture(path: &Path, width: u32, height: u32) -> Option<SharedPixelBuffer<Rgb8Pixel>> {
    let factory: IShellItemImageFactory = shell_item(path)?.cast().ok()?;
    // Windows rounds the size it answers with; a little more is cut off below.
    let size = SIZE {
        cx: width as i32 + 2,
        cy: height as i32 + 2,
    };
    // Only a real frame, never the icon of the file type.
    let bitmap = unsafe { factory.GetImage(size, SIIGBF_THUMBNAILONLY) }.ok()?;
    let pixels = read_bitmap(bitmap);
    unsafe {
        let _ = DeleteObject(bitmap.into());
    }
    Some(centred(&pixels?, width, height))
}

/// The icon of a program file, about `side` pixels wide and high. The alpha is straight (not
/// premultiplied): use `Image::from_rgba8`. Call it off the UI thread.
pub fn program_icon(exe: &Path, side: u32) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let factory: IShellItemImageFactory = shell_item(exe)?.cast().ok()?;
    let size = SIZE {
        cx: side as i32,
        cy: side as i32,
    };
    let bitmap = unsafe { factory.GetImage(size, SIIGBF_ICONONLY) }.ok()?;
    let pixels = read_bitmap(bitmap);
    unsafe {
        let _ = DeleteObject(bitmap.into());
    }
    pixels
}

/// The middle of the picture in the wanted size, with black where it is smaller.
fn centred(
    picture: &SharedPixelBuffer<Rgba8Pixel>,
    width: u32,
    height: u32,
) -> SharedPixelBuffer<Rgb8Pixel> {
    let mut result = SharedPixelBuffer::<Rgb8Pixel>::new(width, height);
    let columns = picture.width().min(width) as usize;
    let rows = picture.height().min(height);
    let start = |from: u32, to: u32, row: u32| {
        ((from - rows) / 2 + row) as usize * to as usize + (to as usize - columns) / 2
    };
    for row in 0..rows {
        let from = start(picture.height(), picture.width(), row);
        let to = start(height, width, row);
        let from = &picture.as_slice()[from..from + columns];
        for (to, from) in result.make_mut_slice()[to..to + columns]
            .iter_mut()
            .zip(from)
        {
            *to = Rgb8Pixel::new(from.r, from.g, from.b);
        }
    }
    result
}

fn read_bitmap(bitmap: HBITMAP) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
    let mut size = BITMAP::default();
    let read = unsafe {
        GetObjectW(
            bitmap.into(),
            size_of::<BITMAP>() as i32,
            Some((&raw mut size).cast()),
        )
    };
    let (width, height) = (size.bmWidth, size.bmHeight.abs());
    if read == 0 || !(1..=4096).contains(&width) || !(1..=4096).contains(&height) {
        return None;
    }
    let mut info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height, // top-down
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(width as u32, height as u32);
    let rows = unsafe {
        let screen = GetDC(None);
        let rows = GetDIBits(
            screen,
            bitmap,
            0,
            height as u32,
            Some(buffer.make_mut_bytes().as_mut_ptr().cast()),
            &mut info,
            DIB_RGB_COLORS,
        );
        ReleaseDC(None, screen);
        rows
    };
    // GDI delivers BGRA; the last byte means something only in bitmaps with alpha.
    for pixel in buffer.make_mut_slice() {
        (pixel.r, pixel.b) = (pixel.b, pixel.r);
    }
    (rows == height).then_some(buffer)
}

pub fn duration_label(duration: Duration) -> String {
    let seconds = duration.as_secs_f64().round() as u64;
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// Opens a file with its default app, or a folder in Explorer.
pub fn open(path: &Path) -> Result<(), String> {
    launch(&HSTRING::from(path.as_os_str()), None)
}

/// Shows a file selected in its folder.
pub fn reveal(path: &Path) -> Result<(), String> {
    // Windows file names cannot contain quotes.
    let select = HSTRING::from(format!("/select,\"{}\"", path.display()));
    launch(&HSTRING::from("explorer.exe"), Some(&select))
}

fn launch(target: &HSTRING, arguments: Option<&HSTRING>) -> Result<(), String> {
    let result = unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            target,
            arguments.map_or(PCWSTR::null(), |text| PCWSTR(text.as_ptr())),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecute reports failures as values up to 32; 31 = no app is associated.
    match result.0 as usize {
        31 => Err("No app is set up to open this file type.".into()),
        code if code <= 32 => Err(format!("Windows could not open it (code {code}).")),
        _ => Ok(()),
    }
}

pub fn size_label(bytes: u64) -> String {
    const MB: f64 = 1024.0 * 1024.0;
    let mb = bytes as f64 / MB;
    if mb >= 1024.0 {
        format!("{:.1} GB", mb / 1024.0)
    } else if mb >= 10.0 {
        format!("{mb:.0} MB")
    } else if mb < 0.1 {
        format!("{} KB", bytes.div_ceil(1024))
    } else {
        format!("{mb:.1} MB")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    impl Recording {
        pub fn sample(game: &str, kind: Kind) -> Self {
            Self {
                path: PathBuf::new(),
                game: game.into(),
                name: String::new(),
                original: String::new(),
                kind,
                source: None,
                created: "2026-12-24_12-00-00".into(),
                bytes: 0,
                modified: SystemTime::UNIX_EPOCH,
                busy: false,
                favourite: false,
                limited: false,
            }
        }
    }

    #[test]
    fn hdr_recordings_get_a_picture_in_the_colours_of_the_curve() {
        use crate::tonemap::tests::{COLORS, HDR10, PATCH, assert_shown, file};
        for encoder in ["hevc_nvenc", "av1_nvenc"] {
            let mkv = file(&format!("thumb-{encoder}"), encoder, HDR10);
            let mp4 = mkv.with_extension("mp4");
            let copied = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(&mkv)
                .args(["-c", "copy"])
                .arg(&mp4)
                .status();
            assert!(copied.unwrap().success());
            let width = COLORS.len() * PATCH / 2;
            for path in [&mkv, &mp4] {
                let shown = picture(path, width as u32, PATCH as u32 * 3).unwrap();
                assert_shown(shown.as_bytes(), width, 2, 3.0, &format!("{path:?}"));
            }
            std::fs::remove_dir_all(mkv.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn other_files_keep_the_picture_of_windows() {
        use crate::trim::tests::{NVENC, NVENC_HEVC, sample};
        for (name, encoder) in [("thumb-h264", NVENC), ("thumb-hevc", NVENC_HEVC)] {
            let path = sample(name, encoder);
            assert!(hdr_picture(&path, (320, 180)).is_none());
            // Windows does not answer with exactly the same bytes twice.
            let shown = picture(&path, 320, 180).unwrap();
            let windows = shell_picture(&path, 320, 180).unwrap();
            let pairs = shown.as_bytes().iter().zip(windows.as_bytes());
            let sum: u64 = pairs.map(|(a, b)| u64::from(a.abs_diff(*b))).sum();
            let difference = sum as f64 / shown.as_bytes().len() as f64;
            assert!(difference < 4.0, "{name}: {difference}");
            // One that is damaged has none, and nothing fails.
            std::fs::write(&path, b"not a video").unwrap();
            assert!(hdr_picture(&path, (320, 180)).is_none());
            std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }
    }

    /// Prints what looking for HDR costs for each file, beside the picture itself.
    #[test]
    #[ignore = "measures"]
    fn measure_pictures() {
        use crate::tonemap::tests::{HDR10, file};
        use crate::trim::tests::{NVENC, sample};
        use std::time::Instant;
        let hdr = file("thumb-measure", "hevc_nvenc", HDR10);
        for source in [sample("thumb-measure", NVENC), hdr] {
            let copies: Vec<_> = (0..200)
                .map(|index| source.with_file_name(format!("copy{index}.mkv")))
                .collect();
            for copy in &copies {
                std::fs::copy(&source, copy).unwrap();
            }
            let each = |work: &dyn Fn(&Path)| {
                let start = Instant::now();
                copies.iter().for_each(|copy| work(copy));
                start.elapsed().as_secs_f64() * 1000.0 / copies.len() as f64
            };
            let first = each(&|path| drop(hdr_picture(path, (320, 180))));
            let again = each(&|path| drop(hdr_picture(path, (320, 180))));
            let windows = each(&|path| drop(shell_picture(path, 320, 180)));
            println!("ms per file: {first:.2}, again {again:.2}, Windows {windows:.2}");
            std::fs::remove_dir_all(source.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn the_name_tells_what_a_file_is_and_where_it_comes_from() {
        let replay = "game_2026-12-22_15-12-13_Replay";
        let of = |name: &str, mp4| describe("game", name, mp4);
        let from = |source: &str| Some(source.to_owned());
        assert_eq!(of(replay, false), (Kind::Replay, None));
        assert_eq!(
            of("game_2026-12-22_15-12-13", false),
            (Kind::Recording, None)
        );
        assert_eq!(of("best moment", false), (Kind::Recording, None));
        assert_eq!(
            of(&format!("{replay}_Clip_02"), false),
            (Kind::Clip, from(replay))
        );
        assert_eq!(
            of(&format!("{replay}_Clip"), true),
            (Kind::Clip, from(replay))
        );
        assert_eq!(of(replay, true), (Kind::Export, from(replay)));
        assert_eq!(of("best moment", true), (Kind::Export, None));
    }

    #[test]
    fn pictures_get_the_exact_size() {
        let mut picture = SharedPixelBuffer::<Rgba8Pixel>::new(4, 2);
        for (index, pixel) in picture.make_mut_slice().iter_mut().enumerate() {
            pixel.r = index as u8 + 1;
        }
        let reds = |width, height| -> Vec<u8> {
            let result = centred(&picture, width, height);
            assert_eq!((result.width(), result.height()), (width, height));
            result.as_slice().iter().map(|pixel| pixel.r).collect()
        };
        assert_eq!(reds(2, 2), [2, 3, 6, 7]);
        assert_eq!(reds(4, 4), [0, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 0, 0, 0, 0]);
        assert_eq!(reds(6, 1), [0, 1, 2, 3, 4, 0]);
    }

    #[test]
    fn times_have_the_form_of_the_file_names() {
        let now = local_stamp(None);
        assert!(
            latch_name("game", &format!("game_{now}")).is_some(),
            "{now}"
        );
        // 2026-07-01 12:00 UTC; every time zone has it on one of these days.
        let noon = local_stamp(Some(134_273_808_000_000_000));
        assert!(
            noon.starts_with("2026-07-01") || noon.starts_with("2026-07-02"),
            "{noon}"
        );
    }

    #[test]
    fn scan_finds_only_recordings_in_game_folders_and_sees_files_in_use() {
        let root = std::env::temp_dir().join(format!("latch-library-{}", std::process::id()));
        assert_eq!(scan(&root.join("missing")).unwrap(), []);
        let game = root.join("game");
        std::fs::create_dir_all(game.join("nested")).unwrap();
        let open = game.join("game_2026-01-02_03-04-05.mkv");
        for path in [
            open.clone(),
            game.join("game_2026-01-02_03-04-06_Replay.MKV"),
            game.join("notes.txt"),
            game.join("game_2026-01-02_03-04-06_Replay.mp4"),
            game.join("game_2026-01-02_03-04-07.png"),
            game.join("nested").join("deep.mkv"),
            root.join("loose.mkv"),
        ] {
            std::fs::write(path, b"x").unwrap();
        }
        // Shared like FFmpeg's writer: read and write, not delete.
        let writer = OpenOptions::new()
            .write(true)
            .share_mode(3)
            .open(&open)
            .unwrap();
        let found = scan(&root).unwrap();
        assert_eq!(found.len(), 4);
        let limited = found.iter().filter(|r| r.limited).count();
        assert_eq!(
            limited,
            1 + 1,
            "both recordings, not the export or the picture"
        );
        assert!(found.iter().any(|r| r.kind == Kind::Export));
        assert!(found.iter().any(|r| r.kind == Kind::Screenshot));
        for recording in &found {
            assert_eq!(recording.busy, recording.path == open);
        }
        assert!(recycle(&open).unwrap_err().contains("in use"));
        assert!(open.exists());
        drop(writer);
        assert!(scan(&root).unwrap().iter().all(|recording| !recording.busy));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_renamed_file_keeps_what_latch_knows_about_it() {
        let root = std::env::temp_dir().join(format!("latch-rename-{}", std::process::id()));
        let game = root.join("game");
        std::fs::create_dir_all(&game).unwrap();
        let stem = "game_2026-01-02_03-04-05_Replay";
        let path = game.join(format!("{stem}.mkv"));
        std::fs::write(&path, b"video").unwrap();
        std::fs::write(game.join("taken.mkv"), b"other").unwrap();
        latch_shared::set_favourite(&path, true).unwrap();
        let again = |name: &str| rename(&path, "game", name);
        assert_eq!(again(&format!(" {stem} ")).unwrap(), path);
        assert!(again("taken").unwrap_err().contains("already"));
        assert!(again("a:b").unwrap_err().contains("cannot contain"));
        assert!(again("a.").unwrap_err().contains("dot"));
        assert!(again("  ").unwrap_err().contains("Enter"));
        assert!(again("CON").is_err());
        assert_eq!(std::fs::read(game.join("taken.mkv")).unwrap(), b"other");

        let writer = OpenOptions::new()
            .write(true)
            .share_mode(3)
            .open(&path)
            .unwrap();
        assert!(again("best").unwrap_err().contains("in use"));
        drop(writer);

        let best = again(" best 1.5 ").unwrap();
        assert_eq!(best, game.join("best 1.5.mkv"));
        assert!(is_favourite(&best) && !path.exists());
        let upper = rename(&best, "game", "Best 1.5").unwrap();
        let found = scan(&root).unwrap();
        let file = found.iter().find(|file| file.path == upper).unwrap();
        assert_eq!(
            (file.name.as_str(), file.original.as_str(), file.kind),
            ("Best 1.5", stem, Kind::Replay)
        );
        assert_eq!(file.created, "2026-01-02_03-04-05");
        // The engine no longer knows it, favourite or not.
        latch_shared::set_favourite(&upper, false).unwrap();
        assert!(scan(&root).unwrap().iter().all(|file| !file.limited));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn program_icons_keep_their_alpha() {
        let explorer = Path::new(&std::env::var_os("SystemRoot").unwrap()).join("explorer.exe");
        let icon = program_icon(&explorer, 48).unwrap();
        assert_eq!((icon.width(), icon.height()), (48, 48));
        let pixels = icon.as_slice();
        assert!(pixels.iter().any(|pixel| pixel.a == 0));
        assert!(pixels.iter().any(|pixel| pixel.a == 255));
        // Only straight alpha has colours stronger than their alpha.
        let stronger = |p: &Rgba8Pixel| p.a > 0 && p.a < 255 && p.r.max(p.g).max(p.b) > p.a;
        assert!(pixels.iter().any(stronger));
    }

    #[test]
    fn durations_read_like_a_player() {
        assert_eq!(duration_label(Duration::from_millis(9_600)), "0:10");
        assert_eq!(duration_label(Duration::from_secs(125)), "2:05");
        assert_eq!(duration_label(Duration::from_secs(3_725)), "1:02:05");
    }

    #[test]
    fn sizes_are_short() {
        assert_eq!(size_label(1_572_864), "1.5 MB");
        assert_eq!(size_label(200 * 1024 * 1024), "200 MB");
        assert_eq!(size_label(3 * 1024 * 1024 * 1024 / 2), "1.5 GB");
    }
}
