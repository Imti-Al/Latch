use std::path::Path;

use ffmpeg_next as ffmpeg;
use ffmpeg_next::{Rational, codec, color, encoder, format};

use crate::hdr::Mastering;
use crate::replay::{EncodedPacket, PacketKind, PacketMeta, PinnedPacket};
use latch_shared::VideoCodec;
use latch_shared::h264::{annex_b_to_avcc, avcc_config};

/// An audio stream and the title that players show for it.
pub type AudioTrack = (&'static str, codec::Parameters);

/// The title of the one track that sums the sources.
pub const MIXED_TITLE: &str = "Mixed";

/// The title of the track of one source.
pub fn source_title(microphone: bool) -> &'static str {
    if microphone { "Microphone" } else { "Game" }
}

/// `AVMasteringDisplayMetadata` of libavutil, which `ffmpeg-sys-next` does not declare. FFmpeg only
/// ever appends fields.
#[repr(C)]
struct MasteringMetadata {
    /// Red, green, blue; x and y.
    primaries: [[ffmpeg::ffi::AVRational; 2]; 3],
    white: [ffmpeg::ffi::AVRational; 2],
    min_luminance: ffmpeg::ffi::AVRational,
    max_luminance: ffmpeg::ffi::AVRational,
    has_primaries: i32,
    has_luminance: i32,
}

unsafe extern "C" {
    fn av_mastering_display_metadata_alloc_size(size: *mut usize) -> *mut MasteringMetadata;
}

/// # Safety
/// `parameters` must be those of a stream whose header is not written yet.
unsafe fn add_mastering(
    parameters: *mut ffmpeg::ffi::AVCodecParameters,
    display: &Mastering,
) -> Result<(), String> {
    let ratio = |value: f32, den: i32| ffmpeg::ffi::AVRational {
        num: (f64::from(value) * f64::from(den)).round() as i32,
        den,
    };
    // The units of SMPTE ST 2086.
    let point = |[x, y]: [f32; 2]| [ratio(x, 50_000), ratio(y, 50_000)];
    let mut size = 0;
    unsafe {
        let data = av_mastering_display_metadata_alloc_size(&mut size);
        if data.is_null() || size < size_of::<MasteringMetadata>() {
            ffmpeg::ffi::av_free(data.cast());
            return Err("no memory for the display metadata".into());
        }
        data.write(MasteringMetadata {
            primaries: [display.red, display.green, display.blue].map(point),
            white: point(display.white),
            min_luminance: ratio(display.min_nits, 10_000),
            max_luminance: ratio(display.max_nits, 10_000),
            has_primaries: 1,
            has_luminance: 1,
        });
        let added = ffmpeg::ffi::av_packet_side_data_add(
            &mut (*parameters).coded_side_data,
            &mut (*parameters).nb_coded_side_data,
            ffmpeg::ffi::AVPacketSideDataType::AV_PKT_DATA_MASTERING_DISPLAY_METADATA,
            data.cast(),
            size,
            0,
        );
        if added.is_null() {
            ffmpeg::ffi::av_free(data.cast());
            return Err("the display metadata was refused".into());
        }
    }
    Ok(())
}

pub struct MkvMuxer {
    context: format::context::Output,
    video: Option<VideoCodec>,
    origin_us: Option<i64>,
    finalized: bool,
}

impl MkvMuxer {
    pub fn new_video(
        path: &Path,
        width: u32,
        height: u32,
        codec: VideoCodec,
        hdr: Option<Mastering>,
        sequence_header: &[u8],
    ) -> Result<Self, String> {
        Self::new_video_with_audio(path, width, height, codec, hdr, sequence_header, Vec::new())
    }

    /// `hdr`: the pictures are HDR10, made for this display; otherwise BT.709.
    pub fn new_video_with_audio(
        path: &Path,
        width: u32,
        height: u32,
        codec: VideoCodec,
        hdr: Option<Mastering>,
        sequence_header: &[u8],
        audio: Vec<AudioTrack>,
    ) -> Result<Self, String> {
        Self::new_with_streams(
            path,
            Some((width, height, codec, hdr, sequence_header)),
            audio,
        )
    }

