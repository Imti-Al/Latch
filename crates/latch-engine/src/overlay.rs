//! On-screen notification: a small topmost, click-through, non-activating window in a corner or
//! at the top centre of the game's monitor (`notification_position`), hidden after
//! `notification_seconds`. Plain GDI, drawn only when shown; it never hooks the game and renders
//! nothing while hidden. On by default (`overlay_notifications`; `false` uses the tray balloon).
//!
//! Lives on the tray thread's message loop; `show` must be called from that thread.

use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};
use std::sync::{Mutex, PoisonError};

use latch_shared::{NotificationKind, NotificationPosition, Theme};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateRoundRectRgn,
    CreateSolidBrush, DEFAULT_CHARSET, DRAW_TEXT_FORMAT, DT_CALCRECT, DT_EDITCONTROL,
    DT_END_ELLIPSIS, DT_NOPREFIX, DT_SINGLELINE, DT_WORDBREAK, DeleteObject, DrawTextW, EndPaint,
    FW_NORMAL, FW_SEMIBOLD, FillRect, FrameRgn, GetDC, GetMonitorInfoW, HDC, HFONT, HGDIOBJ,
    InvalidateRect, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromWindow, OUT_DEFAULT_PRECIS,
    PAINTSTRUCT, ReleaseDC, SelectObject, SetBkMode, SetTextColor, SetWindowRgn, TRANSPARENT,
};
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, FindWindowW, GetForegroundWindow,
    GetWindowRect, HWND_TOPMOST, IsWindowVisible, KillTimer, LWA_ALPHA, RegisterClassW, SW_HIDE,
    SWP_NOACTIVATE, SWP_SHOWWINDOW, SetLayeredWindowAttributes, SetTimer, SetWindowPos, ShowWindow,
    WM_PAINT, WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

const TIMER_HIDE: usize = 7;

// Logical pixels (96 dpi).
const MARGIN: i32 = 24;
const PAD: i32 = 12;
const MARK_LEFT: i32 = 10;
const MARK_WIDTH: i32 = 4;
const TEXT_LEFT: i32 = MARK_LEFT + MARK_WIDTH + 10;
const PAD_RIGHT: i32 = 16;
const LINE_GAP: i32 = 3;
const MAX_TEXT_WIDTH: i32 = 360;
/// Narrowest space beside the sidebar that still takes a notification.
const MIN_AREA_WIDTH: i32 = 200;
const RADIUS: i32 = 10;
const BODY_LINES: i32 = 3;

/// The colours of `latch-shared/ui/theme.slint` used here, as 0xRRGGBB.
struct Palette {
    surface: u32,
    line: u32,
    text: u32,
    dim: u32,
}

const BLUE_GREY: Palette = Palette {
    surface: 0x1a2029,
    line: 0x2a3340,
    text: 0xe7ecf3,
    dim: 0xa3afbe,
};
const OLED: Palette = Palette {
    surface: 0x0a0c0f,
    line: 0x242a32,
    text: 0xdfe4ea,
    dim: 0x9ba6b3,
};

fn mark_colour(kind: NotificationKind) -> u32 {
    match kind {
        NotificationKind::RecordingStarted => 0xf0564a,
        NotificationKind::ReplayOn
        | NotificationKind::ReplaySaved
        | NotificationKind::RecordingSaved
        | NotificationKind::ScreenshotSaved
        | NotificationKind::CaptureStarted => 0x3fb96b,
        NotificationKind::Error => 0xe0a83a,
        NotificationKind::ReplayOff | NotificationKind::CaptureEnded | NotificationKind::Info => {
            0x5aa7ff
        }
    }
}

/// Size of the window and where the two texts go, in physical pixels.
#[derive(Clone, Copy, Default)]
struct Layout {
    /// Percent: 100 = 96 dpi.
    scale: i32,
    width: i32,
    height: i32,
    title: RECT,
    body: RECT,
}

struct Card {
    kind: NotificationKind,
    title: String,
    text: String,
    layout: Layout,
}

