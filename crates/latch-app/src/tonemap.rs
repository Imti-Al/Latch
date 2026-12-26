//! Shows and exports HDR10 recordings (PQ, BT.2020) as SDR. The curve is `latch_shared::tone`, as in the
//! engine's SDR recordings; here it is only made fast with tables.
//!
//! `is_hdr(&stream.parameters())` tells whether a file needs this. Then keep one `ToneMap` for all pictures:
//! `ToneMap::new(size, format, threads)?` and `run(&picture)?` for each. Exports use `ToneMaps`.

// See `map_row`.
#![allow(clippy::needless_range_loop)]

use std::sync::LazyLock;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::thread::JoinHandle;

use ffmpeg_next::{codec, color, ffi, format, frame};
use latch_shared::tone;
use windows::Win32::System::Threading::{
    GetCurrentThread, GetThreadPriority, SetThreadPriority, THREAD_PRIORITY,
};

use crate::player::{Conversion, Scaler, own};

/// PQ, as Latch records HDR. HLG and 10-bit SDR look right without a curve.
pub fn is_hdr(parameters: &codec::Parameters) -> bool {
    // SAFETY: the parameters are alive.
    let transfer = unsafe { (*parameters.as_ptr()).color_trc };
    transfer == ffi::AVColorTransferCharacteristic::AVCOL_TRC_SMPTE2084
}

/// Last entry of each table.
const LAST: f32 = 4095.0;
type Table<T> = [T; LAST as usize + 1];
/// Pixels calculated together, so that the compiler can use vector instructions.
const BLOCK: usize = 64;

/// 1 is `GAME_WHITE_NITS`.
struct Tables {
    /// Light by PQ code.
    light: Vec<f32>,
    /// What the brightest channel is multiplied with, by the root of its light up to `PEAK_NITS`.
    gain: Vec<f32>,
    /// sRGB by the root of the light: evenly fine for dark and bright.
    srgb: Vec<u8>,
}

const PEAK: f32 = tone::PEAK_NITS / tone::GAME_WHITE_NITS;

static TABLES: LazyLock<Tables> = LazyLock::new(|| {
    let table = |entry: &dyn Fn(f32) -> f32| -> Vec<f32> {
        (0..=LAST as u32)
            .map(|at| entry(at as f32 / LAST))
            .collect()
    };
    let light = |code: f32| tone::pq_to_nits(code) / tone::GAME_WHITE_NITS;
    let srgb = |light: f32| match light <= 0.003_130_8 {
        true => light * 12.92,
        false => 1.055 * light.powf(1.0 / 2.4) - 0.055,
    };
    Tables {
        light: table(&light),
        gain: table(&|root| {
            let bright = (root * root * PEAK).max(1e-4);
            let shown = tone::hdr10_to_srgb([inverse(light, bright); 3])[1];
            inverse(srgb, shown) / bright
        }),
        srgb: table(&|root| srgb(root * root) * 255.0)
            .into_iter()
            .map(|code| code.round() as u8)
            .collect(),
    }
});

/// Where between 0 and 1 a rising function has this value.
fn inverse(function: impl Fn(f32) -> f32, value: f32) -> f32 {
    let (mut low, mut high) = (0.0, 1.0);
    for _ in 0..30 {
        let middle = (low + high) / 2.0;
        if function(middle) < value {
            low = middle;
        } else {
            high = middle;
        }
    }
    high
}

/// Turns HDR pictures into SDR ones of a fixed size and format.
pub struct ToneMap {
    size: (u32, u32),
    threads: usize,
    /// To the size asked for, still HDR.
    scaler: Option<(Conversion, Scaler)>,
    rgb: frame::Video,
    /// From `rgb` to the format asked for, if that is another.
    encode: Option<Scaler>,
}

impl ToneMap {
    /// `size` is used as it is, whatever the shape of the pictures. `format`: `RGB24` (sRGB) to show, or
    /// `YUV420P` or `NV12` to encode: limited range with the BT.709 matrix, like Latch's SDR recordings, and
    /// scaled more sharply (Lanczos).
    pub fn new(size: (u32, u32), format: format::Pixel, threads: usize) -> Result<Self, String> {
        let (width, height) = size;
        let shown = format == format::Pixel::RGB24;
        let encode = (!shown).then(|| {
            let conversion = Conversion {
                from: (format::Pixel::RGB24, width, height),
                to: (format, width, height),
                colors: (color::Space::BT709, color::Range::JPEG),
            };
            Scaler::new(conversion, ffi::SWS_BILINEAR, threads)
        });
        Ok(Self {
            size,
            threads: threads.max(1),
            scaler: None,
            rgb: frame::Video::new(format::Pixel::RGB24, width, height),
            encode: encode.transpose()?,
        })
    }

