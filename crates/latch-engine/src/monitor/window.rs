//! The monitor's own window, for games it is not drawn in: topmost, click-through, never active,
//! with an alpha of its own for each pixel.
//!
//! Everything here belongs to one thread, the engine's monitor thread: it makes `Windows`, calls
//! it, and runs a message loop (`GetMessageW`, with its timers) as long as it lives. The process
//! must be aware of the DPI of each monitor, as the engine is.
//!
//! While such a window is visible, Windows composes the game's picture, so
//! there is none while there is nothing to show.

use windows::Win32::Foundation::{
    COLORREF, E_FAIL, E_INVALIDARG, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BLENDFUNCTION, GetMonitorInfoW, MONITOR_DEFAULTTONEAREST,
    MONITORINFO, MonitorFromWindow,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, GW_HWNDPREV, GetWindow, GetWindowRect,
    HWND_TOPMOST, IsWindow, RegisterClassW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE,
    SWP_NOOWNERZORDER, SWP_NOSENDCHANGING, SWP_NOSIZE, SetWindowDisplayAffinity, SetWindowPos,
    ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WDA_EXCLUDEFROMCAPTURE, WDA_NONE, WNDCLASSW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{Result, w};

use super::draw::{Memory, Placed, bitmap};

/// Where the monitor goes for a game, in physical pixels of the desktop.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Screen {
    pub x: i32,
    pub y: i32,
    pub size: (u32, u32),
    /// 1.5 on a display set to 150 %.
    pub scale: f32,
}

impl Screen {
    /// The display the game is on now, without the taskbar unless the game covers it. Ask again
    /// before each drawing: games move, and displays change.
    pub fn of(game: HWND) -> Option<Self> {
        unsafe {
            if !IsWindow(Some(game)).as_bool() {
                return None;
            }
            let monitor = MonitorFromWindow(game, MONITOR_DEFAULTTONEAREST);
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            GetMonitorInfoW(monitor, &mut info).ok().ok()?;
            let mut window = RECT::default();
            GetWindowRect(game, &mut window).ok()?;
            let (mut dpi, mut same) = (96, 96);
            let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut same);
            let area = free_area(window, info.rcMonitor, info.rcWork);
            Some(Self {
                x: area.left,
                y: area.top,
                size: (
                    (area.right - area.left) as u32,
                    (area.bottom - area.top) as u32,
                ),
                scale: dpi as f32 / 96.0,
            })
        }
    }
}

fn free_area(game: RECT, display: RECT, work: RECT) -> RECT {
    let covers = game.left <= display.left
        && game.top <= display.top
        && game.right >= display.right
        && game.bottom >= display.bottom;
    if covers { display } else { work }
}

/// A window for each picture: one, or two while the indicators are apart from the monitor.
#[derive(Default)]
pub struct Windows {
    windows: Vec<Window>,
}

struct Window {
    handle: HWND,
    memory: Option<(Memory, *mut u8, (u32, u32))>,
    in_captures: bool,
    visible: bool,
}

impl Windows {
    #[cfg(test)]
    pub fn shown(&self) -> bool {
        !self.windows.is_empty()
    }

    /// Replaces what is shown.
    pub fn show(&mut self, screen: &Screen, parts: &[Placed], in_captures: bool) -> Result<()> {
        self.windows.truncate(parts.len());
        for (index, part) in parts.iter().enumerate() {
            if index == self.windows.len() {
                self.windows.push(Window::new()?);
            }
            self.windows[index].show(screen, part, in_captures)?;
        }
        Ok(())
    }

    pub fn hide(&mut self) {
        self.windows.clear();
    }

    /// Goes back above the game if the game came above it. Other topmost windows stay where they
    /// are, so nothing takes turns with them. Call it on a timer or when the foreground changes.
    pub fn keep_above(&self, game: HWND) {
        for window in &self.windows {
            if is_above(game, window.handle) {
                unsafe {
                    let _ = SetWindowPos(
                        window.handle,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE
                            | SWP_NOSIZE
                            | SWP_NOACTIVATE
                            | SWP_NOOWNERZORDER
                            | SWP_NOSENDCHANGING,
                    );
                }
            }
        }
    }
}

fn is_above(upper: HWND, lower: HWND) -> bool {
    let mut window = lower;
    // The order can change on the way, so the walk has an end.
    for _ in 0..1000 {
        match unsafe { GetWindow(window, GW_HWNDPREV) } {
            Ok(above) if above == upper => return true,
            Ok(above) => window = above,
            Err(_) => return false,
        }
    }
    false
}

