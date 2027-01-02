//! Draws the performance monitor (bar or panel) and the status indicators into pictures.
//!
//! On the CPU, with Direct2D's software renderer into a bitmap in memory: this happens a few times a
//! second, and a graphics device of its own would cost the game more. Direct2D draws only what is in
//! front; the card behind it and the shadow that keeps text readable without a card are added here.
//!
//! A value that is `None` is left out. Values that change have a reserved width, so nothing moves
//! when their digits do.

use std::collections::HashMap;

use latch_hook::MONITOR_PIXEL_BYTES;
use latch_shared::{MonitorConfig, MonitorDetail, MonitorView, ScreenPosition, Theme};
use windows::Win32::Foundation::{E_FAIL, RECT};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_FIGURE_BEGIN,
    D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END, D2D1_FIGURE_END_CLOSED,
    D2D1_FIGURE_END_OPEN, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_ARC_SEGMENT, D2D1_ARC_SIZE_LARGE, D2D1_ARC_SIZE_SMALL, D2D1_CAP_STYLE_ROUND,
    D2D1_DRAW_TEXT_OPTIONS_NONE, D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_LINE_JOIN_ROUND, D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_SOFTWARE,
    D2D1_ROUNDED_RECT, D2D1_STROKE_STYLE_PROPERTIES, D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1DCRenderTarget, ID2D1Factory,
    ID2D1GeometrySink, ID2D1SolidColorBrush, ID2D1StrokeStyle,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_FEATURE, DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES,
    DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL, DWRITE_FONT_WEIGHT, DWRITE_LINE_METRICS,
    DWRITE_TEXT_METRICS, DWRITE_TEXT_RANGE, DWRITE_WORD_WRAPPING_NO_WRAP, DWriteCreateFactory,
    IDWriteFactory, IDWriteFontCollection, IDWriteTextFormat, IDWriteTextLayout,
    IDWriteTextLayout1, IDWriteTypography,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::{
    BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC,
    DeleteObject, GdiFlush, HBITMAP, HDC, SelectObject,
};
use windows::core::{Error, HSTRING, Interface, PCWSTR, Result, w};

use super::values::{
    DlssValues, FrameValues, HardwareValues, Indicators, Picture, Upscaling, Values,
};

/// Direct2D's point type belongs to a crate this one does not name.
macro_rules! point {
    ($x:expr, $y:expr) => {{
        let mut point = D2D1_ELLIPSE::default().point;
        (point.X, point.Y) = ($x, $y);
        point
    }};
}

/// Distance to the edges of the screen, in logical pixels.
const MARGIN: f32 = 16.0;
/// Highest frame time in the graph, and the one for games that are slower than that anyway.
const GRAPH_MS: f32 = 33.0;
const SLOW_GRAPH_MS: f32 = 100.0;

/// Everything a drawing depends on.
pub struct Scene<'a> {
    pub config: &'a MonitorConfig,
    pub values: &'a Values,
    /// Only those that are switched on.
    pub indicators: &'a Indicators,
    pub indicators_position: ScreenPosition,
    pub theme: Theme,
    /// Physical pixels of the target for one logical pixel: 1.5 on a display set to 150 %. For a game
    /// whose back buffer is stretched to its window, times back buffer size / window size.
    pub scale: f32,
    /// Size of the display or back buffer, in its pixels.
    pub screen: (u32, u32),
}

/// A picture and its top left corner within the screen.
#[derive(Debug, Clone, PartialEq)]
pub struct Placed {
    pub picture: Picture,
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Drawing {
    /// The same as last time: keep what is on screen.
    Unchanged,
    /// Nothing to show: hide it.
    Nothing,
    /// One, or two when the indicators are apart from the monitor.
    Pictures(Vec<Placed>),
}

/// The colours of `latch-shared/ui/theme.slint` used here, as 0xRRGGBB.
#[derive(Clone, Copy, PartialEq)]
struct Palette {
    /// `side` there.
    card: u32,
    text: u32,
    dim: u32,
}

const BLUE_GREY: Palette = Palette {
    card: 0x0e1217,
    text: 0xe7ecf3,
    dim: 0xa3afbe,
};
const OLED: Palette = Palette {
    card: 0x000000,
    text: 0xdfe4ea,
    dim: 0x9ba6b3,
};

#[derive(Clone, Copy, PartialEq)]
enum Ink {
    Text,
    Dim,
    Accent,
    Recording,
    Ok,
    Warning,
    /// Lines and the empty part of a load bar.
    White,
}

impl Ink {
    fn rgb(self, palette: &Palette) -> u32 {
        match self {
            Self::Text => palette.text,
            Self::Dim => palette.dim,
            Self::Accent => 0x5aa7ff,
            Self::Recording => 0xf0564a,
            Self::Ok => 0x3fb96b,
            Self::Warning => 0xe0a83a,
            Self::White => 0xffffff,
        }
    }
}

/// Size in em and weight.
#[derive(Clone, Copy, PartialEq)]
struct Font(f32, i32);

const VALUE: Font = Font(1.0, 650);
const NAME: Font = Font(1.0, 400);
const BIG: Font = Font(3.0, 700);
const BAR_LABEL: Font = Font(0.85, 600);
const BAR_UNIT: Font = Font(0.85, 400);
/// The second line of a row in the panel.
const SMALL: Font = Font(0.92, 400);

#[derive(Clone, Copy, PartialEq)]
enum Icon {
    Replay,
    Microphone,
    Warning,
}

/// In pixels of the picture.
#[derive(Clone, PartialEq)]
enum Shape {
    Text {
        font: Font,
        size: f32,
        text: String,
        x: f32,
        baseline: f32,
        ink: Ink,
    },
    /// Filled, or outlined with the width.
    Rect {
        area: [f32; 4],
        radius: f32,
        outline: Option<f32>,
        ink: Ink,
        alpha: f32,
    },
    Icon {
        icon: Icon,
        x: f32,
        y: f32,
        size: f32,
        ink: Ink,
    },
    /// Heights from 0 (bottom) to 1; `None` is a gap.
    Graph {
        area: [f32; 4],
        heights: Vec<Option<f32>>,
        filled: bool,
        width: f32,
    },
}

/// One card with its content.
#[derive(Clone, PartialEq)]
struct Part {
    shapes: Vec<Shape>,
    width: u32,
    height: u32,
    x: i32,
    y: i32,
    radius: f32,
    /// Pixels of the picture for one logical pixel.
    px: f32,
}

impl Part {
    fn bytes(&self) -> usize {
        self.width as usize * self.height as usize * 4
    }
}

/// What the pixels depend on besides the parts.
#[derive(Clone, Copy, PartialEq)]
struct Look {
    palette: Palette,
    /// 0 to 1.
    background: f32,
    contrast: f32,
}

/// Belongs to the thread that made it.
pub struct Renderer {
    direct2d: ID2D1Factory,
    stroke: ID2D1StrokeStyle,
    type_setter: TypeSetter,
    target: Option<Target>,
    last: Option<(Vec<Part>, Look)>,
}

impl Renderer {
    pub fn new() -> Result<Self> {
        unsafe {
            let direct2d: ID2D1Factory =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let round = D2D1_STROKE_STYLE_PROPERTIES {
                startCap: D2D1_CAP_STYLE_ROUND,
                endCap: D2D1_CAP_STYLE_ROUND,
                dashCap: D2D1_CAP_STYLE_ROUND,
                lineJoin: D2D1_LINE_JOIN_ROUND,
                miterLimit: 1.0,
                ..Default::default()
            };
            Ok(Self {
                stroke: direct2d.CreateStrokeStyle(&round, None)?,
                direct2d,
                type_setter: TypeSetter::new()?,
                target: None,
                last: None,
            })
        }
    }

    /// The next drawing is made even if nothing changed, for a target that has no picture yet.
    pub fn forget(&mut self) {
        self.last = None;
    }

    pub fn draw(&mut self, scene: &Scene) -> Result<Drawing> {
        let parts = self.parts(scene)?;
        self.type_setter.drop_unused();
        if parts.is_empty() {
            self.last = None;
            return Ok(Drawing::Nothing);
        }
        let mut palette = match scene.theme {
            Theme::BlueGrey => BLUE_GREY,
            Theme::Oled => OLED,
        };
        let background = scene.config.background.min(100) as f32 / 100.0;
        // Grey text needs the card: without one it gets as bright as the values.
        palette.dim = mix(palette.dim, palette.text, 1.0 - 2.0 * background);
        let look = Look {
            palette,
            background,
            contrast: scene.config.contrast.min(100) as f32 / 100.0,
        };
        let now = (parts, look);
        if self.last.as_ref() == Some(&now) {
            return Ok(Drawing::Unchanged);
        }
        self.last = None;
        let mut pictures = Vec::with_capacity(now.0.len());
        for part in &now.0 {
            match self.paint(part, &look) {
                Ok(picture) => pictures.push(Placed {
                    picture,
                    x: part.x,
                    y: part.y,
                }),
                Err(error) => {
                    self.target = None;
                    return Err(error);
                }
            }
        }
        self.last = Some(now);
        Ok(Drawing::Pictures(pictures))
    }

