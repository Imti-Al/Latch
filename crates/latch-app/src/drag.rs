//! Drags files out of the window into other programs, as Explorer does: dropping them on a chat attaches them.

use std::cell::RefCell;
use std::path::PathBuf;

use slint::platform::WindowEvent;
use slint::{ComponentHandle, Weak};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::IDataObject;
use windows::Win32::System::Ole::DROPEFFECT_COPY;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetActiveWindow, GetKeyState, VK_LBUTTON};
use windows::Win32::UI::Shell::Common::ITEMIDLIST;
use windows::Win32::UI::Shell::{
    BHID_DataObject, ILCreateFromPathW, ILFree, SHCreateShellItemArrayFromIDLists, SHDoDragDrop,
};
use windows::Win32::UI::WindowsAndMessaging::{KillTimer, SendMessageW, SetTimer, WM_LBUTTONUP};
use windows::core::HSTRING;

use crate::App;

thread_local! {
    /// What the next drag is for.
    static NEXT: RefCell<Option<(Weak<App>, Vec<PathBuf>)>> = const { RefCell::new(None) };
}

/// Begins a drag with the mouse button that is down. It runs until the button is released, so it starts from a
/// timer of Windows: inside an event of the window, nothing would be drawn meanwhile.
pub fn start(ui: &App, files: Vec<PathBuf>) {
    NEXT.set(Some((ui.as_weak(), files)));
    unsafe { SetTimer(None, 0, 0, Some(run)) };
}

/// What `start` was called with last. A test has no messages of Windows, so the drag itself never begins there.
#[cfg(test)]
pub fn asked() -> Option<Vec<PathBuf>> {
    NEXT.take().map(|(_, files)| files)
}

extern "system" fn run(_: HWND, _: u32, timer: usize, _: u32) {
    let _ = unsafe { KillTimer(None, timer) };
    let Some((ui, files)) = NEXT.take() else {
        return;
    };
    // Released already: Windows would drop the files at once.
    if unsafe { GetKeyState(VK_LBUTTON.0.into()) } >= 0 {
        return;
    }
    let Some(ui) = ui.upgrade() else { return };
    let data = match data_object(&files) {
        Ok(data) => data,
        Err(_) => return ui.set_notice("The file could not be found.".into()),
    };
    // The window does not see the button go up, so nothing in it may stay pressed.
    ui.window().dispatch_event(WindowEvent::PointerExited);
    unsafe {
        let window = GetActiveWindow();
        // Only a copy: no program may take the recording away.
        let _ = SHDoDragDrop(Some(window), &data, None, DROPEFFECT_COPY);
        SendMessageW(window, WM_LBUTTONUP, Some(WPARAM(0)), Some(LPARAM(0)));
    }
    // The release brought the pointer back to where the drag began.
    ui.window().dispatch_event(WindowEvent::PointerExited);
}

fn data_object(files: &[PathBuf]) -> windows::core::Result<IDataObject> {
    let lists: Vec<*const ITEMIDLIST> = files
        .iter()
        .map(|file| unsafe { ILCreateFromPathW(&HSTRING::from(file.as_path())) }.cast_const())
        .collect();
    let data = match lists.iter().any(|list| list.is_null()) {
        true => Err(windows::core::Error::from_thread()),
        false => unsafe {
            SHCreateShellItemArrayFromIDLists(&lists)
                .and_then(|items| items.BindToHandler(None, &BHID_DataObject))
        },
    };
    for list in lists {
        unsafe { ILFree(Some(list)) };
    }
    data
}

#[cfg(test)]
mod tests {
    use windows::Win32::System::Com::{DVASPECT_CONTENT, FORMATETC, TYMED_HGLOBAL};
    use windows::Win32::System::Ole::{CF_HDROP, OleInitialize, ReleaseStgMedium};
    use windows::Win32::UI::Shell::{DragQueryFileW, HDROP};

    use super::*;

    #[test]
    fn a_drag_has_the_files_of_several_folders() {
        unsafe { OleInitialize(None) }.unwrap();
        let folder = std::env::temp_dir().join(format!("latch-drag-{}", std::process::id()));
        let files = [
            folder.join("Größe 1.mp4"),
            folder.join("other").join("b.png"),
        ];
        std::fs::create_dir_all(folder.join("other")).unwrap();
        for file in &files {
            std::fs::write(file, "x").unwrap();
        }
        let data = data_object(&files).unwrap();
        let format = FORMATETC {
            cfFormat: CF_HDROP.0,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex: -1,
            tymed: TYMED_HGLOBAL.0 as u32,
        };
        unsafe {
            let mut medium = data.GetData(&format).unwrap();
            let drop = HDROP(medium.u.hGlobal.0);
            assert_eq!(DragQueryFileW(drop, u32::MAX, None), 2);
            for (index, file) in files.iter().enumerate() {
                let mut name = [0; 512];
                let length = DragQueryFileW(drop, index as u32, Some(&mut name));
                let name = PathBuf::from(String::from_utf16_lossy(&name[..length as usize]));
                assert_eq!(name.file_name(), file.file_name());
            }
            ReleaseStgMedium(&mut medium);
        }
        assert!(data_object(&[folder.join("missing.mp4")]).is_err());
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