static ENABLED: AtomicBool = AtomicBool::new(false);
static OLED_THEME: AtomicBool = AtomicBool::new(false);
static WINDOW: AtomicIsize = AtomicIsize::new(0);
static CARD: Mutex<Option<Card>> = Mutex::new(None);
/// Position and seconds on screen of the next notification.
static PLACEMENT: Mutex<(NotificationPosition, u32)> =
    Mutex::new((NotificationPosition::TopRight, 3));

pub fn configure(enabled: bool, theme: Theme, position: NotificationPosition, seconds: u32) {
    ENABLED.store(enabled, Ordering::Relaxed);
    OLED_THEME.store(theme == Theme::Oled, Ordering::Relaxed);
    *PLACEMENT.lock().unwrap_or_else(PoisonError::into_inner) = (position, seconds);
}

/// True when notifications should go here instead of the tray balloon.
pub fn active() -> bool {
    ENABLED.load(Ordering::Relaxed) && WINDOW.load(Ordering::Relaxed) != 0
}

pub fn create(instance: HINSTANCE) {
    unsafe {
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: instance,
            lpszClassName: w!("LatchOverlay"),
            ..Default::default()
        };
        RegisterClassW(&class);
        let style =
            WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST;
        if let Ok(window) = CreateWindowExW(
            style,
            w!("LatchOverlay"),
            w!("Latch overlay"),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance),
            None,
        ) {
            WINDOW.store(window.0 as isize, Ordering::Relaxed);
        }
    }
}

pub fn destroy() {
    let window = WINDOW.swap(0, Ordering::Relaxed);
    if window != 0 {
        unsafe {
            let _ = DestroyWindow(HWND(window as *mut _));
        }
    }
}

fn scaled(base: i32, scale: i32) -> i32 {
    base * scale / 100
}

/// The part of the work area a notification may use: all of it, or what the sidebar leaves free on
/// its side of the monitor.
fn free_area(work: RECT, sidebar: Option<RECT>, min_width: i32) -> RECT {
    let Some(sidebar) = sidebar.filter(|s| {
        s.left < work.right && s.right > work.left && s.top < work.bottom && s.bottom > work.top
    }) else {
        return work;
    };
    let mut free = work;
    if sidebar.left + sidebar.right > work.left + work.right {
        free.right = sidebar.left;
    } else {
        free.left = sidebar.right;
    }
    // A sidebar that leaves no usable room is covered in part rather than showing nothing.
    if free.right - free.left < min_width {
        work
    } else {
        free
    }
}

/// Widest text that keeps the window inside `area` with its margins.
fn text_width_limit(area: RECT, scale: i32) -> i32 {
    let chrome = scaled(2 * MARGIN + TEXT_LEFT + PAD_RIGHT, scale);
    (area.right - area.left - chrome).clamp(1, scaled(MAX_TEXT_WIDTH, scale))
}

/// Top left of a window of this size at `place` in `area`.
fn position(
    area: RECT,
    place: NotificationPosition,
    width: i32,
    height: i32,
    scale: i32,
) -> (i32, i32) {
    use NotificationPosition as Place;
    let margin = scaled(MARGIN, scale);
    let x = match place {
        Place::TopLeft | Place::BottomLeft => area.left + margin,
        Place::TopCenter => area.left + (area.right - area.left - width) / 2,
        Place::TopRight | Place::BottomRight => area.right - margin - width,
    };
    let y = match place {
        Place::TopLeft | Place::TopCenter | Place::TopRight => area.top + margin,
        Place::BottomLeft | Place::BottomRight => area.bottom - margin - height,
    };
    (x, y)
}

unsafe fn font(height_px: i32, weight: u32) -> HFONT {
    unsafe {
        CreateFontW(
            -height_px,
            0,
            0,
            0,
            weight as i32,
            0,
            0,
            0,
            DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS,
            CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY,
            0,
            w!("Segoe UI"),
        )
    }
}

unsafe fn title_font(scale: i32) -> HFONT {
    unsafe { font(scaled(15, scale), FW_SEMIBOLD.0) }
}