    pub fn size(&self) -> (u32, u32) {
        self.size
    }

    /// The SDR picture with the time of `picture`, which must be in normal memory. Its size and format may
    /// change from one to the next. The result is overwritten by the next call unless something else, such
    /// as an encoder, still refers to it.
    pub fn run(&mut self, picture: &frame::Video) -> Result<&mut frame::Video, String> {
        let (width, height) = self.size;
        let conversion = Conversion {
            from: (picture.format(), picture.width(), picture.height()),
            to: (format::Pixel::YUV444P10LE, width, height),
            colors: (picture.color_space(), picture.color_range()),
        };
        let scaler = match self.scaler.take() {
            Some((made_for, scaler)) if made_for == conversion => scaler,
            _ => {
                // Lanczos rings beside sharp edges, so not where only the chroma is scaled.
                let sharp = self.encode.is_some() && conversion.from.1 != width;
                let flags = if sharp {
                    ffi::SWS_LANCZOS
                } else {
                    ffi::SWS_BILINEAR
                };
                Scaler::new(conversion, flags, self.threads)?
            }
        };
        let (_, scaler) = self.scaler.insert((conversion, scaler));
        let scaled = scaler.run(picture)?;
        own(&mut self.rgb, (format::Pixel::RGB24, width, height));
        map(scaled, &mut self.rgb, self.threads);
        let (output, space, range) = match &mut self.encode {
            Some(encode) => (
                encode.run(&self.rgb)?,
                color::Space::BT709,
                color::Range::MPEG,
            ),
            None => (&mut self.rgb, color::Space::RGB, color::Range::JPEG),
        };
        output.set_pts(picture.pts());
        output.set_color_space(space);
        output.set_color_range(range);
        output.set_color_primaries(color::Primaries::BT709);
        output.set_color_transfer_characteristic(color::TransferCharacteristic::BT709);
        Ok(output)
    }
}

/// Maps whole pictures for an export beside each other, on threads with the priority of the one that made it:
/// FFmpeg's own would have the normal one and slow down a running game. The pictures come back in order.
pub struct ToneMaps {
    /// Each has at most one picture, so no channel ever blocks.
    workers: Vec<Worker>,
    given: usize,
    taken: usize,
}

struct Worker {
    /// `None` ends the thread.
    pictures: Option<SyncSender<frame::Video>>,
    mapped: Receiver<Result<frame::Video, String>>,
    thread: Option<JoinHandle<()>>,
}

impl ToneMaps {
    /// Makes NV12 in the size of the pictures. Each thread needs 13.5 bytes per pixel (P010, 4:4:4 in 10 bits,
    /// RGB, NV12): 8 threads 400 MB at 1440p and 900 MB at 4K. With half of them 4K takes almost twice as long.
    pub fn new(size: (u32, u32), threads: usize) -> Self {
        // SAFETY: concerns only the running thread.
        let priority = unsafe { GetThreadPriority(GetCurrentThread()) };
        let worker = |_| {
            let (pictures, waiting) = sync_channel::<frame::Video>(1);
            let (done, mapped) = sync_channel(1);
            let thread = std::thread::spawn(move || {
                // SAFETY: as above.
                let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY(priority)) };
                let mut tone = ToneMap::new(size, format::Pixel::NV12, 1);
                for picture in waiting {
                    let mapped = match &mut tone {
                        Ok(tone) => tone
                            .run(&picture)
                            .map(|mapped| std::mem::replace(mapped, frame::Video::empty())),
                        Err(error) => Err(error.clone()),
                    };
                    if done.send(mapped).is_err() {
                        break;
                    }
                }
            });
            Worker {
                pictures: Some(pictures),
                mapped,
                thread: Some(thread),
            }
        };
        Self {
            workers: (0..threads.max(1)).map(worker).collect(),
            given: 0,
            taken: 0,
        }
    }

    /// Takes a picture in normal memory, and gives back an earlier one once every thread has one.
    pub fn add(&mut self, picture: frame::Video) -> Result<Option<frame::Video>, String> {
        let ready = match self.given - self.taken == self.workers.len() {
            true => self.next()?,
            false => None,
        };
        let worker = &self.workers[self.given % self.workers.len()];
        let sent = worker.pictures.as_ref().map(|to| to.send(picture));
        if !matches!(sent, Some(Ok(()))) {
            return Err(STOPPED.into());
        }
        self.given += 1;
        Ok(ready)
    }

    /// Waits for the next picture; `None` if there are no more.
    pub fn next(&mut self) -> Result<Option<frame::Video>, String> {
        if self.taken == self.given {
            return Ok(None);
        }
        let worker = &self.workers[self.taken % self.workers.len()];
        self.taken += 1;
        worker.mapped.recv().map_err(|_| STOPPED)?.map(Some)
    }
}