    fn parts(&mut self, scene: &Scene) -> Result<Vec<Part>> {
        let config = scene.config;
        let none = Indicators::default();
        let has_indicators = *scene.indicators != none;
        let together = has_indicators && config.position == scene.indicators_position;
        let joined = if together { scene.indicators } else { &none };
        let Some(monitor) = self.fit(scene, config.position, |sheet| {
            sheet.monitor(config, scene.values, joined)
        })?
        else {
            let alone = self.fit(scene, scene.indicators_position, |sheet| {
                sheet.indicators_alone(scene.indicators)
            })?;
            return Ok(alone.into_iter().collect());
        };
        if together || !has_indicators {
            return Ok(vec![monitor]);
        }
        let apart = self.fit(scene, scene.indicators_position, |sheet| {
            sheet.indicators_alone(scene.indicators)
        })?;
        let Some(apart) = apart else {
            return Ok(vec![monitor]);
        };
        let too_large = monitor.bytes() + apart.bytes() > MONITOR_PIXEL_BYTES;
        if too_large || overlap(rect(&monitor), rect(&apart)) {
            let joined = self.fit(scene, config.position, |sheet| {
                sheet.monitor(config, scene.values, scene.indicators)
            })?;
            return Ok(joined.into_iter().collect());
        }
        Ok(vec![monitor, apart])
    }

    /// Lays a card out, smaller than asked for if the screen or `MONITOR_PIXEL_BYTES` has no room.
    fn fit(
        &mut self,
        scene: &Scene,
        position: ScreenPosition,
        lay_out: impl Fn(&mut Sheet) -> Result<Option<(f32, f32, f32)>>,
    ) -> Result<Option<Part>> {
        let mut scale = scene.scale.clamp(0.25, 8.0);
        let room = |size: u32, scale: f32| (size as f32 - 2.0 * MARGIN * scale).max(16.0);
        let mut tries = 0;
        loop {
            let mut sheet = Sheet {
                type_setter: &mut self.type_setter,
                em: scene.config.text_size as f32 * scale,
                px: scale,
                shapes: Vec::new(),
            };
            let Some((width, height, radius)) = lay_out(&mut sheet)? else {
                return Ok(None);
            };
            let shapes = sheet.shapes;
            let (width, height) = (width.ceil(), height.ceil());
            let share = (room(scene.screen.0, scale) / width)
                .min(room(scene.screen.1, scale) / height)
                .min((MONITOR_PIXEL_BYTES as f32 / (width * height * 4.0)).sqrt());
            if share < 1.0 && tries < 8 {
                scale *= share * 0.995;
                tries += 1;
                continue;
            }
            let size = (width as u32, height as u32);
            let margin = (MARGIN * scale).round() as i32;
            let (x, y) = place(position, size, scene.screen, margin);
            let part = Part {
                shapes,
                width: size.0,
                height: size.1,
                x,
                y,
                radius,
                px: scale,
            };
            return if part.bytes() <= MONITOR_PIXEL_BYTES {
                Ok(Some(part))
            } else {
                Err(Error::new(E_FAIL, "the monitor's picture is too large"))
            };
        }
    }

    fn paint(&mut self, part: &Part, look: &Look) -> Result<Picture> {
        let suits = |target: &Target| target.size == (part.width, part.height);
        if !self.target.as_ref().is_some_and(suits) {
            self.target = None;
            self.target = Some(Target::new(&self.direct2d, part.width, part.height)?);
        }
        let Some(target) = &self.target else {
            return Err(E_FAIL.into());
        };
        unsafe {
            let area = RECT {
                left: 0,
                top: 0,
                right: part.width as i32,
                bottom: part.height as i32,
            };
            target.draw.BindDC(target.memory.0, &area)?;
            target.draw.BeginDraw();
            target.draw.Clear(None);
            let drawn = part
                .shapes
                .iter()
                .try_for_each(|shape| self.shape(target, shape, &look.palette));
            target.draw.EndDraw(None, None)?;
            drawn?;
            let _ = GdiFlush();
            let front = std::slice::from_raw_parts(target.bits, part.bytes());
            Ok(Picture {
                width: part.width,
                height: part.height,
                pixels: compose(front, part, look),
            })
        }
    }

    unsafe fn shape(&self, target: &Target, shape: &Shape, palette: &Palette) -> Result<()> {
        let (draw, brush) = (&target.draw, &target.brush);
        let ink =
            |ink: Ink, alpha: f32| unsafe { brush.SetColor(&colour(ink.rgb(palette), alpha)) };
        unsafe {
            match shape {
                Shape::Text {
                    font,
                    size,
                    text,
                    x,
                    baseline,
                    ink: colour,
                } => {
                    let Some(set) = self.type_setter.get(*font, *size, text) else {
                        return Ok(());
                    };
                    ink(*colour, 1.0);
                    let corner = point!(*x, baseline.floor() - set.baseline);
                    draw.DrawTextLayout(corner, &set.layout, brush, D2D1_DRAW_TEXT_OPTIONS_NONE);
                }
                Shape::Rect {
                    area,
                    radius,
                    outline,
                    ink: colour,
                    alpha,
                } => {
                    ink(*colour, *alpha);
                    let inset = outline.unwrap_or(0.0) / 2.0;
                    let rect = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: area[0] + inset,
                            top: area[1] + inset,
                            right: area[0] + area[2] - inset,
                            bottom: area[1] + area[3] - inset,
                        },
                        radiusX: *radius,
                        radiusY: *radius,
                    };
                    match outline {
                        Some(width) => draw.DrawRoundedRectangle(&rect, brush, *width, None),
                        None => draw.FillRoundedRectangle(&rect, brush),
                    }
                }
                Shape::Icon {
                    icon,
                    x,
                    y,
                    size,
                    ink: colour,
                } => {
                    ink(*colour, 1.0);
                    self.icon(target, *icon, *x, *y, *size / 16.0)?;
                }
                Shape::Graph {
                    area,
                    heights,
                    filled,
                    width,
                } => self.graph(target, *area, heights, *filled, *width, palette)?,
            }
        }
        Ok(())
    }

    /// The icons of the mock-ups, on a grid of 16 x 16.
    unsafe fn icon(&self, target: &Target, icon: Icon, x: f32, y: f32, unit: f32) -> Result<()> {
        let at = |dx: f32, dy: f32| point!(x + dx * unit, y + dy * unit);
        let line = |sink: &ID2D1GeometrySink, points: &[(f32, f32)], end: D2D1_FIGURE_END| unsafe {
            sink.BeginFigure(at(points[0].0, points[0].1), D2D1_FIGURE_BEGIN_HOLLOW);
            for (dx, dy) in &points[1..] {
                sink.AddLine(at(*dx, *dy));
            }
            sink.EndFigure(end);
        };
        let arc = |sink: &ID2D1GeometrySink, from: (f32, f32), to: (f32, f32), radius, large| unsafe {
            sink.BeginFigure(at(from.0, from.1), D2D1_FIGURE_BEGIN_HOLLOW);
            sink.AddArc(&D2D1_ARC_SEGMENT {
                point: at(to.0, to.1),
                size: D2D_SIZE_F {
                    width: radius * unit,
                    height: radius * unit,
                },
                rotationAngle: 0.0,
                sweepDirection: D2D1_SWEEP_DIRECTION_COUNTER_CLOCKWISE,
                arcSize: if large {
                    D2D1_ARC_SIZE_LARGE
                } else {
                    D2D1_ARC_SIZE_SMALL
                },
            });
            sink.EndFigure(D2D1_FIGURE_END_OPEN);
        };
        unsafe {
            let path = self.direct2d.CreatePathGeometry()?;
            let sink = path.Open()?;
            let width = match icon {
                Icon::Replay => {
                    arc(&sink, (3.0, 8.0), (4.6, 4.3), 5.0, true);
                    line(
                        &sink,
                        &[(3.0, 2.2), (3.0, 5.2), (6.0, 5.2)],
                        D2D1_FIGURE_END_OPEN,
                    );
                    2.0
                }
                Icon::Microphone => {
                    arc(&sink, (3.2, 7.5), (12.8, 7.5), 4.8, false);
                    line(&sink, &[(8.0, 12.3), (8.0, 14.5)], D2D1_FIGURE_END_OPEN);
                    1.7
                }
                Icon::Warning => {
                    let triangle = [(8.0, 2.0), (14.5, 13.5), (1.5, 13.5)];
                    line(&sink, &triangle, D2D1_FIGURE_END_CLOSED);
                    line(&sink, &[(8.0, 6.5), (8.0, 9.5)], D2D1_FIGURE_END_OPEN);
                    line(&sink, &[(8.0, 11.6), (8.0, 11.7)], D2D1_FIGURE_END_OPEN);
                    1.8
                }
            };
            sink.Close()?;
            let (draw, brush) = (&target.draw, &target.brush);
            draw.DrawGeometry(&path, brush, width * unit, &self.stroke);
            if icon == Icon::Microphone {
                let body = D2D1_ROUNDED_RECT {
                    rect: D2D_RECT_F {
                        left: x + 5.8 * unit,
                        top: y + 1.5 * unit,
                        right: x + 10.2 * unit,
                        bottom: y + 9.5 * unit,
                    },
                    radiusX: 2.2 * unit,
                    radiusY: 2.2 * unit,
                };
                draw.DrawRoundedRectangle(&body, brush, width * unit, None);
            }
        }
        Ok(())
    }

    unsafe fn graph(
        &self,
        target: &Target,
        [x, y, width, height]: [f32; 4],
        heights: &[Option<f32>],
        filled: bool,
        stroke: f32,
        palette: &Palette,
    ) -> Result<()> {
        let step = width / (heights.len().max(2) - 1) as f32;
        let bottom = y + height;
        let trace = |begin: D2D1_FIGURE_BEGIN, end: D2D1_FIGURE_END, area: bool| unsafe {
            let path = self.direct2d.CreatePathGeometry()?;
            let sink = path.Open()?;
            let mut open = None;
            for (index, value) in heights.iter().chain([&None]).enumerate() {
                let along = x + step * index as f32;
                match (value, open) {
                    (Some(value), previous) => {
                        let here = point!(along, bottom - value * height);
                        if previous.is_some() {
                            sink.AddLine(here);
                        } else if area {
                            sink.BeginFigure(point!(along, bottom), begin);
                            sink.AddLine(here);
                        } else {
                            sink.BeginFigure(here, begin);
                        }
                        open = Some(along);
                    }
                    (None, Some(last)) => {
                        if area {
                            sink.AddLine(point!(last, bottom));
                        }
                        sink.EndFigure(end);
                        open = None;
                    }
                    (None, None) => {}
                }
            }
            sink.Close()?;
            Result::Ok(path)
        };
        unsafe {
            let (draw, brush) = (&target.draw, &target.brush);
            let blue = Ink::Accent.rgb(palette);
            if filled {
                let area = trace(D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_END_CLOSED, true)?;
                brush.SetColor(&colour(blue, 0.16));
                draw.FillGeometry(&area, brush, None);
            }
            let line = trace(D2D1_FIGURE_BEGIN_HOLLOW, D2D1_FIGURE_END_OPEN, false)?;
            brush.SetColor(&colour(blue, 1.0));
            draw.DrawGeometry(&line, brush, stroke, &self.stroke);
        }
        Ok(())
    }
}