    pub fn new_audio(path: &Path, audio: Vec<AudioTrack>) -> Result<Self, String> {
        if audio.is_empty() {
            return Err("at least one AAC stream is required".into());
        }
        Self::new_with_streams(path, None, audio)
    }

    fn new_with_streams(
        path: &Path,
        video: Option<(u32, u32, VideoCodec, Option<Mastering>, &[u8])>,
        audio: Vec<AudioTrack>,
    ) -> Result<Self, String> {
        if path.exists() {
            return Err(format!("refusing to overwrite {}", path.display()));
        }
        ffmpeg::init().map_err(|error| error.to_string())?;
        ffmpeg::log::set_level(ffmpeg::log::Level::Warning);
        let mut context = format::output(path).map_err(|error| error.to_string())?;
        let codec = video.map(|(_, _, codec, ..)| codec);
        if let Some((width, height, codec, hdr, sequence_header)) = video {
            let id = match codec {
                VideoCodec::H264 => codec::Id::H264,
                VideoCodec::Hevc => codec::Id::HEVC,
                VideoCodec::Av1 => codec::Id::AV1,
            };
            let mut codec_context = codec::context::Context::new();
            unsafe {
                let raw = codec_context.as_mut_ptr();
                (*raw).codec_type = ffmpeg::ffi::AVMediaType::AVMEDIA_TYPE_VIDEO;
                (*raw).codec_id = id.into();
                (*raw).width = width as i32;
                (*raw).height = height as i32;
                let (format, primaries, curve, matrix) = if hdr.is_some() {
                    (
                        format::Pixel::YUV420P10LE,
                        color::Primaries::BT2020,
                        color::TransferCharacteristic::SMPTE2084,
                        color::Space::BT2020NCL,
                    )
                } else {
                    (
                        format::Pixel::YUV420P,
                        color::Primaries::BT709,
                        color::TransferCharacteristic::BT709,
                        color::Space::BT709,
                    )
                };
                (*raw).pix_fmt = format.into();
                (*raw).color_primaries = primaries.into();
                (*raw).color_trc = curve.into();
                (*raw).colorspace = matrix.into();
                (*raw).color_range = color::Range::MPEG.into();
                (*raw).chroma_sample_location = ffmpeg::ffi::AVChromaLocation::AVCHROMA_LOC_LEFT;
            }
            codec_context.set_time_base(Rational(1, 1_000_000));
            // FFmpeg brings HEVC (Annex B) and AV1 into the form MKV stores, header and packets.
            codec_context.set_extradata(Some(match codec {
                VideoCodec::H264 => avcc_config(sequence_header)?,
                VideoCodec::Hevc | VideoCodec::Av1 => sequence_header.to_vec(),
            }));
            let mut stream = context
                .add_stream(encoder::find(id))
                .map_err(|error| error.to_string())?;
            stream.set_parameters(codec::Parameters::from(codec_context.decoder()));
            if let Some(mastering) = hdr {
                unsafe { add_mastering((*stream.as_mut_ptr()).codecpar, &mastering)? };
            }
            stream.set_time_base(Rational(1, 1_000_000));
            stream.set_rate(Rational(60, 1));
        }
        for (title, parameters) in audio {
            let mut stream = context
                .add_stream(encoder::find(codec::Id::AAC))
                .map_err(|error| error.to_string())?;
            stream.set_parameters(parameters);
            stream.set_time_base(Rational(1, 1_000_000));
            let mut metadata = ffmpeg::Dictionary::new();
            metadata.set("title", title);
            stream.set_metadata(metadata);
        }
        context.write_header().map_err(|error| error.to_string())?;
        Ok(Self {
            context,
            video: codec,
            origin_us: None,
            finalized: false,
        })
    }

    // shortcut: AVCC conversion allocates per video packet; pool conversion buffers if profiling shows muxing cost.
    pub fn write_video(&mut self, packet: &EncodedPacket) -> Result<(), String> {
        self.write_picture(&packet.meta, &packet.data)
    }

