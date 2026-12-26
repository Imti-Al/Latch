use ffmpeg_next as ffmpeg;
use ffmpeg_next::{ChannelLayout, Rational, codec, format, frame};
use windows::Win32::Media::Audio::{WAVEFORMATEX, WAVEFORMATEXTENSIBLE};
use windows::Win32::Media::Multimedia::KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;

use crate::audio::AudioPacket;
use crate::replay::{EncodedPacket, PacketKind, PacketMeta};

pub struct AacEncoder {
    encoder: codec::encoder::audio::Encoder,
    sample_rate: u32,
    channels: u16,
    track: u16,
    pending_timestamp_us: Option<i64>,
    last_frame_us: Option<i64>,
    pending: Vec<f32>,
    next_sequence: u64,
}

impl AacEncoder {
    // shortcut: the first AAC path accepts 48 kHz stereo f32 WASAPI; add swresample conversion for other formats.
    pub fn new(track: u16, format_bytes: &[u8]) -> Result<Self, String> {
        let format = unsafe { &*(format_bytes.as_ptr().cast::<WAVEFORMATEX>()) };
        let extensible_float = format.wFormatTag == 0xfffe
            && format_bytes.len() >= std::mem::size_of::<WAVEFORMATEXTENSIBLE>()
            && unsafe {
                std::ptr::read_unaligned(
                    format_bytes
                        .as_ptr()
                        .add(std::mem::offset_of!(WAVEFORMATEXTENSIBLE, SubFormat))
                        .cast::<windows::core::GUID>(),
                )
            } == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT;
        let ieee_float = format.wFormatTag == 3 || extensible_float;
        if !ieee_float
            || format.nChannels != 2
            || format.nSamplesPerSec != 48_000
            || format.wBitsPerSample != 32
        {
            return Err("AAC currently requires 48 kHz stereo f32 WASAPI input".into());
        }
        ffmpeg::init().map_err(|error| error.to_string())?;
        let codec = codec::encoder::find(codec::Id::AAC)
            .ok_or_else(|| "FFmpeg AAC encoder is unavailable".to_owned())?;
        let context = codec::context::Context::new_with_codec(codec);
        let mut encoder = context
            .encoder()
            .audio()
            .map_err(|error| error.to_string())?;
        encoder.set_rate(48_000);
        encoder.set_channel_layout(ChannelLayout::STEREO);
        encoder.set_format(format::Sample::F32(format::sample::Type::Planar));
        encoder.set_bit_rate(128_000);
        encoder.set_time_base(Rational(1, 48_000));
        let encoder = encoder.open_as(codec).map_err(|error| error.to_string())?;
        Ok(Self {
            encoder,
            sample_rate: 48_000,
            channels: 2,
            track,
            pending_timestamp_us: None,
            last_frame_us: None,
            pending: Vec::new(),
            next_sequence: 0,
        })
    }

    pub fn parameters(&self) -> codec::Parameters {
        codec::Parameters::from(&self.encoder)
    }

    pub fn encode(&mut self, packet: &AudioPacket) -> Result<Vec<EncodedPacket>, String> {
        let input = unsafe {
            std::slice::from_raw_parts(
                packet.data.as_ptr().cast::<f32>(),
                packet.frames as usize * self.channels as usize,
            )
        };
        self.encode_samples(input, (packet.qpc_100ns / 10) as i64)
    }

    /// `device_us` = capture time of the first sample.
    pub fn encode_samples(
        &mut self,
        input: &[f32],
        device_us: i64,
    ) -> Result<Vec<EncodedPacket>, String> {
        if self.pending.is_empty() {
            // Re-anchor on the device clock, but never step backwards: the muxer rejects that.
            self.pending_timestamp_us = Some(
                self.last_frame_us
                    .map_or(device_us, |last| device_us.max(last + 1_000)),
            );
        }
        self.pending.extend_from_slice(input);
        let mut packets = Vec::new();
        let frame_samples = 1024 * self.channels as usize;
        while self.pending.len() >= frame_samples {
            let timestamp = self
                .pending_timestamp_us
                .expect("pending audio has a timestamp");
            packets.extend(self.submit_frame(timestamp)?);
            self.pending.drain(..frame_samples);
            self.pending_timestamp_us =
                Some(timestamp + 1024 * 1_000_000 / i64::from(self.sample_rate));
        }
        Ok(packets)
    }

    /// Drops samples left from before a device switch; the next packet re-anchors the clock.
    pub fn discard_partial_frame(&mut self) {
        self.pending.clear();
        self.pending_timestamp_us = None;
    }

    pub fn flush(&mut self) -> Result<Vec<EncodedPacket>, String> {
        let mut packets = Vec::new();
        if !self.pending.is_empty() {
            let frame_samples = 1024 * self.channels as usize;
            self.pending.resize(frame_samples, 0.0);
            let timestamp = self
                .pending_timestamp_us
                .expect("pending audio has a timestamp");
            packets.extend(self.submit_frame(timestamp)?);
            self.pending.clear();
            self.pending_timestamp_us = None;
        }
        self.encoder.send_eof().map_err(|error| error.to_string())?;
        packets.extend(self.receive_packets()?);
        Ok(packets)
    }

    fn submit_frame(&mut self, timestamp_us: i64) -> Result<Vec<EncodedPacket>, String> {
        self.last_frame_us = Some(timestamp_us);
        let samples = timestamp_us * i64::from(self.sample_rate) / 1_000_000;
        let mut frame = frame::Audio::new(
            format::Sample::F32(format::sample::Type::Planar),
            1024,
            ChannelLayout::STEREO,
        );
        frame.set_rate(self.sample_rate);
        frame.set_pts(Some(samples));
        for channel in 0..self.channels as usize {
            let plane = frame.plane_mut::<f32>(channel);
            for (index, sample) in plane.iter_mut().enumerate() {
                *sample = self.pending[index * self.channels as usize + channel];
            }
        }
        self.encoder
            .send_frame(&frame)
            .map_err(|error| error.to_string())?;
        self.receive_packets()
    }

    fn receive_packets(&mut self) -> Result<Vec<EncodedPacket>, String> {
        let mut packets = Vec::new();
        let mut encoded = codec::packet::Packet::empty();
        while self.encoder.receive_packet(&mut encoded).is_ok() {
            let pts = encoded.pts().unwrap_or(0) * 1_000_000 / i64::from(self.sample_rate);
            let dts = encoded.dts().unwrap_or(0) * 1_000_000 / i64::from(self.sample_rate);
            let duration = encoded.duration() * 1_000_000 / i64::from(self.sample_rate);
            let sequence = self.next_sequence;
            self.next_sequence += 1;
            packets.push(EncodedPacket::new(
                PacketMeta {
                    kind: PacketKind::Audio,
                    track: self.track,
                    codec_generation: 1,
                    sequence,
                    pts,
                    dts,
                    duration,
                    keyframe: false,
                    discontinuity: false,
                },
                encoded
                    .data()
                    .ok_or_else(|| "AAC encoder returned an empty packet".to_owned())?
                    .to_vec(),
            ));
        }
        Ok(packets)
    }
}