/// The bitmap that Direct2D draws into.
struct Target {
    draw: ID2D1DCRenderTarget,
    brush: ID2D1SolidColorBrush,
    memory: Memory,
    bits: *mut u8,
    size: (u32, u32),
}

pub(super) struct Memory(pub(super) HDC, HBITMAP);

impl Drop for Memory {
    fn drop(&mut self) {
        unsafe {
            let _ = DeleteDC(self.0);
            let _ = DeleteObject(self.1.into());
        }
    }
}

impl Target {
    fn new(direct2d: &ID2D1Factory, width: u32, height: u32) -> Result<Self> {
        let properties = D2D1_RENDER_TARGET_PROPERTIES {
            r#type: D2D1_RENDER_TARGET_TYPE_SOFTWARE,
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            ..Default::default()
        };
        unsafe {
            let (memory, bits) = bitmap(width, height)?;
            let draw = direct2d.CreateDCRenderTarget(&properties)?;
            // ClearType has no alpha of its own.
            draw.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            Ok(Self {
                brush: draw.CreateSolidColorBrush(&D2D1_COLOR_F::default(), None)?,
                draw,
                memory,
                bits,
                size: (width, height),
            })
        }
    }
}

/// A top-down BGRA bitmap selected into a device context of its own.
pub(super) unsafe fn bitmap(width: u32, height: u32) -> Result<(Memory, *mut u8)> {
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width as i32,
            biHeight: -(height as i32),
            biPlanes: 1,
            biBitCount: 32,
            ..Default::default()
        },
        ..Default::default()
    };
    unsafe {
        let mut bits = std::ptr::null_mut();
        let handle = CreateDIBSection(None, &info, DIB_RGB_COLORS, &mut bits, None, 0)?;
        let memory = Memory(CreateCompatibleDC(None), handle);
        if memory.0.is_invalid() || SelectObject(memory.0, handle.into()).is_invalid() {
            return Err(E_FAIL.into());
        }
        Ok((memory, bits.cast()))
    }
}

/// The text laid out so far, kept from one drawing to the next.
struct TypeSetter {
    factory: IDWriteFactory,
    family: PCWSTR,
    figures: IDWriteTypography,
    formats: HashMap<(u32, i32), IDWriteTextFormat>,
    texts: HashMap<(u32, i32, String), SetText>,
}

struct SetText {
    layout: IDWriteTextLayout,
    width: f32,
    height: f32,
    /// From the top of the layout.
    baseline: f32,
    used: bool,
}

/// Sizes are compared as 1/64 pixels.
fn key(font: Font, size: f32) -> (u32, i32) {
    ((font.0 * size * 64.0).round() as u32, font.1)
}

impl TypeSetter {
    fn new() -> Result<Self> {
        unsafe {
            let factory: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let figures = factory.CreateTypography()?;
            figures.AddFontFeature(DWRITE_FONT_FEATURE {
                nameTag: DWRITE_FONT_FEATURE_TAG_TABULAR_FIGURES,
                parameter: 1,
            })?;
            let mut collection: Option<IDWriteFontCollection> = None;
            factory.GetSystemFontCollection(&mut collection, false)?;
            // Not on Windows 10.
            let modern = w!("Segoe UI Variable Text");
            let (mut index, mut exists) = (0, Default::default());
            if let Some(collection) = &collection {
                collection.FindFamilyName(modern, &mut index, &mut exists)?;
            }
            Ok(Self {
                factory,
                family: if exists.as_bool() {
                    modern
                } else {
                    w!("Segoe UI")
                },
                figures,
                formats: HashMap::new(),
                texts: HashMap::new(),
            })
        }
    }

    fn get(&self, font: Font, size: f32, text: &str) -> Option<&SetText> {
        let (pixels, weight) = key(font, size);
        self.texts.get(&(pixels, weight, text.to_owned()))
    }

    fn set(&mut self, font: Font, size: f32, text: &str) -> Result<&SetText> {
        let (pixels, weight) = key(font, size);
        let full_key = (pixels, weight, text.to_owned());
        if !self.texts.contains_key(&full_key) {
            let made = unsafe { self.lay_out(font, pixels, text)? };
            self.texts.insert(full_key.clone(), made);
        }
        let set = self.texts.get_mut(&full_key).ok_or(E_FAIL)?;
        set.used = true;
        Ok(set)
    }

    unsafe fn lay_out(&mut self, font: Font, pixels: u32, text: &str) -> Result<SetText> {
        let size = pixels as f32 / 64.0;
        unsafe {
            let format = match self.formats.get(&(pixels, font.1)) {
                Some(format) => format.clone(),
                None => {
                    let format = self.factory.CreateTextFormat(
                        self.family,
                        None,
                        DWRITE_FONT_WEIGHT(font.1),
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        size,
                        w!("en-us"),
                    )?;
                    format.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)?;
                    self.formats.insert((pixels, font.1), format.clone());
                    format
                }
            };
            let text = HSTRING::from(text);
            let whole = DWRITE_TEXT_RANGE {
                startPosition: 0,
                length: text.len() as u32,
            };
            let layout = self.factory.CreateTextLayout(&text, &format, 1e5, 1e4)?;
            layout.SetTypography(&self.figures, whole)?;
            if font == BIG {
                let layout: IDWriteTextLayout1 = layout.cast()?;
                layout.SetCharacterSpacing(0.0, -0.02 * size, 0.0, whole)?;
            }
            let mut metrics = DWRITE_TEXT_METRICS::default();
            layout.GetMetrics(&mut metrics)?;
            let (mut lines, mut count) = ([DWRITE_LINE_METRICS::default()], 0);
            layout.GetLineMetrics(Some(&mut lines), &mut count)?;
            Ok(SetText {
                layout,
                width: metrics.widthIncludingTrailingWhitespace,
                height: lines[0].height,
                baseline: lines[0].baseline,
                used: true,
            })
        }
    }

    fn drop_unused(&mut self) {
        self.texts.retain(|_, text| std::mem::take(&mut text.used));
        let texts = &self.texts;
        self.formats
            .retain(|key, _| texts.keys().any(|text| (text.0, text.1) == *key));
    }
}

/// A value of the bar.
#[derive(Default)]
struct Cell {
    label: &'static str,
    value: String,
    unit: String,
    /// The widest usual value and unit.
    room: (&'static str, &'static str),
    /// More space before and after, in em.
    around: (f32, f32),
}

/// A row of the panel with a load bar.
struct Load {
    label: &'static str,
    percent: Option<f32>,
    value: String,
    detail: String,
}

/// Measures of a row of indicators, in em.
struct RowStyle {
    font: Font,
    dot: f32,
    icon: f32,
    /// Between a mark and its text, and between indicators.
    inner: f32,
    gap: f32,
    named: bool,
}

/// Collects the shapes of one card. Sizes in the mock-ups are in em of the text size.
struct Sheet<'a> {
    type_setter: &'a mut TypeSetter,
    em: f32,
    px: f32,
    shapes: Vec<Shape>,
}