    pub fn write_pinned(&mut self, packet: &PinnedPacket) -> Result<(), String> {
        if packet.meta().kind == PacketKind::Video {
            self.write_picture(packet.meta(), packet.data())
        } else {
            self.write_parts(packet.meta(), packet.data())
        }
    }

    fn write_picture(&mut self, meta: &PacketMeta, data: &[u8]) -> Result<(), String> {
        match self.video {
            Some(VideoCodec::H264) => self.write_parts(meta, &annex_b_to_avcc(data)?),
            Some(VideoCodec::Hevc | VideoCodec::Av1) => self.write_parts(meta, data),
            None => Err("MKV has no video stream".into()),
        }
    }

    pub fn write_audio(&mut self, packet: &EncodedPacket) -> Result<(), String> {
        self.write_parts(&packet.meta, &packet.data)
    }

    fn write_parts(&mut self, meta: &PacketMeta, data: &[u8]) -> Result<(), String> {
        let origin = *self.origin_us.get_or_insert(meta.dts);
        let stream = if meta.kind == PacketKind::Video {
            0
        } else {
            meta.track as usize - usize::from(self.video.is_none())
        };
        let mut output = codec::packet::Packet::copy(data);
        output.set_stream(stream);
        output.set_pts(Some(meta.pts - origin));
        output.set_dts(Some(meta.dts - origin));
        output.set_duration(meta.duration);
        output.set_position(-1);
        if meta.keyframe {
            output.set_flags(codec::packet::Flags::KEY);
        }
        let time_base = self
            .context
            .stream(stream)
            .ok_or_else(|| format!("stream {stream} is missing"))?
            .time_base();
        output.rescale_ts(Rational(1, 1_000_000), time_base);
        output.set_time_base(time_base);
        output
            .write_interleaved(&mut self.context)
            .map_err(|error| error.to_string())
    }

    pub fn finalize(mut self) -> Result<(), String> {
        self.finish()
    }

    fn finish(&mut self) -> Result<(), String> {
        if self.finalized {
            return Ok(());
        }
        self.context
            .write_trailer()
            .map_err(|error| error.to_string())?;
        self.finalized = true;
        Ok(())
    }
}

impl Drop for MkvMuxer {
    fn drop(&mut self) {
        if let Err(error) = self.finish() {
            eprintln!("MKV trailer finalization failed: {error}");
        }
    }
}

// Calls are serialized by the capture or replay-save worker.
unsafe impl Send for MkvMuxer {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aac::AacEncoder;