const STOPPED: &str = "The colours could not be converted.";

impl Drop for ToneMaps {
    fn drop(&mut self) {
        for worker in &mut self.workers {
            worker.pictures = None;
        }
        for worker in &mut self.workers {
            let _ = worker.thread.take().map(JoinHandle::join);
        }
    }
}

/// Both have the same size; `from` is limited range.
fn map(from: &frame::Video, to: &mut frame::Video, threads: usize) {
    let (width, height) = (from.width() as usize, from.height() as usize);
    let tables = &*TABLES;
    let fast = is_x86_feature_detected!("avx2");
    let strides = [0, 1, 2].map(|plane| from.stride(plane));
    let planes = [0, 1, 2].map(|plane| from.data(plane));
    let stride = to.stride(0);
    let rows = height.div_ceil(threads);
    // SAFETY: concerns only the running thread.
    let priority = unsafe { GetThreadPriority(GetCurrentThread()) };
    let part = |first: usize, target: &mut [u8]| {
        for (row, target) in target.chunks_mut(stride).enumerate().take(height - first) {
            let source = [0, 1, 2].map(|plane| {
                let start = (first + row) * strides[plane];
                &planes[plane][start..start + width * 2]
            });
            let target = &mut target[..width * 3];
            if fast {
                // SAFETY: the processor has AVX2.
                unsafe { map_row_avx2(tables, source, target) };
            } else {
                map_row(tables, source, target);
            }
        }
    };
    std::thread::scope(|scope| {
        let mut parts = to.data_mut(0).chunks_mut(rows * stride).enumerate();
        let own = parts.next();
        for (index, target) in parts {
            let part = &part;
            scope.spawn(move || {
                // SAFETY: as above.
                let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY(priority)) };
                part(index * rows, target);
            });
        }
        if let Some((_, target)) = own {
            part(0, target);
        }
    });
}

/// The same with instructions for eight numbers at once.
#[target_feature(enable = "avx2")]
fn map_row_avx2(tables: &Tables, planes: [&[u8]; 3], target: &mut [u8]) {
    map_row(tables, planes, target);
}

// Plain loops over arrays: they become vector instructions, and leave no calls to code without AVX2.
#[inline(always)]
fn map_row(tables: &Tables, [luma, blue, red]: [&[u8]; 3], target: &mut [u8]) {
    let light: &Table<f32> = tables.light.as_slice().try_into().unwrap();
    let gain: &Table<f32> = tables.gain.as_slice().try_into().unwrap();
    let srgb: &Table<u8> = tables.srgb.as_slice().try_into().unwrap();
    let to_709 = &tone::BT2020_TO_BT709;
    for (block, target) in target.chunks_mut(BLOCK * 3).enumerate() {
        let y = codes(luma, block, 64.0, 876.0);
        let cb = codes(blue, block, 512.0, 896.0);
        let cr = codes(red, block, 512.0, 896.0);
        // BT.2020 non-constant luminance.
        let (mut r, mut g, mut b) = ([0.0; BLOCK], [0.0; BLOCK], [0.0; BLOCK]);
        for at in 0..BLOCK {
            r[at] = y[at] + 1.4746 * cr[at];
            g[at] = y[at] - 0.164_553 * cb[at] - 0.571_353 * cr[at];
            b[at] = y[at] + 1.8814 * cb[at];
        }
        let (r, g, b) = (lookup(light, &r), lookup(light, &g), lookup(light, &b));
        let mut color = [[0.0; BLOCK]; 3];
        for channel in 0..3 {
            let row = &to_709[channel];
            for at in 0..BLOCK {
                color[channel][at] = (row[0] * r[at] + row[1] * g[at] + row[2] * b[at]).max(0.0);
            }
        }
        let (mut brightest, mut root) = ([0.0; BLOCK], [0.0; BLOCK]);
        for at in 0..BLOCK {
            brightest[at] = color[0][at].max(color[1][at]).max(color[2][at]);
            root[at] = (brightest[at] / PEAK).sqrt();
        }
        let gain = lookup(gain, &root);
        for channel in &mut color {
            for at in 0..BLOCK {
                channel[at] = (channel[at] * gain[at] * (PEAK / brightest[at].max(PEAK))).sqrt();
            }
        }
        let [r, g, b] = &color;
        let (r, g, b) = (lookup(srgb, r), lookup(srgb, g), lookup(srgb, b));
        let mut pixels = [0; BLOCK * 3];
        for at in 0..BLOCK {
            pixels[at * 3] = r[at];
            pixels[at * 3 + 1] = g[at];
            pixels[at * 3 + 2] = b[at];
        }
        target.copy_from_slice(&pixels[..target.len()]);
    }
}