impl Sheet<'_> {
    fn width(&mut self, font: Font, text: &str) -> Result<f32> {
        if text.is_empty() {
            return Ok(0.0);
        }
        Ok(self.type_setter.set(font, self.em, text)?.width)
    }

    /// Baseline of a line of text in a box of this height, from the top of the box.
    fn baseline(&mut self, font: Font, height: f32) -> Result<f32> {
        let set = self.type_setter.set(font, self.em, "0")?;
        Ok((height - set.height) / 2.0 + set.baseline)
    }

    /// Returns the width.
    fn text(&mut self, font: Font, text: &str, x: f32, baseline: f32, ink: Ink) -> Result<f32> {
        let width = self.width(font, text)?;
        if !text.is_empty() {
            self.shapes.push(Shape::Text {
                font,
                size: self.em,
                text: text.to_owned(),
                x,
                baseline,
                ink,
            });
        }
        Ok(width)
    }

    fn text_right(
        &mut self,
        font: Font,
        text: &str,
        right: f32,
        base: f32,
        ink: Ink,
    ) -> Result<()> {
        let width = self.width(font, text)?;
        self.text(font, text, right - width, base, ink)?;
        Ok(())
    }

    fn fill(&mut self, area: [f32; 4], radius: f32, ink: Ink, alpha: f32) {
        self.shapes.push(Shape::Rect {
            area,
            radius,
            outline: None,
            ink,
            alpha,
        });
    }

    /// Width and height of the card, and the radius of its corners.
    fn monitor(
        &mut self,
        config: &MonitorConfig,
        values: &Values,
        indicators: &Indicators,
    ) -> Result<Option<(f32, f32, f32)>> {
        match config.view {
            MonitorView::Off => Ok(None),
            MonitorView::Bar => self.bar(config, values, indicators),
            MonitorView::Panel => self.panel(config, values, indicators),
        }
    }

    fn indicators_alone(&mut self, indicators: &Indicators) -> Result<Option<(f32, f32, f32)>> {
        let em = self.em;
        let (padding, height) = (0.8 * em, 2.25 * em);
        let style = RowStyle {
            font: Font(1.0, 600),
            dot: 0.73,
            icon: 1.13,
            inner: 0.65,
            gap: 0.65,
            named: false,
        };
        let end = self.indicators(indicators, &style, padding, height / 2.0)?;
        Ok(end.map(|end| (end + padding, height, 0.6 * em)))
    }

    /// Returns where the row ends, or `None` without any.
    fn indicators(
        &mut self,
        indicators: &Indicators,
        style: &RowStyle,
        left: f32,
        middle: f32,
    ) -> Result<Option<f32>> {
        let em = self.em;
        let baseline = middle + self.baseline(style.font, 0.0)?;
        let mut x = left;
        let mut end = None;
        if indicators.capture_lost {
            self.icon(Icon::Warning, x, middle, style.icon, Ink::Warning);
            x += (style.icon + style.inner) * em;
            x += self.text(style.font, "Not recording", x, baseline, Ink::Text)?;
            end = Some(x);
        } else if let Some(seconds) = indicators.recording {
            let size = style.dot * em;
            self.fill(
                [x, middle - size / 2.0, size, size],
                size / 2.0,
                Ink::Recording,
                1.0,
            );
            x += size + style.inner * em;
            let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
            let (text, room) = if hours == 0 {
                (format!("{minutes:02}:{seconds:02}"), "00:00")
            } else {
                (format!("{hours}:{minutes:02}:{seconds:02}"), "0:00:00")
            };
            let width = self.text(style.font, &text, x, baseline, Ink::Text)?;
            x += width.max(self.width(style.font, room)?);
            end = Some(x);
        }
        for (on, icon, ink, name) in [
            (indicators.replay, Icon::Replay, Ink::Ok, "Replay"),
            (indicators.microphone, Icon::Microphone, Ink::Text, "Mic"),
        ] {
            if !on {
                continue;
            }
            x = end.map_or(left, |end| end + style.gap * em);
            self.icon(icon, x, middle, style.icon, ink);
            x += style.icon * em;
            if style.named {
                x += style.inner * em;
                x += self.text(style.font, name, x, baseline, Ink::Text)?;
            }
            end = Some(x);
        }
        Ok(end)
    }

    fn icon(&mut self, icon: Icon, x: f32, middle: f32, size: f32, ink: Ink) {
        let size = size * self.em;
        self.shapes.push(Shape::Icon {
            icon,
            x,
            y: middle - size / 2.0,
            size,
            ink,
        });
    }

    fn bar(
        &mut self,
        config: &MonitorConfig,
        values: &Values,
        indicators: &Indicators,
    ) -> Result<Option<(f32, f32, f32)>> {
        let em = self.em;
        let (padding, gap, height) = (0.8 * em, 0.9 * em, 2.0 * em);
        let full = config.detail == MonitorDetail::Full;
        let after = after_graph(config.detail, &values.hardware);
        if values.frames.is_none() && after.is_empty() {
            return Ok(None);
        }
        let style = RowStyle {
            font: Font(1.0, 600),
            dot: 0.65,
            icon: 1.05,
            inner: 0.4,
            gap: 0.9,
            named: false,
        };
        // Where the next item starts.
        let mut x = padding;
        if let Some(end) = self.indicators(indicators, &style, x, height / 2.0)? {
            x = end + gap;
        }
        let base = self.baseline(VALUE, height)?;
        if let Some(frames) = &values.frames {
            let tag = values.dlss.as_ref().and_then(|dlss| dlss.frame_generation);
            let tag = tag.filter(|_| full).map(|times| format!("FG {times}×"));
            let details = config.detail > MonitorDetail::Fps;
            let fps = Cell {
                label: "FPS",
                value: format!("{:.0}", frames.fps),
                room: ("000", ""),
                around: (0.0, if details { 0.4 } else { 0.0 }),
                ..Default::default()
            };
            x = self.cell(&fps, x, base)? + gap;
            if let Some(tag) = tag {
                x = self.tag(&tag, x, height)? + gap;
            }
            if details {
                for cell in frame_cells(frames) {
                    x = self.cell(&cell, x, base)? + gap;
                }
                if config.graph && frames.graph.len() > 1 {
                    let area = [x, 0.35 * em, 8.0 * em, 1.3 * em];
                    self.graph(area, &frames.graph, false, 1.5);
                    x += area[2] + gap;
                }
            }
        }
        for cell in after {
            x = self.cell(&cell, x, base)? + gap;
        }
        Ok(Some((x - gap + padding, height, 0.45 * em)))
    }

    /// Returns where it ends.
    fn cell(&mut self, cell: &Cell, x: f32, baseline: f32) -> Result<f32> {
        let gap = 0.4 * self.em;
        let mut x = x + cell.around.0 * self.em;
        if !cell.label.is_empty() {
            x += self.text(BAR_LABEL, cell.label, x, baseline, Ink::Dim)? + gap;
        }
        let mut room = 0.0;
        let mut at = x;
        if !cell.value.is_empty() {
            let width = self.text(VALUE, &cell.value, at, baseline, Ink::Text)?;
            room += width.max(self.width(VALUE, cell.room.0)?);
            at += width;
        }
        if !cell.unit.is_empty() {
            if !cell.value.is_empty() {
                (at, room) = (at + gap, room + gap);
            }
            let width = self.text(BAR_UNIT, &cell.unit, at, baseline, Ink::Dim)?;
            room += width.max(self.width(BAR_UNIT, cell.room.1)?);
        }
        Ok(x + room + cell.around.1 * self.em)
    }

    fn tag(&mut self, tag: &str, x: f32, height: f32) -> Result<f32> {
        // Closer to the FPS, which it belongs to.
        const TAG: Font = Font(0.8, 600);
        let em = self.em;
        let x = x - 0.4 * em;
        let padding = 0.32 * em + self.px;
        let width = self.width(TAG, tag)? + 2.0 * padding;
        let tall = 1.04 * em + 2.0 * self.px;
        self.shapes.push(Shape::Rect {
            area: [x, (height - tall) / 2.0, width, tall],
            radius: 0.28 * em,
            outline: Some(self.px),
            ink: Ink::Dim,
            alpha: 0.6,
        });
        let own = self.baseline(TAG, height)?;
        self.text(TAG, tag, x + padding, own, Ink::Dim)?;
        Ok(x + width)
    }

    fn graph(&mut self, area: [f32; 4], times: &[f32], filled: bool, width: f32) {
        let top = graph_top(times);
        let height = |ms: &f32| (*ms > 0.0).then(|| (ms / top).min(1.0));
        self.shapes.push(Shape::Graph {
            area,
            heights: times.iter().map(height).collect(),
            filled,
            width: width * self.px,
        });
    }

    fn panel(
        &mut self,
        config: &MonitorConfig,
        values: &Values,
        indicators: &Indicators,
    ) -> Result<Option<(f32, f32, f32)>> {
        let em = self.em;
        let details = config.detail > MonitorDetail::Fps;
        let loads = loads(config.detail, &values.hardware);
        let rows = if config.detail == MonitorDetail::Full {
            scaling_rows(values)
        } else {
            Vec::new()
        };
        if values.frames.is_none() && loads.is_empty() && rows.is_empty() {
            return Ok(None);
        }
        let (left, gap) = (1.1 * em, 0.75 * em);
        let mut right = 21.9 * em;
        let mut y = 0.9 * em;
        let mut first = true;

        let style = RowStyle {
            font: Font(0.92, 600),
            dot: 0.644,
            icon: 1.01,
            inner: 0.37,
            gap: 0.83,
            named: true,
        };
        let line = 1.196 * em;
        let status_end = self.indicators(indicators, &style, left, y + line / 2.0)?;
        if status_end.is_some() {
            y += line + gap;
            first = false;
        }
        if let Some(frames) = &values.frames {
            let height = 2.9 * em;
            let base = y + height - 1.3 * em + self.baseline(VALUE, 1.3 * em)?;
            let fps = format!("{:.0}", frames.fps);
            let width = self.text(BIG, &fps, left, base, Ink::Text)?;
            let unit = Font(1.0, 600);
            let unit_width =
                self.text(unit, "FPS", left + width + 0.4 * em, base, Ink::Dim)? + 0.4 * em;
            if details {
                let second = y + height - line;
                let lower = second + self.baseline(SMALL, line)?;
                self.text_right(SMALL, "frame time", right, lower, Ink::Dim)?;
                let font = Font(1.35, 650);
                let upper = second - 1.485 * em + self.baseline(font, 1.485 * em)?;
                let time = format!("{} ms", milliseconds(frames.frame_ms));
                self.text_right(font, &time, right, upper, Ink::Text)?;
            } else {
                let widest = left + width.max(self.width(BIG, "000")?) + unit_width;
                right = status_end.map_or(widest, |end| end.max(widest));
            }
            y += height + gap;
            first = false;
            if details {
                if config.graph && frames.graph.len() > 1 {
                    let area = [left, y, right - left, 4.0 * em];
                    let font = Font(0.85, 400);
                    let base = y - 0.25 * em + self.baseline(font, 1.105 * em)?;
                    let top = format!("{:.0} ms", graph_top(&frames.graph));
                    self.text_right(font, &top, right, base, Ink::Dim)?;
                    self.graph(area, &frames.graph, true, 1.6);
                    y += area[3];
                    self.line(left, right, y, 0.18);
                    y += self.px + gap;
                }
                self.statistics(config.detail, frames, left, right, y)?;
                y += 2.574 * em + gap;
            }
        }
        if !loads.is_empty() {
            if !first {
                self.line(left, right, y, 0.14);
                y += self.px + gap;
            }
            y = self.loads(&loads, config.detail, left, right, y)? + gap;
            first = false;
        }
        if !rows.is_empty() {
            if !first {
                self.line(left, right, y, 0.14);
                y += self.px + gap;
            }
            for (index, (name, value, more)) in rows.iter().enumerate() {
                if index > 0 {
                    y += 0.5 * em;
                }
                let base = y + self.baseline(NAME, 1.3 * em)?;
                self.text(NAME, name, left, base, Ink::Dim)?;
                self.text_right(VALUE, value, right, base, Ink::Text)?;
                y += 1.3 * em;
                if !more.is_empty() {
                    let base = y + self.baseline(SMALL, line)?;
                    self.text(SMALL, more, left, base, Ink::Dim)?;
                    y += line;
                }
            }
            y += gap;
        }
        Ok(Some((right + left, y - gap + em, 0.8 * em)))
    }

    fn line(&mut self, left: f32, right: f32, y: f32, alpha: f32) {
        let thick = self.px.round().max(1.0);
        self.fill(
            [left, y.round(), right - left, thick],
            0.0,
            Ink::White,
            alpha,
        );
    }

    /// Columns with equal space between them.
    fn statistics(
        &mut self,
        detail: MonitorDetail,
        frames: &FrameValues,
        left: f32,
        right: f32,
        y: f32,
    ) -> Result<()> {
        const LABEL: Font = Font(0.88, 400);
        const FIGURE: Font = Font(1.1, 650);
        let em = self.em;
        let full = detail == MonitorDetail::Full;
        let whole = |value: Option<f32>| value.map(|value| format!("{value:.0}"));
        let longest = frames
            .longest_ms
            .map(|ms| format!("{} ms", milliseconds(ms)));
        let columns = [
            ("Average", whole(frames.average_fps), "000"),
            ("1% low", whole(frames.low_1), "000"),
            ("0.1% low", whole(frames.low_01.filter(|_| full)), "000"),
            ("Longest", longest, "00.0 ms"),
        ];
        let mut shown = Vec::new();
        let mut used = 0.0;
        for (label, value, room) in columns {
            let Some(value) = value else { continue };
            let width = self
                .width(LABEL, label)?
                .max(self.width(FIGURE, room)?)
                .max(self.width(FIGURE, &value)?);
            used += width;
            shown.push((label, value, width));
        }
        let gap = (right - left - used) / (shown.len().max(2) - 1) as f32;
        let upper = y + self.baseline(LABEL, 1.144 * em)?;
        let lower = y + 1.144 * em + self.baseline(FIGURE, 1.43 * em)?;
        let mut x = left;
        for (label, value, width) in shown {
            self.text(LABEL, label, x, upper, Ink::Dim)?;
            self.text(FIGURE, &value, x, lower, Ink::Text)?;
            x += width + gap;
        }
        Ok(())
    }

    fn loads(
        &mut self,
        loads: &[Load],
        detail: MonitorDetail,
        left: f32,
        right: f32,
        mut y: f32,
    ) -> Result<f32> {
        let em = self.em;
        let full = detail == MonitorDetail::Full;
        let mut room = if full { 6.6 * em } else { 2.8 * em };
        for load in loads {
            room = room.max(self.width(VALUE, &load.value)?);
        }
        let start = left + 6.3 * em;
        let track = right - room - 0.7 * em - start;
        for (index, load) in loads.iter().enumerate() {
            if index > 0 {
                y += 0.5 * em;
            }
            let base = y + self.baseline(NAME, 1.3 * em)?;
            self.text(NAME, load.label, left, base, Ink::Dim)?;
            self.text_right(VALUE, &load.value, right, base, Ink::Text)?;
            if let Some(percent) = load.percent {
                let tall = (0.32 * em).round().max(1.0);
                let top = (y + 0.65 * em - tall / 2.0).round();
                self.fill([start, top, track, tall], tall / 2.0, Ink::White, 0.14);
                let filled = (track * percent.clamp(0.0, 100.0) / 100.0).round();
                if filled >= 1.0 {
                    let filled = filled.max(tall);
                    self.fill([start, top, filled, tall], tall / 2.0, Ink::Accent, 1.0);
                }
            }
            // Without a value the details take its place.
            if !load.value.is_empty() {
                y += 1.3 * em;
            }
            if !load.detail.is_empty() {
                let tall = if load.value.is_empty() { 1.3 } else { 1.196 } * em;
                let base = y + self.baseline(SMALL, tall)?;
                self.text(SMALL, &load.detail, start, base, Ink::Dim)?;
                y += tall;
            }
        }
        Ok(y)
    }
}