unsafe fn body_font(scale: i32) -> HFONT {
    unsafe { font(scaled(13, scale), FW_NORMAL.0) }
}

const TITLE_FORMAT: DRAW_TEXT_FORMAT =
    DRAW_TEXT_FORMAT(DT_SINGLELINE.0 | DT_END_ELLIPSIS.0 | DT_NOPREFIX.0);
// DT_EDITCONTROL also breaks words that are wider than a line, such as paths.
const BODY_FORMAT: DRAW_TEXT_FORMAT =
    DRAW_TEXT_FORMAT(DT_WORDBREAK.0 | DT_EDITCONTROL.0 | DT_END_ELLIPSIS.0 | DT_NOPREFIX.0);

/// Draws `text` with `font`; with `DT_CALCRECT` only `rect` is set to the space it needs.
unsafe fn draw(hdc: HDC, font: HFONT, text: &str, rect: &mut RECT, format: DRAW_TEXT_FORMAT) {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    if units.is_empty() {
        return;
    }
    unsafe {
        let old = SelectObject(hdc, HGDIOBJ(font.0));
        DrawTextW(hdc, &mut units, rect, format);
        SelectObject(hdc, old);
    }
}

/// Width and height of `text` in a column of `max_width`.
unsafe fn measure(
    hdc: HDC,
    font: HFONT,
    text: &str,
    max_width: i32,
    format: DRAW_TEXT_FORMAT,
) -> (i32, i32) {
    let mut rect = RECT {
        right: max_width,
        ..Default::default()
    };
    if text.is_empty() {
        return (0, 0);
    }
    unsafe { draw(hdc, font, text, &mut rect, format | DT_CALCRECT) };
    (rect.right.min(max_width), rect.bottom)
}

unsafe fn layout(hdc: HDC, title: &str, text: &str, max_width: i32, scale: i32) -> Layout {
    unsafe {
        let (title_font, body_font) = (title_font(scale), body_font(scale));
        let (title_width, title_height) = measure(hdc, title_font, title, max_width, TITLE_FORMAT);
        let (body_width, _) = measure(hdc, body_font, text, max_width, BODY_FORMAT);
        let column = title_width.max(body_width);
        // Again in the final column, which a long title makes wider than the text needed.
        let (_, body_height) = measure(hdc, body_font, text, column, BODY_FORMAT);
        let (_, line) = measure(hdc, body_font, "A", max_width, TITLE_FORMAT);
        let _ = DeleteObject(HGDIOBJ(title_font.0));
        let _ = DeleteObject(HGDIOBJ(body_font.0));

        let (left, pad) = (scaled(TEXT_LEFT, scale), scaled(PAD, scale));
        let title = RECT {
            left,
            top: pad,
            right: left + column,
            bottom: pad + title_height,
        };
        let top = title.bottom
            + if text.is_empty() {
                0
            } else {
                scaled(LINE_GAP, scale)
            };
        let body = RECT {
            left,
            top,
            right: left + column,
            bottom: top + body_height.min(line * BODY_LINES),
        };
        Layout {
            scale,
            width: body.right + scaled(PAD_RIGHT, scale),
            height: body.bottom + pad,
            title,
            body,
        }
    }
}

/// 0xRRGGBB as the 0x00BBGGRR that GDI takes.
fn colour(rgb: u32) -> COLORREF {
    COLORREF(rgb.swap_bytes() >> 8)
}

unsafe fn fill(hdc: HDC, rect: RECT, rgb: u32) {
    unsafe {
        let brush = CreateSolidBrush(colour(rgb));
        FillRect(hdc, &rect, brush);
        let _ = DeleteObject(HGDIOBJ(brush.0));
    }
}

/// The rounded outline of the window.
unsafe fn outline(layout: &Layout) -> windows::Win32::Graphics::Gdi::HRGN {
    let corner = scaled(2 * RADIUS, layout.scale);
    unsafe { CreateRoundRectRgn(0, 0, layout.width + 1, layout.height + 1, corner, corner) }
}