/// A block of 10-bit numbers; `zero` becomes 0 and `zero + range` 1.
#[inline(always)]
fn codes(plane: &[u8], block: usize, zero: f32, range: f32) -> [f32; BLOCK] {
    let mut bytes = [0; BLOCK * 2];
    let plane = &plane[block * BLOCK * 2..];
    let count = plane.len().min(BLOCK * 2);
    bytes[..count].copy_from_slice(&plane[..count]);
    let mut codes = [0.0; BLOCK];
    for at in 0..BLOCK {
        let code = u16::from_le_bytes([bytes[at * 2], bytes[at * 2 + 1]]);
        codes[at] = (f32::from(code) - zero) * (1.0 / range);
    }
    codes
}

/// The table's entries for a block of numbers from 0 to 1.
#[inline(always)]
fn lookup<T: Copy + Default>(table: &Table<T>, numbers: &[f32; BLOCK]) -> [T; BLOCK] {
    let mut places = [0u32; BLOCK];
    for at in 0..BLOCK {
        // Adding 2^23 rounds and leaves the whole number in the lowest bits, without a slow conversion.
        let shifted = numbers[at].clamp(0.0, 1.0) * LAST + 8_388_608.0;
        places[at] = shifted.to_bits() & LAST as u32;
    }
    let mut found = [T::default(); BLOCK];
    for at in 0..BLOCK {
        found[at] = table[places[at] as usize & LAST as usize];
    }
    found
}

#[cfg(test)]
pub mod tests {
    use std::path::PathBuf;

    use super::*;

    /// Width and height of a patch of one colour.
    pub const PATCH: usize = 32;
    /// PQ codes of the patches in `file`: greys from black over white to more than can be shown, colours,
    /// and some outside of BT.709.
    pub const COLORS: [[f32; 3]; 12] = [
        [0.0; 3],
        [0.1; 3],
        [0.25; 3],
        [0.44; 3],
        [0.58; 3],
        [0.75; 3],
        [0.9; 3],
        [0.5, 0.3, 0.2],
        [0.3, 0.55, 0.35],
        [0.2, 0.25, 0.6],
        [0.7, 0.1, 0.1],
        [0.15, 0.12, 0.18],
    ];

    /// 10-bit limited-range YUV.
    fn encode([r, g, b]: [f32; 3]) -> [u16; 3] {
        let y = 0.2627 * r + 0.678 * g + 0.0593 * b;
        let [cb, cr] = [(b - y) / 1.8814, (r - y) / 1.4746];
        [64.0 + 876.0 * y, 512.0 + 896.0 * cb, 512.0 + 896.0 * cr].map(|code| code.round() as u16)
    }

    /// What must be shown for it, 0 to 255.
    fn shown([y, cb, cr]: [u16; 3]) -> [f32; 3] {
        let y = (f32::from(y) - 64.0) / 876.0;
        let [cb, cr] = [cb, cr].map(|code| (f32::from(code) - 512.0) / 896.0);
        let (r, b) = (y + 1.4746 * cr, y + 1.8814 * cb);
        let g = (y - 0.2627 * r - 0.0593 * b) / 0.678;
        tone::hdr10_to_srgb([r, g, b]).map(|code| code * 255.0)
    }

    pub fn expected(color: [f32; 3]) -> [f32; 3] {
        shown(encode(color))
    }