impl Window {
    fn new() -> Result<Self> {
        unsafe {
            let instance: HINSTANCE = GetModuleHandleW(None)?.into();
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance,
                lpszClassName: w!("LatchMonitor"),
                ..Default::default()
            };
            // Fails when it exists already.
            RegisterClassW(&class);
            let handle = CreateWindowExW(
                WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW
                    | WS_EX_TOPMOST,
                w!("LatchMonitor"),
                w!("Latch monitor"),
                WS_POPUP,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(instance),
                None,
            )?;
            Ok(Self {
                handle,
                memory: None,
                in_captures: true,
                visible: false,
            })
        }
    }

    fn show(&mut self, screen: &Screen, part: &Placed, in_captures: bool) -> Result<()> {
        let picture = &part.picture;
        let size = (picture.width, picture.height);
        let bytes = picture.width as usize * picture.height as usize * 4;
        if bytes == 0 || bytes != picture.pixels.len() {
            return Err(E_INVALIDARG.into());
        }
        unsafe {
            if in_captures != self.in_captures {
                let affinity = if in_captures {
                    WDA_NONE
                } else {
                    WDA_EXCLUDEFROMCAPTURE
                };
                // Before Windows 10 2004 it cannot be hidden from captures; it is shown all the same.
                let _ = SetWindowDisplayAffinity(self.handle, affinity);
                self.in_captures = in_captures;
            }
            if self.memory.as_ref().is_none_or(|memory| memory.2 != size) {
                self.memory = None;
                let (memory, bits) = bitmap(size.0, size.1)?;
                self.memory = Some((memory, bits, size));
            }
            let Some((memory, bits, _)) = &self.memory else {
                return Err(E_FAIL.into());
            };
            std::ptr::copy_nonoverlapping(picture.pixels.as_ptr(), *bits, bytes);
            let corner = POINT {
                x: screen.x + part.x,
                y: screen.y + part.y,
            };
            let extent = SIZE {
                cx: size.0 as i32,
                cy: size.1 as i32,
            };
            let blend = BLENDFUNCTION {
                BlendOp: AC_SRC_OVER as u8,
                SourceConstantAlpha: 255,
                AlphaFormat: AC_SRC_ALPHA as u8,
                ..Default::default()
            };
            UpdateLayeredWindow(
                self.handle,
                None,
                Some(&corner),
                Some(&extent),
                Some(memory.0),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&blend),
                ULW_ALPHA,
            )?;
            if !self.visible {
                let _ = ShowWindow(self.handle, SW_SHOWNOACTIVATE);
                self.visible = true;
            }
        }
        Ok(())
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.handle);
        }
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::monitor::values::Picture;
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetForegroundWindow, GetWindowDisplayAffinity, GetWindowLongPtrW,
        IsWindowVisible,
    };

    #[test]
    fn a_game_in_a_window_leaves_the_taskbar_free() {
        let rect = |left, top, right, bottom| RECT {
            left,
            top,
            right,
            bottom,
        };
        let display = rect(-1920, 0, 0, 1080);
        let work = rect(-1920, 0, 0, 1032);
        assert_eq!(free_area(display, display, work), display);
        assert_eq!(free_area(rect(-1500, 50, -200, 900), display, work), work);
    }

    #[test]
    #[ignore = "puts two small windows on the screen for a moment"]
    fn the_windows_are_topmost_passive_and_hidden_from_captures() {
        let screen = Screen {
            x: 0,
            y: 0,
            size: (400, 300),
            scale: 1.0,
        };
        let part = |x| Placed {
            picture: Picture {
                width: 20,
                height: 10,
                pixels: vec![128; 800],
            },
            x,
            y: 5,
        };
        let front = unsafe { GetForegroundWindow() };
        let mut windows = Windows::default();
        windows.show(&screen, &[part(5), part(50)], false).unwrap();
        assert_eq!(windows.windows.len(), 2);
        let handle = windows.windows[1].handle;
        unsafe {
            let style = GetWindowLongPtrW(handle, GWL_EXSTYLE) as u32;
            let wanted = WS_EX_TOPMOST | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_LAYERED;
            assert_eq!(style & wanted.0, wanted.0);
            assert!(IsWindowVisible(handle).as_bool());
            let (mut rect, mut affinity) = (RECT::default(), 0);
            GetWindowRect(handle, &mut rect).unwrap();
            let sides = (rect.left, rect.top, rect.right, rect.bottom);
            assert_eq!(sides, (50, 5, 70, 15));
            GetWindowDisplayAffinity(handle, &mut affinity).unwrap();
            assert_eq!(affinity, WDA_EXCLUDEFROMCAPTURE.0);
            // The second one is above the first; asking for it puts the first on top.
            let first = windows.windows[0].handle;
            assert!(is_above(handle, first));
            windows.keep_above(handle);
            assert!(is_above(first, handle));
            assert_eq!(GetForegroundWindow(), front);
        }
        windows.show(&screen, &[part(5)], true).unwrap();
        assert!(!unsafe { IsWindow(Some(handle)) }.as_bool());
        windows.hide();
        assert!(!windows.shown());
    }
}