unsafe fn paint(hdc: HDC, card: &Card, theme: &Palette) {
    let layout = card.layout;
    let scale = layout.scale;
    unsafe {
        let all = RECT {
            left: 0,
            top: 0,
            right: layout.width,
            bottom: layout.height,
        };
        fill(hdc, all, theme.surface);
        let mark = RECT {
            left: scaled(MARK_LEFT, scale),
            top: scaled(PAD, scale),
            right: scaled(MARK_LEFT + MARK_WIDTH, scale),
            bottom: layout.height - scaled(PAD, scale),
        };
        fill(hdc, mark, mark_colour(card.kind));

        SetBkMode(hdc, TRANSPARENT);
        let (title_font, body_font) = (title_font(scale), body_font(scale));
        SetTextColor(hdc, colour(theme.text));
        draw(
            hdc,
            title_font,
            &card.title,
            &mut { layout.title },
            TITLE_FORMAT,
        );
        SetTextColor(hdc, colour(theme.dim));
        draw(
            hdc,
            body_font,
            &card.text,
            &mut { layout.body },
            BODY_FORMAT,
        );
        let _ = DeleteObject(HGDIOBJ(title_font.0));
        let _ = DeleteObject(HGDIOBJ(body_font.0));

        let (region, brush) = (outline(&layout), CreateSolidBrush(colour(theme.line)));
        let line = scaled(1, scale).max(1);
        let _ = FrameRgn(hdc, region, brush, line, line);
        let _ = DeleteObject(HGDIOBJ(brush.0));
        let _ = DeleteObject(HGDIOBJ(region.0));
    }
}

/// Where the in-game sidebar is, while it is shown.
fn sidebar_rect() -> Option<RECT> {
    unsafe {
        let window = FindWindowW(PCWSTR::null(), w!("Latch Sidebar")).ok()?;
        let mut rect = RECT::default();
        (IsWindowVisible(window).as_bool() && GetWindowRect(window, &mut rect).is_ok())
            .then_some(rect)
    }
}

pub fn show(kind: NotificationKind, title: &str, text: &str) {
    let window = HWND(WINDOW.load(Ordering::Relaxed) as *mut _);
    unsafe {
        // The monitor the game is on: where the user is looking.
        let monitor = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(monitor, &mut info);
        let (mut dpi_x, mut dpi_y) = (96, 96);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y);
        let scale = dpi_x as i32 * 100 / 96;
        let area = free_area(info.rcWork, sidebar_rect(), scaled(MIN_AREA_WIDTH, scale));

        let hdc = GetDC(Some(window));
        let layout = layout(hdc, title, text, text_width_limit(area, scale), scale);
        ReleaseDC(Some(window), hdc);

        let (place, seconds) = *PLACEMENT.lock().unwrap_or_else(PoisonError::into_inner);
        let (x, y) = position(area, place, layout.width, layout.height, scale);
        if let Ok(mut card) = CARD.lock() {
            *card = Some(Card {
                kind,
                title: title.to_owned(),
                text: text.to_owned(),
                layout,
            });
        }
        // The window owns the region from here on.
        SetWindowRgn(window, Some(outline(&layout)), true);
        let _ = SetLayeredWindowAttributes(window, COLORREF(0), 235, LWA_ALPHA);
        let _ = SetWindowPos(
            window,
            Some(HWND_TOPMOST),
            x,
            y,
            layout.width,
            layout.height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        let _ = InvalidateRect(Some(window), None, true);
        SetTimer(Some(window), TIMER_HIDE, seconds * 1_000, None);
    }
}