/// One decimal below 100, so the width stays.
fn milliseconds(ms: f32) -> String {
    if ms < 99.95 {
        format!("{ms:.1}")
    } else {
        format!("{ms:.0}")
    }
}

fn gigabytes(bytes: u64) -> f64 {
    bytes as f64 / f64::from(1 << 30)
}

fn frame_cells(frames: &FrameValues) -> Vec<Cell> {
    let mut cells = vec![Cell {
        value: milliseconds(frames.frame_ms),
        unit: "ms".into(),
        room: ("00.0", ""),
        around: (0.4, 0.0),
        ..Default::default()
    }];
    if let Some(low) = frames.low_1 {
        cells.push(Cell {
            label: "1% low",
            value: format!("{low:.0}"),
            room: ("000", ""),
            ..Default::default()
        });
    }
    cells
}

fn after_graph(detail: MonitorDetail, hardware: &HardwareValues) -> Vec<Cell> {
    let mut cells = Vec::new();
    if detail < MonitorDetail::Usage {
        return cells;
    }
    let full = detail == MonitorDetail::Full;
    let percent = |value: Option<f32>| value.map(|value| format!("{value:.0}%"));
    let celsius = hardware.gpu_celsius.filter(|_| full);
    for (label, value, unit) in [
        ("GPU", percent(hardware.gpu_load), celsius),
        ("CPU", percent(hardware.cpu_load), None),
    ] {
        if value.is_some() || unit.is_some() {
            cells.push(Cell {
                label,
                value: value.unwrap_or_default(),
                unit: unit.map(|unit| format!("{unit} °C")).unwrap_or_default(),
                room: ("000%", "00 °C"),
                ..Default::default()
            });
        }
    }
    for (label, used, total) in [
        ("VRAM", hardware.vram_used, hardware.vram_total),
        ("RAM", hardware.ram_used, hardware.ram_total),
    ] {
        if let Some(used) = used.filter(|_| full) {
            let total = total.map(gigabytes);
            cells.push(Cell {
                label,
                value: format!("{:.1}", gigabytes(used)),
                unit: total.map_or("GB".into(), |total| format!("/ {total:.0} GB")),
                room: match total {
                    Some(total) if total < 9.5 => ("0.0", ""),
                    Some(total) if total >= 99.5 => ("000.0", ""),
                    _ => ("00.0", ""),
                },
                ..Default::default()
            });
        }
    }
    cells
}

fn loads(detail: MonitorDetail, hardware: &HardwareValues) -> Vec<Load> {
    if detail < MonitorDetail::Usage {
        return Vec::new();
    }
    let full = detail == MonitorDetail::Full;
    let mut gpu = Vec::new();
    if full {
        gpu.extend(hardware.gpu_celsius.map(|value| format!("{value} °C")));
        gpu.extend(
            hardware
                .gpu_mhz
                .map(|value| format!("{:.2} GHz", value as f32 / 1000.0)),
        );
        gpu.extend(hardware.gpu_watts.map(|value| format!("{value:.0} W")));
    }
    let percent = |label, value: Option<f32>, detail| Load {
        label,
        percent: value,
        value: value
            .map(|value| format!("{value:.0}%"))
            .unwrap_or_default(),
        detail,
    };
    let memory = |label, used: Option<u64>, total: Option<u64>, game: Option<u64>| {
        let share = |used: u64, total: u64| used as f32 * 100.0 / total.max(1) as f32;
        let value = |used: u64| match total {
            Some(total) => format!("{:.1} / {:.0} GB", gigabytes(used), gigabytes(total)),
            None => format!("{:.1} GB", gigabytes(used)),
        };
        Load {
            label,
            percent: used.zip(total).map(|(used, total)| share(used, total)),
            value: used.map(value).unwrap_or_default(),
            detail: game
                .map(|game| match gigabytes(game) {
                    small if small < 1.0 => format!("Game {:.0} MB", 1024.0 * small),
                    large => format!("Game {large:.1} GB"),
                })
                .unwrap_or_default(),
        }
    };
    let mut loads = vec![
        percent("GPU", hardware.gpu_load, gpu.join(" · ")),
        percent("CPU", hardware.cpu_load, String::new()),
        percent("Busiest core", hardware.busiest_core, String::new()),
    ];
    if full {
        let h = hardware;
        loads.push(memory("VRAM", h.vram_used, h.vram_total, h.vram_game));
        loads.push(memory("RAM", h.ram_used, h.ram_total, h.ram_game));
    }
    loads.retain(|load| !load.value.is_empty() || !load.detail.is_empty());
    loads
}