    /// Two seconds of `COLORS` side by side, tagged as Latch tags HDR (`tags` can say something else).
    pub fn file(name: &str, encoder: &str, tags: &str) -> PathBuf {
        let folder = std::env::temp_dir().join(format!("latch-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let (raw, path) = (folder.join("raw.yuv"), folder.join("hdr.mkv"));
        let row = |plane: usize, patch: usize| -> Vec<u8> {
            let codes = COLORS.iter().map(|color| encode(*color)[plane]);
            codes
                .flat_map(|code| code.to_le_bytes().repeat(patch))
                .collect()
        };
        let mut planes = row(0, PATCH).repeat(PATCH * 6);
        planes.extend(row(1, PATCH / 2).repeat(PATCH * 3));
        planes.extend(row(2, PATCH / 2).repeat(PATCH * 3));
        std::fs::write(&raw, planes).unwrap();
        let size = format!("{}x{}", COLORS.len() * PATCH, PATCH * 6);
        let made = std::process::Command::new("ffmpeg")
            .args("-v error -y -stream_loop 119 -f rawvideo -pix_fmt yuv420p10le -r 60".split(' '))
            .args(["-s", &size, "-i"])
            .arg(&raw)
            .args(["-vf", &format!("setparams={tags},format=p010le")])
            .args(["-c:v", encoder])
            .args("-preset p4 -rc constqp -qp 4 -g 60 -bf 0".split(' '))
            .arg(&path)
            .status()
            .expect("ffmpeg.exe is on PATH after `. tools\\env.ps1`");
        assert!(made.success());
        path
    }

    pub const HDR10: &str =
        "range=tv:color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc";

    /// The middle of every patch of a picture that is `scale` times smaller than `file`.
    pub fn assert_shown(pixels: &[u8], width: usize, scale: usize, most: f32, what: &str) {
        assert_eq!(width, COLORS.len() * PATCH / scale);
        for (index, color) in COLORS.iter().enumerate() {
            let at = (PATCH * 3 / scale * width + (index * PATCH + PATCH / 2) / scale) * 3;
            let found = &pixels[at..at + 3];
            let wanted = expected(*color);
            let near = |(a, b): (&u8, f32)| (f32::from(*a) - b).abs() <= most;
            assert!(
                found.iter().zip(wanted).all(near),
                "{what}, {color:?}: {found:?} instead of {wanted:?}"
            );
        }
    }

    /// All greys and a grid of all colours, in patches of 16x16.
    fn patches() -> (frame::Video, Vec<[u16; 3]>) {
        const WIDE: usize = 128;
        let mut codes: Vec<[u16; 3]> = (64..=940).map(|y| [y, 512, 512]).collect();
        let step = |at: usize| at as f32 / 16.0;
        codes.extend(
            (0..17 * 17 * 17).map(|at| encode([step(at / 289), step(at / 17 % 17), step(at % 17)])),
        );
        codes.resize(codes.len().next_multiple_of(WIDE), [64, 512, 512]);
        let (width, height) = (WIDE * 16, codes.len() / WIDE * 16);
        let mut picture =
            frame::Video::new(format::Pixel::YUV420P10LE, width as u32, height as u32);
        for plane in 0..3 {
            let size = if plane == 0 { 16 } else { 8 };
            let stride = picture.stride(plane);
            for (y, row) in picture.data_mut(plane).chunks_mut(stride).enumerate() {
                for (x, code) in row.chunks_exact_mut(2).take(WIDE * size).enumerate() {
                    if let Some(color) = codes.get(y / size * WIDE + x / size) {
                        code.copy_from_slice(&color[plane].to_le_bytes());
                    }
                }
            }
        }
        picture.set_pts(Some(7));
        (picture, codes)
    }

    #[test]
    fn every_colour_is_as_the_curve_says() {
        let (picture, codes) = patches();
        let size = (picture.width(), picture.height());
        let middle = |picture: &frame::Video, plane: usize, patch: usize, sub: usize| {
            let (x, y) = (patch % 128 * 16 + 8, patch / 128 * 16 + 8);
            y / sub * picture.stride(plane) + x / sub
        };
        let mut most = [0.0f32; 4];
        let mut tone = ToneMap::new(size, format::Pixel::RGB24, 3).unwrap();
        // The second time the memory is used again.
        for _ in 0..2 {
            let rgb = tone.run(&picture).unwrap();
            assert_eq!(rgb.pts(), Some(7));
            for (patch, code) in codes.iter().enumerate() {
                let at = middle(rgb, 0, patch, 1);
                let start = at / rgb.stride(0) * rgb.stride(0);
                let at = start + (at - start) * 3;
                for (found, wanted) in rgb.data(0)[at..at + 3].iter().zip(shown(*code)) {
                    let off = (f32::from(*found) - wanted).abs();
                    assert!(off <= 1.5, "{code:?}: {found} instead of {wanted}");
                    most[0] = most[0].max(off);
                }
            }
        }
        for format in [format::Pixel::YUV420P, format::Pixel::NV12] {
            let mut tone = ToneMap::new(size, format, 3).unwrap();
            let yuv = tone.run(&picture).unwrap();
            assert_eq!((yuv.format(), yuv.pts()), (format, Some(7)));
            for (patch, code) in codes.iter().enumerate() {
                let [r, g, b] = shown(*code).map(|code| code / 255.0);
                let y = 0.2126 * r + 0.7152 * g + 0.0722 * b;
                let (cb, cr) = ((b - y) / 1.8556, (r - y) / 1.5748);
                let wanted = [16.0 + 219.0 * y, 128.0 + 224.0 * cb, 128.0 + 224.0 * cr];
                let chroma = middle(yuv, 1, patch, 2);
                let luma = yuv.data(0)[middle(yuv, 0, patch, 1)];
                let found = if format == format::Pixel::NV12 {
                    // Pairs of both in one plane.
                    let blue = chroma + patch % 128 * 8 + 4;
                    [luma, yuv.data(1)[blue], yuv.data(1)[blue + 1]]
                } else {
                    [luma, yuv.data(1)[chroma], yuv.data(2)[chroma]]
                };
                for plane in 0..3 {
                    let off = (f32::from(found[plane]) - wanted[plane]).abs();
                    assert!(off <= 2.0, "{format:?} {code:?}: {found:?}, not {wanted:?}");
                    most[plane + 1] = most[plane + 1].max(off);
                }
            }
        }
        println!(
            "furthest from the curve: RGB {}, Y {}, Cb {}, Cr {}",
            most[0], most[1], most[2], most[3]
        );
    }

    #[test]
    fn pictures_mapped_beside_each_other_come_back_in_order() {
        let (picture, _) = patches();
        let size = (picture.width(), picture.height());
        let mut one = ToneMap::new(size, format::Pixel::NV12, 1).unwrap();
        let wanted = one.run(&picture).unwrap();
        for (threads, count) in [(1, 3), (4, 0), (4, 3), (4, 30)] {
            let mut maps = ToneMaps::new(size, threads);
            assert_eq!(maps.workers.len(), threads);
            let mut times = Vec::new();
            let mut take = |mapped: Option<frame::Video>| {
                let Some(mapped) = mapped else { return false };
                times.push(mapped.pts().unwrap());
                (0..2).for_each(|plane| assert!(mapped.data(plane) == wanted.data(plane)));
                true
            };
            for number in 0..count {
                let mut picture = picture.clone();
                picture.set_pts(Some(number * 7));
                take(maps.add(picture).unwrap());
            }
            while take(maps.next().unwrap()) {}
            assert_eq!(times, (0..count).map(|n| n * 7).collect::<Vec<_>>());
        }
        // Given up with pictures under way, and one that cannot be mapped.
        let mut maps = ToneMaps::new(size, 4);
        for _ in 0..6 {
            maps.add(picture.clone()).unwrap();
        }
        drop(maps);
        let mut maps = ToneMaps::new(size, 2);
        maps.add(frame::Video::empty()).unwrap();
        assert!(maps.next().is_err());
    }

    #[test]
    fn a_picture_in_use_is_not_overwritten() {
        let (picture, _) = patches();
        let mut tone = ToneMap::new((64, 32), format::Pixel::NV12, 1).unwrap();
        let first = tone.run(&picture).unwrap();
        // SAFETY: both frames are alive.
        let kept = unsafe {
            let mut kept = frame::Video::empty();
            assert_eq!(ffi::av_frame_ref(kept.as_mut_ptr(), first.as_ptr()), 0);
            kept
        };
        let before = first.data(0).as_ptr();
        assert_ne!(tone.run(&picture).unwrap().data(0).as_ptr(), before);
        assert_eq!(kept.data(0).as_ptr(), before);
    }
}
