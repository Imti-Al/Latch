//! Puts files on the clipboard, as Explorer does for Copy: pasting them into a chat attaches them.

use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::time::Duration;

use windows::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, POINT};
use windows::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, RegisterClipboardFormatW, SetClipboardData,
};
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::UI::Shell::{CFSTR_PREFERREDDROPEFFECT, DROPFILES};

const CF_HDROP: u32 = 15;
const DROPEFFECT_COPY: u32 = 1;

const BUSY: &str = "Another program is using the clipboard. Try again.";

/// The clipboard, open until dropped.
struct Open;

impl Open {
    fn new() -> Result<Self, String> {
        // Other programs look at every change for a moment.
        for _ in 0..10 {
            if unsafe { OpenClipboard(None) }.is_ok() {
                return Ok(Self);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        Err(BUSY.into())
    }

    fn put(&self, format: u32, data: &[u8]) -> Result<(), String> {
        let put = || unsafe {
            let memory = GlobalAlloc(GMEM_MOVEABLE, data.len())?;
            let place = GlobalLock(memory);
            if !place.is_null() {
                std::ptr::copy_nonoverlapping(data.as_ptr(), place.cast(), data.len());
                let _ = GlobalUnlock(memory);
            }
            // Windows owns the memory once this succeeds.
            SetClipboardData(format, Some(HANDLE(memory.0))).inspect_err(|_| {
                let _ = GlobalFree(Some(HGLOBAL(memory.0)));
            })
        };
        put().map(|_| ()).map_err(|_| BUSY.into())
    }
}

impl Drop for Open {
    fn drop(&mut self) {
        let _ = unsafe { CloseClipboard() };
    }
}

pub fn copy_files(files: &[PathBuf]) -> Result<(), String> {
    let clipboard = Open::new()?;
    unsafe { EmptyClipboard() }.map_err(|_| BUSY)?;
    clipboard.put(CF_HDROP, &drop_files(files))?;
    // Without it some programs would move the files.
    let effect = unsafe { RegisterClipboardFormatW(CFSTR_PREFERREDDROPEFFECT) };
    clipboard.put(effect, &DROPEFFECT_COPY.to_le_bytes())
}

/// `DROPFILES`, then the paths, each ended by a zero, then another zero.
fn drop_files(files: &[PathBuf]) -> Vec<u8> {
    let head = DROPFILES {
        pFiles: size_of::<DROPFILES>() as u32,
        pt: POINT::default(),
        fNC: false.into(),
        fWide: true.into(),
    };
    let head = unsafe {
        std::slice::from_raw_parts((&raw const head).cast::<u8>(), size_of::<DROPFILES>())
    };
    let paths = files
        .iter()
        .flat_map(|file| file.as_os_str().encode_wide().chain([0]));
    let paths = paths.chain([0]).flat_map(u16::to_le_bytes);
    head.iter().copied().chain(paths).collect()
}

#[cfg(test)]
mod tests {
    use windows::Win32::System::DataExchange::GetClipboardData;
    use windows::Win32::System::StationsAndDesktops::{
        CreateWindowStationW, SetProcessWindowStation,
    };
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};
    use windows::core::PCWSTR;

    use super::*;

    /// Run alone (`cargo test -p latch-app clipboard -- --ignored`): it moves the whole process to a window
    /// station of its own, whose clipboard is not the user's.
    #[test]
    #[ignore = "changes the window station of the process"]
    fn copied_files_are_on_the_clipboard() {
        const ALL: u32 = 0x37f;
        unsafe {
            let station = CreateWindowStationW(PCWSTR::null(), 0, ALL, None).unwrap();
            SetProcessWindowStation(station).unwrap();
        }
        let files = [
            PathBuf::from(r"C:\Videos\Größe 1.mp4"),
            PathBuf::from(r"C:\b.png"),
        ];
        copy_files(&files).unwrap();
        copy_files(&files).unwrap();
        let _clipboard = Open::new().unwrap();
        let drop = HDROP(unsafe { GetClipboardData(CF_HDROP) }.unwrap().0);
        assert_eq!(unsafe { DragQueryFileW(drop, u32::MAX, None) }, 2);
        for (index, file) in files.iter().enumerate() {
            let mut name = [0; 260];
            let length = unsafe { DragQueryFileW(drop, index as u32, Some(&mut name)) };
            let name = String::from_utf16_lossy(&name[..length as usize]);
            assert_eq!(name, file.to_string_lossy());
        }
    }
}