/// Name, value and second line of the rows about DLSS and the resolution.
fn scaling_rows(values: &Values) -> Vec<(String, String, String)> {
    let mut rows = Vec::new();
    let nothing = DlssValues::default();
    let dlss = values.dlss.as_ref().unwrap_or(&nothing);
    let name = match &dlss.version {
        Some(version) => format!("DLSS {version}"),
        None => "DLSS".into(),
    };
    if let Some(active) = dlss.active {
        let mode = match (&dlss.mode, active) {
            (_, Upscaling::Dlaa) => Some("DLAA".to_owned()),
            (mode, _) => mode.clone(),
        };
        let preset = dlss.preset.map(|preset| match mode {
            Some(_) => format!("preset {preset}"),
            None => format!("Preset {preset}"),
        });
        let mode: Vec<String> = mode.into_iter().chain(preset).collect();
        let kind = match active {
            Upscaling::SuperResolution => "Super Resolution",
            Upscaling::RayReconstruction => "Super Resolution, Ray Reconstruction",
            Upscaling::Dlaa => "",
        };
        rows.push((name, mode.join(", "), kind.into()));
    } else if dlss.version.is_some() {
        rows.push((format!("{name} loaded"), String::new(), String::new()));
    }
    let size = |(width, height): (u32, u32)| format!("{width} × {height}");
    let output = dlss.output_size.or(values.resolution);
    let render = dlss.render_size.filter(|_| dlss.active.is_some());
    let resolution = match (render, output) {
        (Some(render), Some(output)) if render != output => {
            Some(format!("{} → {}", size(render), size(output)))
        }
        (render, output) => output.or(render).map(size),
    };
    if let Some(resolution) = resolution {
        rows.push(("Resolution".into(), resolution, String::new()));
    }
    if let Some(times) = dlss.frame_generation {
        let more = match (dlss.rendered_fps, &values.frames) {
            (Some(rendered), Some(frames)) => {
                format!("{rendered:.0} FPS rendered, {:.0} presented", frames.fps)
            }
            _ => String::new(),
        };
        rows.push(("Frame generation".into(), format!("{times}×"), more));
    }
    rows
}

fn graph_top(times: &[f32]) -> f32 {
    let mut times: Vec<f32> = times.iter().copied().filter(|ms| *ms > 0.0).collect();
    times.sort_by(f32::total_cmp);
    match times.get(times.len() / 2) {
        Some(median) if *median > 28.0 => SLOW_GRAPH_MS,
        _ => GRAPH_MS,
    }
}

fn place(
    position: ScreenPosition,
    (width, height): (u32, u32),
    screen: (u32, u32),
    margin: i32,
) -> (i32, i32) {
    use ScreenPosition::*;
    let (free_x, free_y) = (
        screen.0 as i32 - width as i32,
        screen.1 as i32 - height as i32,
    );
    let x = match position {
        TopLeft | BottomLeft => margin,
        TopCenter | BottomCenter => free_x / 2,
        TopRight | BottomRight => free_x - margin,
    };
    let y = match position {
        TopLeft | TopCenter | TopRight => margin,
        BottomLeft | BottomCenter | BottomRight => free_y - margin,
    };
    (x.min(free_x).max(0), y.min(free_y).max(0))
}

/// Left, top, right, bottom.
fn rect(part: &Part) -> [i32; 4] {
    let (width, height) = (part.width as i32, part.height as i32);
    [part.x, part.y, part.x + width, part.y + height]
}

fn overlap(a: [i32; 4], b: [i32; 4]) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

fn colour(rgb: u32, a: f32) -> D2D1_COLOR_F {
    let part = |shift: u32| (rgb >> shift & 0xff) as f32 / 255.0;
    D2D1_COLOR_F {
        r: part(16),
        g: part(8),
        b: part(0),
        a,
    }
}

/// `share` of the second colour; below 0 is none.
fn mix(first: u32, second: u32, share: f32) -> u32 {
    [16, 8, 0].iter().fold(0, |rgb, shift| {
        let part = |colour: u32| (colour >> shift & 0xff) as f32;
        let mixed = part(first) + (part(second) - part(first)) * share.clamp(0.0, 1.0);
        rgb << 8 | mixed.round() as u32
    })
}

/// Puts the card and a soft shadow behind what Direct2D drew.
fn compose(front: &[u8], part: &Part, look: &Look) -> Vec<u8> {
    let (width, height) = (part.width as usize, part.height as usize);
    // CSS `0 1px 2px`: a deviation of one logical pixel, one down.
    let window = (6.0 * part.px * part.px + 1.0).sqrt() as usize | 1;
    let shadow = blur(front, width, height, window);
    let down = part.px.round() as usize;
    let contrast = (look.contrast * 256.0) as u32;
    let strength = (look.contrast * 0.7 * 256.0) as u32;
    let card = [0, 8, 16].map(|shift| look.palette.card >> shift & 0xff);
    // Rounds, so that 255 * 255 stays 255.
    let times = |a: u32, b: u32| (a * b + 128) * 257 >> 16;

    let round = part.radius.ceil() as usize + 1;
    let solid = (look.background * 255.0 + 0.5) as u32;
    let plain = [card[0], card[1], card[2], 255].map(|channel| times(channel, solid) as u8);

    let mut pixels = vec![0u8; width * height * 4];
    for y in 0..height {
        let row = y * width;
        let into = &mut pixels[row * 4..][..width * 4];
        let from = &front[row * 4..][..width * 4];
        let shade = y
            .checked_sub(down)
            .map(|above| &shadow[above * width..][..width]);
        for x in 0..width {
            let shade = shade.map_or(0, |row| u32::from(row[x]) * strength >> 8);
            let alpha = u32::from(from[x * 4 + 3]) * contrast >> 8;
            let inner = y >= round && y + round < height || x >= round && x + round < width;
            if inner && shade == 0 && alpha == 0 {
                into[x * 4..x * 4 + 4].copy_from_slice(&plain);
                continue;
            }
            let cover = if inner {
                solid
            } else {
                let cover = corner(x, y, width, height, part.radius) * look.background;
                (cover * 255.0 + 0.5) as u32
            };
            let card_left = times(cover, 255 - shade);
            let behind = 255 - alpha;
            for channel in 0..3 {
                let own = u32::from(from[x * 4 + channel]) * contrast >> 8;
                let back = times(card[channel], card_left);
                into[x * 4 + channel] = (own + times(back, behind)).min(255) as u8;
            }
            into[x * 4 + 3] = (alpha + times(shade + card_left, behind)).min(255) as u8;
        }
    }
    pixels
}

/// How much of the pixel the card with its round corners covers.
fn corner(x: usize, y: usize, width: usize, height: usize, radius: f32) -> f32 {
    let inside = |at: usize, size: usize| {
        let at = at as f32 + 0.5;
        (radius - at).max(at - (size as f32 - radius))
    };
    let (dx, dy) = (inside(x, width), inside(y, height));
    if dx <= 0.0 || dy <= 0.0 {
        return 1.0;
    }
    (radius - (dx * dx + dy * dy).sqrt() + 0.5).clamp(0.0, 1.0)
}