unsafe extern "system" fn window_proc(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_PAINT => {
            unsafe {
                let mut info = PAINTSTRUCT::default();
                let hdc = BeginPaint(window, &mut info);
                let theme = if OLED_THEME.load(Ordering::Relaxed) {
                    &OLED
                } else {
                    &BLUE_GREY
                };
                if let Ok(card) = CARD.lock()
                    && let Some(card) = card.as_ref()
                {
                    paint(hdc, card, theme);
                }
                let _ = EndPaint(window, &info);
            }
            LRESULT(0)
        }
        WM_TIMER if wparam.0 == TIMER_HIDE => {
            unsafe {
                let _ = KillTimer(Some(window), TIMER_HIDE);
                let _ = ShowWindow(window, SW_HIDE);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use windows::Win32::Graphics::Gdi::{
        BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
        DeleteDC, GdiFlush, SelectClipRgn,
    };

    /// Folder for pictures of what the engine draws, to look at by eye.
    pub(crate) fn look_dir() -> Option<std::path::PathBuf> {
        let dir = std::path::PathBuf::from(std::env::var_os("LATCH_LOOK_DIR")?);
        std::fs::create_dir_all(&dir).unwrap();
        Some(dir)
    }

    /// `pixels` are top-down BGRA.
    pub(crate) fn write_bmp(path: &std::path::Path, width: i32, height: i32, pixels: &[u8]) {
        let mut file = b"BM".to_vec();
        for value in [54 + pixels.len() as i32, 0, 54, 40, width, -height] {
            file.extend_from_slice(&value.to_le_bytes());
        }
        file.extend_from_slice(&[1, 0, 32, 0]);
        file.extend_from_slice(&[0; 24]);
        file.extend_from_slice(pixels);
        std::fs::write(path, file).unwrap();
    }

    fn rect(left: i32, top: i32, right: i32, bottom: i32) -> RECT {
        RECT {
            left,
            top,
            right,
            bottom,
        }
    }

    /// In the order of `NotificationPosition::ALL`, for a 300 x 80 window.
    fn placed(work: RECT, sidebar: Option<RECT>) -> [(i32, i32); 5] {
        let area = free_area(work, sidebar, MIN_AREA_WIDTH);
        NotificationPosition::ALL.map(|place| position(area, place, 300, 80, 100))
    }

    /// The five places, from the x of the left, centred and right windows and the two y.
    fn places([left, centre, right]: [i32; 3], [top, bottom]: [i32; 2]) -> [(i32, i32); 5] {
        [
            (left, top),
            (centre, top),
            (right, top),
            (left, bottom),
            (right, bottom),
        ]
    }

    #[test]
    fn every_position_is_clear_of_the_sidebar() {
        let work = rect(0, 0, 1920, 1040);
        let (all, y) = (places([24, 810, 1596], [24, 936]), [24, 936]);
        assert_eq!(placed(work, None), all);
        let left = rect(0, 0, 380, 1080);
        assert_eq!(placed(work, Some(left)), places([404, 1000, 1596], y));
        let right = rect(1540, 0, 1920, 1080);
        assert_eq!(placed(work, Some(right)), places([24, 620, 1216], y));
        // Beside this monitor, not on it.
        for other in [
            rect(3460, 0, 3840, 1080),
            rect(1920, 0, 2300, 1080),
            rect(-380, 0, 0, 1080),
        ] {
            assert_eq!(placed(work, Some(other)), all);
        }
    }

    #[test]
    fn placement_works_left_of_and_above_the_primary_monitor() {
        let work = rect(-2560, -1440, 0, -40);
        let y = [-1416, -144];
        assert_eq!(placed(work, None), places([-2536, -1430, -324], y));
        let left = rect(-2560, -1440, -2180, 0);
        assert_eq!(placed(work, Some(left)), places([-2156, -1240, -324], y));
        let right = rect(-380, -1440, 0, 0);
        assert_eq!(placed(work, Some(right)), places([-2536, -1620, -704], y));
    }

    #[test]
    fn narrow_monitors_limit_the_text() {
        let work = rect(0, 0, 800, 1280);
        assert_eq!(text_width_limit(work, 100), 360);
        let beside = free_area(work, Some(rect(420, 0, 800, 1280)), MIN_AREA_WIDTH);
        let width = text_width_limit(beside, 100) + TEXT_LEFT + PAD_RIGHT;
        // As wide as fits between the margins, so every position is at the same x.
        for place in NotificationPosition::ALL {
            let (x, _) = position(beside, place, width, 80, 100);
            assert_eq!((x, x + width), (MARGIN, 420 - MARGIN), "{place:?}");
        }
        // No usable room beside it: the whole work area again.
        let covered = free_area(work, Some(rect(100, 0, 800, 1280)), MIN_AREA_WIDTH);
        assert_eq!((covered.left, covered.right), (0, 800));
    }

    /// The card as the window would show it, over a plain stand-in for the game.
    fn render(
        kind: NotificationKind,
        title: &str,
        text: &str,
        scale: i32,
        theme: &Palette,
    ) -> (Layout, Vec<u8>) {
        unsafe {
            let hdc = CreateCompatibleDC(None);
            let limit = text_width_limit(rect(0, 0, 40_000, 2_000), scale);
            let layout = layout(hdc, title, text, limit, scale);
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: layout.width,
                    biHeight: -layout.height,
                    biPlanes: 1,
                    biBitCount: 32,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bitmap =
                CreateDIBSection(Some(hdc), &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
            let old = SelectObject(hdc, HGDIOBJ(bitmap.0));
            fill(hdc, rect(0, 0, layout.width, layout.height), 0x6a7a5c);
            let region = outline(&layout);
            SelectClipRgn(hdc, Some(region));
            let card = Card {
                kind,
                title: title.to_owned(),
                text: text.to_owned(),
                layout,
            };
            paint(hdc, &card, theme);
            let _ = GdiFlush();
            let length = (layout.width * layout.height * 4) as usize;
            let pixels = std::slice::from_raw_parts(bits.cast::<u8>(), length).to_vec();
            SelectObject(hdc, old);
            let _ = DeleteObject(HGDIOBJ(region.0));
            let _ = DeleteObject(HGDIOBJ(bitmap.0));
            let _ = DeleteDC(hdc);
            (layout, pixels)
        }
    }

    #[test]
    fn long_text_wraps_to_three_lines_at_every_scale() {
        use NotificationKind as Kind;
        let long = "could not create F:\\Videos\\Latch\\A game with a rather long name\\A_game_with_a_rather_long_name_2026-12-25_21-14-03_Replay.mkv: the system cannot find the path specified (os error 3). ".repeat(3);
        let cases = [
            (
                Kind::Info,
                "Saving replay",
                "Writing the buffered footage...",
            ),
            (
                Kind::ReplaySaved,
                "Replay saved",
                "Saved last 1m 30s to valheim folder",
            ),
            (Kind::RecordingStarted, "Recording started", "valheim.exe"),
            (Kind::Error, "Replay save failed", long.as_str()),
            (Kind::ReplayOff, "Instant Replay paused", "valheim.exe"),
        ];
        let dir = look_dir();
        for scale in [100, 150, 200, 300] {
            let one_line = render(Kind::Info, "A", "A", scale, &BLUE_GREY).0;
            let line = one_line.body.bottom - one_line.body.top;
            for (index, (kind, title, text)) in cases.iter().enumerate() {
                for (theme_name, theme) in [("blue_grey", &BLUE_GREY), ("oled", &OLED)] {
                    let (layout, pixels) = render(*kind, title, text, scale, theme);
                    assert!(layout.width <= scaled(MAX_TEXT_WIDTH + TEXT_LEFT + PAD_RIGHT, scale));
                    let body = layout.body.bottom - layout.body.top;
                    let lines = if *kind == Kind::Error { BODY_LINES } else { 1 };
                    assert_eq!(body, line * lines, "{title} at {scale} %");
                    if let Some(dir) = &dir {
                        let name = format!("note-{theme_name}-{scale}-{index}.bmp");
                        write_bmp(&dir.join(name), layout.width, layout.height, &pixels);
                    }
                }
            }
        }
    }

    #[test]
    fn colours_are_given_to_gdi_as_bgr() {
        assert_eq!(colour(0x12_34_56).0, 0x56_34_12);
    }
}