    #[test]
    fn audio_streams_carry_their_titles() {
        let path = std::env::temp_dir().join(format!("latch-titles-{}.mkv", std::process::id()));
        let titles = [source_title(false), source_title(true), MIXED_TITLE];
        let mut encoders: Vec<_> = (1u16..)
            .take(titles.len())
            .map(|track| AacEncoder::new(track, &crate::audio::capture_format()).unwrap())
            .collect();
        let audio = titles
            .into_iter()
            .zip(&encoders)
            .map(|(title, encoder)| (title, encoder.parameters()))
            .collect();
        let mut muxer = MkvMuxer::new_audio(&path, audio).unwrap();
        // A file without packets cannot be opened again.
        for encoder in &mut encoders {
            encoder.encode_samples(&[0.0; 4096], 0).unwrap();
            for packet in encoder.flush().unwrap() {
                muxer.write_audio(&packet).unwrap();
            }
        }
        muxer.finalize().unwrap();
        let input = format::input(&path).unwrap();
        let read: Vec<_> = input
            .streams()
            .map(|stream| stream.metadata().get("title").map(str::to_owned))
            .collect();
        drop(input);
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            read,
            ["Game", "Microphone", "Mixed"].map(|t| Some(t.to_owned()))
        );
    }

    /// Encoder, muxer and file for every codec: each picture is there, decodes and is in its place,
    /// also from a key picture in the middle, as in a replay.
    #[test]
    fn every_codec_gives_a_file_that_decodes() {
        let (width, height) = (640u32, 360u32);
        let hdr = Some(Mastering {
            red: [0.68, 0.32],
            green: [0.265, 0.69],
            blue: [0.15, 0.06],
            white: [0.3127, 0.329],
            min_nits: 0.005,
            max_nits: 603.0,
        });
        for (codec, id, hdr) in [
            (VideoCodec::H264, codec::Id::H264, None),
            (VideoCodec::Hevc, codec::Id::HEVC, None),
            (VideoCodec::Av1, codec::Id::AV1, None),
            (VideoCodec::Hevc, codec::Id::HEVC, hdr),
            (VideoCodec::Av1, codec::Id::AV1, hdr),
        ] {
            let d3d = crate::gpu::D3d11::new_nvidia().unwrap();
            let mut encoder = crate::nvenc::NvencEncoder::new(
                d3d,
                codec,
                hdr.is_some(),
                width,
                height,
                60,
                8_000_000,
            )
            .unwrap();
            if (encoder.codec(), encoder.hdr()) != (codec, hdr.is_some()) {
                eprintln!(
                    "skipped: no {} encoder, HDR {}",
                    codec.label(),
                    hdr.is_some()
                );
                continue;
            }
            let mut packets = Vec::new();
            for index in 0..150u32 {
                let pixels = (width * height) as usize;
                let mut picture = vec![luma(index); pixels * 3 / 2];
                picture[pixels..].fill(128);
                let mut pitch = width;
                if hdr.is_some() {
                    // P010 has the 10 bits on top; the step between pictures is less than one of 8 bits.
                    let mut codes = vec![luma10(index) << 6; pixels * 3 / 2];
                    codes[pixels..].fill(512 << 6);
                    picture = codes.into_iter().flat_map(u16::to_le_bytes).collect();
                    pitch = width * 2;
                }
                unsafe {
                    encoder.context().UpdateSubresource(
                        &encoder.input_texture(),
                        0,
                        None,
                        picture.as_ptr().cast(),
                        pitch,
                        0,
                    );
                }
                let time = i64::from(index) * 1_000_000 / 60;
                packets.extend(encoder.encode(time, 16_667, index == 70).unwrap());
            }
            packets.extend(encoder.flush().unwrap());
            let keys: Vec<_> = (0..150).filter(|&at| packets[at].meta.keyframe).collect();
            assert!(keys.starts_with(&[0, 70]), "{codec:?}: {keys:?}");

            for first in [0, 70] {
                let name = format!("latch-{codec:?}-{first}-{}.mkv", std::process::id());
                let path = std::env::temp_dir().join(name);
                let header = encoder.sequence_header();
                let mut muxer =
                    MkvMuxer::new_video(&path, width, height, codec, hdr, header).unwrap();
                for packet in &packets[first..] {
                    muxer.write_video(packet).unwrap();
                }
                muxer.finalize().unwrap();
                let (found, shown) = decode(&path, hdr);
                std::fs::remove_file(&path).unwrap();
                assert_eq!(found, id);
                assert_eq!(shown.len(), 150 - first, "{codec:?}");
                for (index, value) in (first as u32..).zip(shown) {
                    let (expected, margin) = match hdr {
                        Some(_) => (luma10(index), 2),
                        None => (luma(index).into(), 3),
                    };
                    assert!(
                        value.abs_diff(expected) <= margin,
                        "{codec:?} {index}: {value}"
                    );
                }
            }
        }
    }

    fn luma(index: u32) -> u8 {
        (40 + index) as u8
    }

    fn luma10(index: u32) -> u16 {
        (200 + 3 * index) as u16
    }

    /// The file says what the pictures are, and what display HDR was made for.
    fn check_tags(path: &Path, hdr: Option<Mastering>) {
        use ffmpeg::ffi::{AVChromaLocation::AVCHROMA_LOC_LEFT, AVPacketSideDataType::*};
        // The container alone: `format::input` replaces what it says by what the decoder finds.
        let name = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        let mut file = std::ptr::null_mut();
        let none = std::ptr::null_mut();
        let opened = unsafe {
            ffmpeg::ffi::avformat_open_input(&mut file, name.as_ptr(), std::ptr::null(), none)
        };
        assert_eq!(opened, 0);
        let raw = unsafe { &*(**(*file).streams).codecpar };
        let found = (
            color::Primaries::from(raw.color_primaries),
            color::TransferCharacteristic::from(raw.color_trc),
            color::Space::from(raw.color_space),
            color::Range::from(raw.color_range),
        );
        let expected = match hdr {
            Some(_) => (
                color::Primaries::BT2020,
                color::TransferCharacteristic::SMPTE2084,
                color::Space::BT2020NCL,
                color::Range::MPEG,
            ),
            None => (
                color::Primaries::BT709,
                color::TransferCharacteristic::BT709,
                color::Space::BT709,
                color::Range::MPEG,
            ),
        };
        assert_eq!(found, expected);
        assert_eq!(raw.chroma_location, AVCHROMA_LOC_LEFT);
        let side_data = match raw.nb_coded_side_data {
            0 => &[],
            count => unsafe { std::slice::from_raw_parts(raw.coded_side_data, count as usize) },
        };
        assert!(
            side_data
                .iter()
                .all(|data| data.type_ != AV_PKT_DATA_CONTENT_LIGHT_LEVEL)
        );
        let mastering = side_data
            .iter()
            .find(|data| data.type_ == AV_PKT_DATA_MASTERING_DISPLAY_METADATA)
            .map(|data| unsafe { &*data.data.cast::<MasteringMetadata>() });
        assert_eq!(mastering.is_some(), hdr.is_some());
        if let Some((found, wanted)) = mastering.zip(hdr) {
            let near = |found: ffmpeg::ffi::AVRational, wanted: f32| {
                let found = f64::from(found.num) / f64::from(found.den);
                assert!(
                    (found - f64::from(wanted)).abs() < 0.0001,
                    "{found} {wanted}"
                );
            };
            let points = [wanted.red, wanted.green, wanted.blue, wanted.white];
            let stored = found.primaries.iter().chain([&found.white]);
            for (stored, point) in stored.zip(points) {
                near(stored[0], point[0]);
                near(stored[1], point[1]);
            }
            near(found.min_luminance, wanted.min_nits);
            near(found.max_luminance, wanted.max_nits);
            assert_eq!((found.has_primaries, found.has_luminance), (1, 1));
        }
        unsafe { ffmpeg::ffi::avformat_close_input(&mut file) };
    }

    /// The codec and the brightness in the middle of every picture.
    fn decode(path: &Path, hdr: Option<Mastering>) -> (codec::Id, Vec<u16>) {
        check_tags(path, hdr);
        let mut input = format::input(path).unwrap();
        let parameters = input.stream(0).unwrap().parameters();
        let id = parameters.id();
        let context = codec::context::Context::from_parameters(parameters).unwrap();
        let mut decoder = context.decoder().video().unwrap();
        let mut shown = Vec::new();
        let mut take = |decoder: &mut codec::decoder::Video| {
            let mut picture = ffmpeg::frame::Video::empty();
            while decoder.receive_frame(&mut picture).is_ok() {
                let line = &picture.data(0)[picture.stride(0) * 180..];
                shown.push(match picture.format() {
                    format::Pixel::YUV420P10LE => u16::from_le_bytes([line[640], line[641]]),
                    _ => line[320].into(),
                });
                assert_eq!(
                    picture.format() == format::Pixel::YUV420P10LE,
                    hdr.is_some()
                );
                if hdr.is_some() {
                    // Said by the bitstream itself.
                    assert_eq!(
                        picture.color_transfer_characteristic(),
                        color::TransferCharacteristic::SMPTE2084
                    );
                }
            }
        };
        let mut packet = codec::packet::Packet::empty();
        while packet.read(&mut input).is_ok() {
            decoder.send_packet(&packet).unwrap();
            take(&mut decoder);
        }
        decoder.send_eof().unwrap();
        take(&mut decoder);
        (id, shown)
    }
}