/// The alpha of the picture, blurred twice with a box of an odd width.
fn blur(front: &[u8], width: usize, height: usize, window: usize) -> Vec<u8> {
    let mut alpha: Vec<u8> = front.iter().skip(3).step_by(4).copied().collect();
    let half = window / 2;
    let share = 65536 / window as u32;
    let mut copy = vec![0u8; alpha.len()];
    for _ in 0..2 {
        for (from, into) in alpha.chunks_exact(width).zip(copy.chunks_exact_mut(width)) {
            let mut sum: u32 = from.iter().take(half).map(|a| u32::from(*a)).sum();
            for x in 0..width {
                sum += from.get(x + half).map_or(0, |a| u32::from(*a));
                into[x] = (sum * share >> 16) as u8;
                sum -= x.checked_sub(half).map_or(0, |old| u32::from(from[old]));
            }
        }
        let mut sums = vec![0u32; width];
        let add = |sums: &mut [u32], y: usize| {
            for (sum, a) in sums.iter_mut().zip(&copy[y * width..][..width]) {
                *sum += u32::from(*a);
            }
        };
        (0..half.min(height)).for_each(|y| add(&mut sums, y));
        for y in 0..height {
            if y + half < height {
                add(&mut sums, y + half);
            }
            for (into, sum) in alpha[y * width..][..width].iter_mut().zip(&sums) {
                *into = (sum * share >> 16) as u8;
            }
            if let Some(old) = y.checked_sub(half) {
                for (sum, a) in sums.iter_mut().zip(&copy[old * width..][..width]) {
                    *sum -= u32::from(*a);
                }
            }
        }
    }
    alpha
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::overlay::tests::{look_dir, write_bmp};

    const GIB: f64 = 1073741824.0;

    /// The values of the mock-ups.
    fn values() -> Values {
        let wave = |i: usize| match i {
            88 => 24.0,
            89 => 14.0,
            _ => 8.5 + (i as f32 * 1.7).sin() * 0.5 + (i as f32 * 0.61).sin() * 0.6,
        };
        let bytes = |gigabytes: f64| Some((gigabytes * GIB) as u64);
        Values {
            frames: Some(FrameValues {
                fps: 118.0,
                frame_ms: 8.5,
                average_fps: Some(116.0),
                low_1: Some(91.0),
                low_01: Some(46.0),
                longest_ms: Some(24.0),
                graph: (0..120).map(wave).collect(),
            }),
            hardware: HardwareValues {
                gpu_load: Some(97.0),
                gpu_celsius: Some(61),
                gpu_mhz: Some(2700),
                gpu_watts: Some(285.0),
                vram_used: bytes(9.8),
                vram_total: bytes(15.99),
                vram_game: bytes(7.9),
                cpu_load: Some(34.0),
                busiest_core: Some(78.0),
                ram_used: bytes(18.4),
                ram_total: bytes(31.9),
                ram_game: bytes(6.2),
            },
            resolution: Some((3840, 2160)),
            dlss: Some(DlssValues {
                version: Some("310.4".into()),
                active: Some(Upscaling::SuperResolution),
                mode: Some("Quality".into()),
                preset: Some('K'),
                render_size: Some((2560, 1440)),
                output_size: Some((3840, 2160)),
                frame_generation: Some(2),
                rendered_fps: Some(59.0),
            }),
        }
    }

    fn unhooked() -> Values {
        Values {
            resolution: None,
            dlss: Some(DlssValues {
                version: Some("310.4".into()),
                ..Default::default()
            }),
            ..values()
        }
    }

    fn recording() -> Indicators {
        Indicators {
            recording: Some(767),
            replay: true,
            ..Default::default()
        }
    }

    fn config(view: MonitorView, detail: MonitorDetail) -> MonitorConfig {
        MonitorConfig {
            view,
            detail,
            ..Default::default()
        }
    }

    fn scene<'a>(
        config: &'a MonitorConfig,
        values: &'a Values,
        indicators: &'a Indicators,
    ) -> Scene<'a> {
        Scene {
            config,
            values,
            indicators,
            indicators_position: ScreenPosition::TopLeft,
            theme: Theme::BlueGrey,
            scale: 1.0,
            screen: (1920, 1080),
        }
    }

    fn pictures(renderer: &mut Renderer, scene: &Scene) -> Vec<Placed> {
        renderer.forget();
        match renderer.draw(scene).unwrap() {
            Drawing::Pictures(pictures) => pictures,
            other => panic!("{other:?}"),
        }
    }

    fn texts(parts: &[Part]) -> Vec<String> {
        let shapes = parts.iter().flat_map(|part| &part.shapes);
        shapes
            .filter_map(|shape| match shape {
                Shape::Text { text, .. } => Some(text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn every_position_is_inside_the_screen() {
        use ScreenPosition::*;
        let at = |position| place(position, (300, 100), (1920, 1080), 16);
        let places = ScreenPosition::ALL.map(at);
        let expected = [
            (16, 16),
            (810, 16),
            (1604, 16),
            (16, 964),
            (810, 964),
            (1604, 964),
        ];
        assert_eq!(places, expected);
        // Wider than the screen allows for: the left edge wins.
        assert_eq!(place(TopRight, (1915, 100), (1920, 1080), 16), (0, 16));
        assert_eq!(place(BottomLeft, (2000, 100), (1920, 1080), 16).0, 0);
    }

    #[test]
    fn missing_values_are_left_out() {
        let mut renderer = Renderer::new().unwrap();
        let none = Indicators::default();
        for view in [MonitorView::Bar, MonitorView::Panel] {
            let config = config(view, MonitorDetail::Full);
            let empty = Values::default();
            let drawing = renderer.draw(&scene(&config, &empty, &none)).unwrap();
            assert_eq!(drawing, Drawing::Nothing);

            let mut some = Values::default();
            some.hardware.cpu_load = Some(34.0);
            let parts = renderer.parts(&scene(&config, &some, &none)).unwrap();
            assert_eq!(texts(&parts), ["CPU", "34%"]);

            some.frames = Some(FrameValues {
                fps: 60.0,
                frame_ms: 16.7,
                ..Default::default()
            });
            let parts = renderer.parts(&scene(&config, &some, &none)).unwrap();
            let shown = texts(&parts).join(" ");
            for absent in [
                "low", "Average", "Longest", "GPU", "RAM", "DLSS", "None", "33",
            ] {
                assert!(!shown.contains(absent), "{absent} in {shown}");
            }
        }
    }

    #[test]
    fn grey_text_brightens_without_a_card() {
        assert_eq!(mix(0xa3afbe, 0xe7ecf3, -0.6), 0xa3afbe);
        assert_eq!(mix(0xa3afbe, 0xe7ecf3, 1.0), 0xe7ecf3);
    }

    #[test]
    fn a_library_that_is_only_loaded_says_so() {
        let rows = scaling_rows(&unhooked());
        assert_eq!(rows, [("DLSS 310.4 loaded".into(), "".into(), "".into())]);
        let mut values = values();
        let rows = scaling_rows(&values);
        assert_eq!(rows[0].1, "Quality, preset K");
        assert_eq!(rows[1].1, "2560 × 1440 → 3840 × 2160");
        assert_eq!(rows[2].2, "59 FPS rendered, 118 presented");
        if let Some(dlss) = &mut values.dlss {
            dlss.active = Some(Upscaling::Dlaa);
            dlss.render_size = dlss.output_size;
        }
        let rows = scaling_rows(&values);
        assert_eq!(rows[0].1, "DLAA, preset K");
        assert_eq!(rows[1].1, "3840 × 2160");
    }

    #[test]
    fn the_size_stays_when_the_digits_change() {
        let mut renderer = Renderer::new().unwrap();
        let mut other = values();
        if let Some(frames) = &mut other.frames {
            frames.fps = 61.0;
            frames.frame_ms = 16.4;
            frames.low_1 = Some(9.0);
            frames.longest_ms = Some(111.0);
        }
        other.hardware.gpu_load = Some(100.0);
        other.hardware.cpu_load = Some(5.0);
        other.hardware.vram_used = Some(11 << 30);
        let mut later = recording();
        later.recording = Some(11);
        for view in [MonitorView::Bar, MonitorView::Panel] {
            for detail in MonitorDetail::ALL {
                let config = config(view, detail);
                let first = renderer
                    .parts(&scene(&config, &values(), &recording()))
                    .unwrap();
                let second = renderer.parts(&scene(&config, &other, &later)).unwrap();
                let size = |parts: &[Part]| (parts[0].width, parts[0].height);
                assert_eq!(size(&first), size(&second), "{view:?} {detail:?}");
            }
        }
    }

    #[test]
    fn indicators_join_the_monitor_or_stand_apart() {
        let mut renderer = Renderer::new().unwrap();
        let bar = config(MonitorView::Bar, MonitorDetail::Usage);
        let (values, indicators) = (values(), recording());
        let mut scene = scene(&bar, &values, &indicators);
        let joined = renderer.parts(&scene).unwrap();
        assert_eq!(joined.len(), 1);
        assert_eq!(texts(&joined)[0], "12:47");

        scene.indicators_position = ScreenPosition::BottomRight;
        let apart = renderer.parts(&scene).unwrap();
        assert_eq!(apart.len(), 2);
        assert_eq!(texts(&apart[1..]), ["12:47"]);
        assert!(apart[0].width < joined[0].width);

        // A screen on which the bar reaches the middle.
        scene.indicators_position = ScreenPosition::TopCenter;
        scene.screen = (800, 600);
        assert_eq!(renderer.parts(&scene).unwrap().len(), 1);

        // Without the monitor they keep their own place.
        let off = config(MonitorView::Off, MonitorDetail::Usage);
        scene.config = &off;
        scene.indicators_position = ScreenPosition::BottomRight;
        let alone = renderer.parts(&scene).unwrap();
        assert_eq!(alone.len(), 1);
        assert!(alone[0].x > 400 && alone[0].y > 300);
        let lost = Indicators {
            capture_lost: true,
            ..recording()
        };
        scene.indicators = &lost;
        assert_eq!(texts(&renderer.parts(&scene).unwrap()), ["Not recording"]);
    }

    #[test]
    fn the_largest_picture_fits_the_shared_memory_and_the_screen() {
        let mut renderer = Renderer::new().unwrap();
        let (values, mut indicators) = (values(), recording());
        indicators.microphone = true;
        for view in [MonitorView::Bar, MonitorView::Panel] {
            let config = MonitorConfig {
                text_size: 18,
                ..config(view, MonitorDetail::Full)
            };
            for screen in [(3840, 2160), (7680, 4320), (1280, 720)] {
                let mut scene = scene(&config, &values, &indicators);
                (scene.scale, scene.screen) = (3.0, screen);
                let picture = &pictures(&mut renderer, &scene)[0].picture;
                assert!(picture.pixels.len() <= MONITOR_PIXEL_BYTES);
                assert!(picture.width <= screen.0 && picture.height <= screen.1);
            }
        }
    }

    #[test]
    fn nothing_is_drawn_again_while_it_looks_the_same() {
        let mut renderer = Renderer::new().unwrap();
        let bar = MonitorConfig {
            graph: false,
            ..config(MonitorView::Bar, MonitorDetail::Usage)
        };
        let mut values = values();
        let none = Indicators::default();
        let drawing = renderer.draw(&scene(&bar, &values, &none)).unwrap();
        assert!(matches!(drawing, Drawing::Pictures(_)));
        values.hardware.cpu_load = Some(34.2);
        let drawing = renderer.draw(&scene(&bar, &values, &none)).unwrap();
        assert_eq!(drawing, Drawing::Unchanged);
        values.hardware.cpu_load = Some(35.0);
        let drawing = renderer.draw(&scene(&bar, &values, &none)).unwrap();
        assert!(matches!(drawing, Drawing::Pictures(_)));
    }

    #[test]
    fn alpha_is_premultiplied_and_the_background_can_be_clear() {
        let mut renderer = Renderer::new().unwrap();
        let (values, none) = (values(), Indicators::default());
        for background in [0, 80, 100] {
            let config = MonitorConfig {
                background,
                ..config(MonitorView::Panel, MonitorDetail::Full)
            };
            let placed = pictures(&mut renderer, &scene(&config, &values, &none));
            let picture = &placed[0].picture;
            for pixel in picture.pixels.chunks_exact(4) {
                assert!(pixel[..3].iter().all(|part| *part <= pixel[3]));
            }
            // Outside the round corner, and at the left edge.
            assert_eq!(picture.pixels[..4], [0; 4]);
            let edge = picture.width as usize * 4 * (picture.height as usize / 2);
            assert_eq!(
                picture.pixels[edge + 3],
                ((background * 255 + 50) / 100) as u8
            );
        }
    }

    /// Pictures to look at, with `LATCH_LOOK_DIR`.
    struct Board {
        width: usize,
        height: usize,
        pixels: Vec<u8>,
    }

    impl Board {
        fn new(width: usize, height: usize, colour: impl Fn(usize, usize) -> [u8; 3]) -> Self {
            let at = |index: usize| {
                let [r, g, b] = colour(index % width, index / width);
                [b, g, r, 255]
            };
            Self {
                width,
                height,
                pixels: (0..width * height).flat_map(at).collect(),
            }
        }

        fn put(&mut self, picture: &Picture, x: usize, y: usize) {
            for (row, line) in picture
                .pixels
                .chunks_exact(picture.width as usize * 4)
                .enumerate()
            {
                let at = ((y + row) * self.width + x) * 4;
                let under = &mut self.pixels[at..at + line.len()];
                for (under, over) in under.chunks_exact_mut(4).zip(line.chunks_exact(4)) {
                    for (under, part) in under[..3].iter_mut().zip(over) {
                        let left = u32::from(*under) * (255 - u32::from(over[3])) / 255;
                        *under = (u32::from(*part) + left).min(255) as u8;
                    }
                }
            }
        }

        fn save(&self, name: &str) {
            let dir = look_dir().unwrap();
            let path = dir.join(format!("{name}.bmp"));
            write_bmp(&path, self.width as i32, self.height as i32, &self.pixels);
        }
    }

    fn landscape(width: usize, height: usize) -> Board {
        Board::new(width, height, |x, y| {
            let part = y as f32 / height as f32;
            let hill = 0.55 + 0.1 * (x as f32 / width as f32 * 9.0).sin();
            if part > hill {
                [44, 66, 56]
            } else {
                let mix = |a: f32, b: f32| (a + (b - a) * part / 0.6) as u8;
                [mix(93.0, 240.0), mix(135.0, 201.0), mix(163.0, 149.0)]
            }
        })
    }

    #[test]
    fn pictures_to_look_at() {
        if look_dir().is_none() {
            return;
        }
        let mut renderer = Renderer::new().unwrap();
        let (hooked, unhooked, none) = (values(), unhooked(), Indicators::default());
        let on = recording();
        let sizes = [(13, 1.0), (10, 1.0), (18, 1.0), (13, 1.5), (13, 3.0)];
        for theme in [Theme::BlueGrey, Theme::Oled] {
            for (text_size, scale) in sizes {
                let name = format!("{theme:?}-{text_size}px-{:.0}", scale * 100.0);
                let unit = text_size as f32 * scale / 13.0;
                let at = |value: f32| (value * unit) as usize;
                let mut board = Board::new(at(1500.0), at(780.0), |_, _| [0x41, 0x60, 0x6a]);
                let mut y = 16.0;
                for (detail, graph, indicators) in [
                    (MonitorDetail::Fps, true, &none),
                    (MonitorDetail::FpsDetails, true, &none),
                    (MonitorDetail::Usage, true, &none),
                    (MonitorDetail::Full, true, &none),
                    (MonitorDetail::Full, false, &on),
                ] {
                    let config = MonitorConfig {
                        text_size,
                        graph,
                        ..config(MonitorView::Bar, detail)
                    };
                    let mut scene = scene(&config, &hooked, indicators);
                    (scene.theme, scene.scale, scene.screen) = (theme, scale, (7680, 4320));
                    board.put(&pictures(&mut renderer, &scene)[0].picture, at(16.0), at(y));
                    y += 38.0;
                }
                let mut x = 16.0;
                for (detail, values, indicators) in [
                    (MonitorDetail::Fps, &hooked, &none),
                    (MonitorDetail::FpsDetails, &hooked, &none),
                    (MonitorDetail::Usage, &hooked, &none),
                    (MonitorDetail::Full, &hooked, &on),
                    (MonitorDetail::Full, &unhooked, &none),
                ] {
                    let config = MonitorConfig {
                        text_size,
                        ..config(MonitorView::Panel, detail)
                    };
                    let mut scene = scene(&config, values, indicators);
                    (scene.theme, scene.scale, scene.screen) = (theme, scale, (7680, 4320));
                    let picture = &pictures(&mut renderer, &scene)[0].picture;
                    board.put(picture, at(x), at(220.0));
                    x += if detail == MonitorDetail::Fps {
                        160.0
                    } else {
                        320.0
                    };
                }
                board.save(&format!("levels-{name}"));
            }
        }

        let mut board = Board::new(700, 60, |_, _| [0x41, 0x60, 0x6a]);
        let off = MonitorConfig {
            text_size: 15,
            ..Default::default()
        };
        let mut x = 16;
        for (recording, capture_lost, replay, microphone) in [
            (Some(767), false, false, false),
            (None, false, true, false),
            (Some(767), false, true, true),
            (None, false, false, true),
            (Some(767), true, false, false),
        ] {
            let indicators = Indicators {
                recording,
                capture_lost,
                replay,
                microphone,
            };
            let placed = pictures(&mut renderer, &scene(&off, &hooked, &indicators));
            board.put(&placed[0].picture, x, 13);
            x += placed[0].picture.width as usize + 24;
        }
        board.save("indicators");

        for (name, view, position, background, contrast) in [
            (
                "panel",
                MonitorView::Panel,
                ScreenPosition::TopLeft,
                80,
                100,
            ),
            ("clear", MonitorView::Panel, ScreenPosition::TopLeft, 0, 100),
            (
                "faint",
                MonitorView::Panel,
                ScreenPosition::TopRight,
                40,
                60,
            ),
            ("bar", MonitorView::Bar, ScreenPosition::TopCenter, 80, 100),
        ] {
            let config = MonitorConfig {
                position,
                background,
                contrast,
                ..config(view, MonitorDetail::Full)
            };
            let mut board = landscape(1280, 720);
            let mut scene = scene(&config, &hooked, &on);
            scene.screen = (1280, 720);
            scene.indicators_position = match view {
                MonitorView::Bar => ScreenPosition::BottomRight,
                _ => ScreenPosition::TopLeft,
            };
            for placed in pictures(&mut renderer, &scene) {
                board.put(&placed.picture, placed.x as usize, placed.y as usize);
            }
            board.save(&format!("game-{name}"));
        }
    }

    #[test]
    #[ignore = "measures; run with --release --nocapture"]
    fn time_per_drawing() {
        let mut values = values();
        let on = recording();
        for (view, text_size, scale) in [
            (MonitorView::Bar, 13, 1.0),
            (MonitorView::Panel, 13, 1.0),
            (MonitorView::Bar, 13, 1.5),
            (MonitorView::Panel, 13, 1.5),
            (MonitorView::Bar, 18, 3.0),
            (MonitorView::Panel, 18, 3.0),
        ] {
            let config = MonitorConfig {
                text_size,
                ..config(view, MonitorDetail::Full)
            };
            let start = std::time::Instant::now();
            let mut renderer = Renderer::new().unwrap();
            let mut times = Vec::new();
            for index in 0..101 {
                if let Some(frames) = &mut values.frames {
                    frames.fps = 100.0 + index as f32;
                    frames.graph.rotate_left(5);
                }
                let mut scene = scene(&config, &values, &on);
                (scene.scale, scene.screen) = (scale, (3840, 2160));
                let from = if index == 0 {
                    start
                } else {
                    std::time::Instant::now()
                };
                assert!(matches!(
                    renderer.draw(&scene).unwrap(),
                    Drawing::Pictures(_)
                ));
                times.push(from.elapsed().as_secs_f64() * 1000.0);
            }
            let first = times.remove(0);
            times.sort_by(f64::total_cmp);
            println!(
                "{view:?} {text_size} px {scale}: first {first:.2}, median {:.2}, longest {:.2} ms",
                times[50], times[99]
            );
        }
    }
}
