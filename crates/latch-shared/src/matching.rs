//! Pictures that a clip encodes again and stores under the header of the recording (`trim.rs` in the
//! app): the encoder options that fit Latch's own encoder (`nvenc.rs`), and whether they really do.

use crate::VideoCodec;
use crate::h264::{self, Bits, annex_b_nals, avcc_config, without_emulation};

const HEVC_VPS: u8 = 32;
const HEVC_SPS: u8 = 33;
const HEVC_PPS: u8 = 34;
const AV1_SEQUENCE_HEADER: u8 = 1;

/// FFmpeg's encoder and the options for it that make pictures which decode under the header of Latch's
/// own encoder (`deep`: its 10-bit HDR form, fed with P010; H.264 has none), at a quality with no visible
/// loss (about 44 dB PSNR on a noisy 1080p60 picture with all three). AV1 headers hold the colour
/// description, which the caller has to set. A test in `nvenc.rs` compares the headers.
pub fn matching_encoder(
    codec: VideoCodec,
    deep: bool,
) -> (&'static str, &'static [(&'static str, &'static str)]) {
    match codec {
        VideoCodec::H264 => (
            "h264_nvenc",
            &[
                ("preset", "p4"),
                ("tune", "ll"),
                ("profile", "high"),
                ("rc", "constqp"),
                ("qp", "18"),
            ],
        ),
        VideoCodec::Hevc if deep => (
            "hevc_nvenc",
            &[
                ("preset", "p4"),
                ("tune", "ll"),
                ("profile", "main10"),
                ("rc", "constqp"),
                ("qp", "18"),
            ],
        ),
        VideoCodec::Hevc => (
            "hevc_nvenc",
            &[
                ("preset", "p4"),
                ("tune", "ll"),
                ("profile", "main"),
                ("rc", "constqp"),
                ("qp", "18"),
            ],
        ),
        // The scale of its QP goes to 255.
        VideoCodec::Av1 => (
            "av1_nvenc",
            &[
                ("preset", "p4"),
                ("tune", "ll"),
                ("rc", "constqp"),
                ("qp", "40"),
            ],
        ),
    }
}

/// Whether pictures encoded under one header decode correctly under the other. The level, the tier and
/// display and buffering hints may differ; they take no part in decoding. Both the form that encoders
/// give and the one that files store are understood.
pub fn same_decoding(codec: VideoCodec, a: &[u8], b: &[u8]) -> bool {
    match codec {
        VideoCodec::H264 => {
            let stored = |header: &[u8]| match header.starts_with(&[0, 0]) {
                true => avcc_config(header).ok(),
                false => Some(header.to_vec()),
            };
            let headers = stored(a).zip(stored(b));
            headers.is_some_and(|(a, b)| h264::same_decoding(&a, &b))
        }
        VideoCodec::Hevc => {
            let first = hevc_fields(a);
            first.is_some() && first == hevc_fields(b)
        }
        VideoCodec::Av1 => {
            let first = av1_fields(a);
            first.is_some() && first == av1_fields(b)
        }
    }
}

/// An encoder's packet as a file stores it under the header `config` of the recording: without the
/// encoder's own headers and hints, which refer to it.
pub fn stored_picture(
    codec: VideoCodec,
    config: &[u8],
    key: bool,
    data: &[u8],
) -> Result<Vec<u8>, String> {
    let mut stored = Vec::with_capacity(data.len() + 16);
    if codec == VideoCodec::Av1 {
        if key {
            // Every key picture carries the header, as in the recording: decoders and MP4 expect it.
            let header = av1_sequence_header(config).ok_or("the recording has no AV1 header")?;
            stored.extend_from_slice(header);
        }
        for (kind, unit) in av1_units(data).ok_or("the encoder gave damaged AV1 data")? {
            // Frame header, tile group, frame.
            if matches!(kind, 3 | 4 | 6) {
                stored.extend_from_slice(unit);
            }
        }
        return Ok(stored);
    }
    for nal in annex_b_nals(data)? {
        let slice = match codec {
            VideoCodec::H264 => matches!(nal[0] & 0x1f, 1 | 5),
            _ => hevc_kind(nal) < HEVC_VPS,
        };
        if slice {
            stored.extend_from_slice(&(nal.len() as u32).to_be_bytes());
            stored.extend_from_slice(nal);
        }
    }
    Ok(stored)
}

/// The parameter sets of a stored HEVC header (`hvcC`) for pictures with 4-byte NAL lengths; none for
/// other forms.
pub fn hevc_parameter_sets(config: &[u8]) -> Vec<Vec<u8>> {
    let units = hvcc_units(config).unwrap_or_default();
    let sets = units
        .into_iter()
        .filter(|nal| (HEVC_VPS..=HEVC_PPS).contains(&hevc_kind(nal)));
    sets.map(<[u8]>::to_vec).collect()
}

/// A stored HEVC picture without its copies of `sets`; `None` if it has none.
pub fn without_parameter_sets(data: &[u8], sets: &[Vec<u8>]) -> Option<Vec<u8>> {
    let mut rest = data;
    let mut kept = Vec::new();
    while let Some((length, after)) = rest.split_first_chunk() {
        let (nal, next) = after.split_at_checked(u32::from_be_bytes(*length) as usize)?;
        if !sets.iter().any(|set| set == nal) {
            kept.push(&rest[..4 + nal.len()]);
        }
        rest = next;
    }
    let length: usize = kept.iter().map(|unit| unit.len()).sum();
    (rest.is_empty() && length < data.len()).then(|| kept.concat())
}

fn hevc_kind(nal: &[u8]) -> u8 {
    nal.first().map_or(u8::MAX, |byte| byte >> 1 & 0x3f)
}

/// All NAL units of an `hvcC` record with 4-byte NAL lengths.
fn hvcc_units(config: &[u8]) -> Option<Vec<&[u8]>> {
    let (start, mut rest) = config.split_at_checked(23)?;
    if start[0] != 1 || start[21] & 3 != 3 {
        return None;
    }
    let mut units = Vec::new();
    for _ in 0..start[22] {
        let (array, after) = rest.split_first_chunk::<3>()?;
        rest = after;
        for _ in 0..u16::from_be_bytes([array[1], array[2]]) {
            let (length, after) = rest.split_first_chunk()?;
            let (unit, after) = after.split_at_checked(u16::from_be_bytes(*length) as usize)?;
            units.push(unit);
            rest = after;
        }
    }
    Some(units)
}

/// What the only SPS and the only PPS say about decoding. The VPS repeats some of it and is not used to
/// decode a single layer.
fn hevc_fields(header: &[u8]) -> Option<(Vec<u32>, Vec<u8>)> {
    let units = match header.starts_with(&[0, 0]) {
        true => annex_b_nals(header).ok()?,
        false => hvcc_units(header)?,
    };
    let only = |kind| {
        let mut found = units.iter().filter(|nal| hevc_kind(nal) == kind);
        found.next().filter(|_| found.next().is_none())
    };
    let (sps, pps) = (only(HEVC_SPS)?, only(HEVC_PPS)?);
    let used = pps.iter().rposition(|byte| *byte != 0)?;
    Some((hevc_sps_fields(sps)?, pps[..=used].to_vec()))
}

/// Everything in the SPS before the VUI except the tier and the level. `None` for forms Latch's encoder
/// does not produce (profiles other than Main and Main 10, layers, scaling lists, PCM, long-term references).
fn hevc_sps_fields(nal: &[u8]) -> Option<Vec<u32>> {
    let data = without_emulation(nal.get(2..)?);
    // Id and layers, profile, 10 bytes of compatibility and constraints, level.
    let start = data.get(..12)?;
    if start[0] & 0x0e != 0 || !matches!(start[1] & 0xdf, 1 | 2) {
        return None;
    }
    let mut fields: Vec<u32> = start.iter().map(|byte| u32::from(*byte)).collect();
    fields[1] &= 0xdf;
    let mut bits = Bits { data, at: 13 * 8 };
    // Id, chroma format (4:2:0), width, height.
    fields.extend([bits.golomb()?, bits.golomb()?]);
    if fields.last() != Some(&1) {
        return None;
    }
    fields.extend([bits.golomb()?, bits.golomb()?]);
    let cropped = bits.bit()?;
    fields.push(cropped);
    for _ in 0..cropped * 4 {
        fields.push(bits.golomb()?);
    }
    // Luma and chroma depth, bits of the picture number, buffered and reordered pictures, latency.
    fields.extend([bits.golomb()?, bits.golomb()?, bits.golomb()?, bits.bit()?]);
    fields.extend([bits.golomb()?, bits.golomb()?, bits.golomb()?]);
    // Sizes of blocks and transforms.
    for _ in 0..6 {
        fields.push(bits.golomb()?);
    }
    let scaling_lists = bits.bit()?;
    // Asymmetric partitions, sample adaptive offset.
    fields.extend([bits.bit()?, bits.bit()?]);
    let pcm = bits.bit()?;
    if scaling_lists == 1 || pcm == 1 {
        return None;
    }
    let reference_sets = bits.golomb()?;
    fields.push(reference_sets);
    for set in 0..reference_sets {
        // Derived from the set before.
        if set > 0 && bits.bit()? == 1 {
            return None;
        }
        let (before, after) = (bits.golomb()?, bits.golomb()?);
        fields.extend([before, after]);
        for _ in 0..before.checked_add(after)? {
            fields.extend([bits.golomb()?, bits.bit()?]);
        }
    }
    let long_term = bits.bit()?;
    // Motion vectors from other pictures, smoothing.
    fields.extend([bits.bit()?, bits.bit()?]);
    (long_term == 0).then_some(fields)
}

/// The OBUs of AV1 data with their kinds. `None` if one does not say its size.
fn av1_units(mut data: &[u8]) -> Option<Vec<(u8, &[u8])>> {
    let mut units = Vec::new();
    while let Some(&header) = data.first() {
        if header & 2 == 0 {
            return None;
        }
        let mut at = 1 + usize::from(header >> 2 & 1);
        let mut size = 0usize;
        for shift in (0..56).step_by(7) {
            let byte = *data.get(at)?;
            at += 1;
            size |= usize::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                break;
            }
        }
        let (unit, rest) = data.split_at_checked(at.checked_add(size)?)?;
        units.push((header >> 3 & 15, unit));
        data = rest;
    }
    Some(units)
}

/// The sequence header OBU in an `av1C` record or in what an encoder gives.
fn av1_sequence_header(header: &[u8]) -> Option<&[u8]> {
    // An OBU never starts with this byte (its first bit is always 0).
    let units = match header.first() {
        Some(0x81) => header.get(4..)?,
        _ => header,
    };
    let mut found = av1_units(units)?
        .into_iter()
        .filter(|(kind, _)| *kind == AV1_SEQUENCE_HEADER);
    let (_, unit) = found.next()?;
    found.next().is_none().then_some(unit)
}

/// All bits of the sequence header except the level and the tier. `None` for forms Latch's encoder does
/// not produce (still pictures, timing information, several operating points).
fn av1_fields(header: &[u8]) -> Option<Vec<u32>> {
    let unit = av1_sequence_header(header)?;
    // One byte of size: the header is short.
    if unit[0] & 4 != 0 || unit[1] & 0x80 != 0 {
        return None;
    }
    let mut bits = Bits {
        data: unit[2..].to_vec(),
        at: 0,
    };
    let mut take = |count: usize| -> Option<Vec<u32>> { (0..count).map(|_| bits.bit()).collect() };
    let mut fields = take(3)?;
    // Still picture (2), timing, display delay, further operating points (5).
    if take(9)?.contains(&1) {
        return None;
    }
    fields.extend(take(12)?);
    let level = take(5)?.iter().fold(0, |level, bit| level * 2 + bit);
    if level > 7 {
        take(1)?;
    }
    while let Some(bit) = take(1) {
        fields.extend(bit);
    }
    // The end is marked by a one and filled with zeros.
    let used = fields.iter().rposition(|bit| *bit == 1)?;
    fields.truncate(used);
    Some(fields)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 640x360 at 60 fps from Latch's encoder.
    const HEVC: &[u8] = &[
        0, 0, 0, 1, 0x40, 1, 0x0c, 1, 0xff, 0xff, 1, 0x60, 0, 0, 3, 0, 0x90, 0, 0, 3, 0, 0, 3, 0,
        0x5d, 0x97, 2, 0x40, 0, 0, 0, 1, 0x42, 1, 1, 1, 0x60, 0, 0, 3, 0, 0x90, 0, 0, 3, 0, 0, 3,
        0, 0x5d, 0xa0, 5, 2, 1, 0x81, 0xf1, 0xb9, 0x65, 0xd2, 0x90, 0x84, 0x64, 0x5f, 0xf8, 0xc0,
        0x40, 0x40, 0, 0, 3, 0, 0x40, 0, 0, 0x0f, 2, 0, 0, 0, 1, 0x44, 1, 0xc1, 0x93, 0x7c, 0x0c,
        0xc9,
    ];
    const AV1: &[u8] = &[
        0x0a, 0x0b, 0, 0, 0, 0x42, 0x62, 0x7f, 0xb3, 0x80, 0x43, 0x30, 8,
    ];

    fn hvcc(annex_b: &[u8]) -> Vec<u8> {
        let mut config = vec![0; 23];
        (config[0], config[21], config[22]) = (1, 0x0f, 3);
        for nal in annex_b_nals(annex_b).unwrap() {
            config.extend([hevc_kind(nal), 0, 1, 0, nal.len() as u8]);
            config.extend_from_slice(nal);
        }
        config
    }

    #[test]
    fn only_hints_level_and_tier_may_differ_between_hevc_headers() {
        let same = |other: &[u8]| same_decoding(VideoCodec::Hevc, &hvcc(HEVC), other);
        assert!(same(HEVC));
        // Tier, level, a hint in the VUI.
        for (at, bit) in [(35, 0x20), (49, 0x08), (75, 0x04)] {
            let mut other = HEVC.to_vec();
            other[at] ^= bit;
            assert!(same(&other) && same(&hvcc(&other)), "byte {at}");
        }
        // Profile, width, block sizes, reference pictures, PPS.
        for (at, bit) in [(35, 3), (52, 1), (57, 1), (61, 1), (84, 1)] {
            let mut other = HEVC.to_vec();
            other[at] ^= bit;
            assert!(!same(&other), "byte {at}");
        }
        // Main 10 is understood, and is not Main.
        let mut deep = HEVC.to_vec();
        deep[35] ^= 3;
        assert!(same_decoding(VideoCodec::Hevc, &deep, &hvcc(&deep)));
        let mut short_lengths = hvcc(HEVC);
        short_lengths[21] = 0x0d;
        assert!(!same_decoding(
            VideoCodec::Hevc,
            &short_lengths,
            &short_lengths
        ));
        assert!(!same_decoding(VideoCodec::Hevc, &[], &[]));
    }

    #[test]
    fn only_level_and_tier_may_differ_between_av1_headers() {
        let config = [&[0x81, 0, 0x0c, 0], AV1].concat();
        let same = |other: &[u8]| same_decoding(VideoCodec::Av1, &config, other);
        assert!(same(AV1));
        // The level is 8 with a tier bit; 4 has none, so all that follows moves by one bit.
        let bits = |bytes: &[u8]| -> Vec<u8> {
            let bit = |byte: &u8| (0..8).rev().map(|n| byte >> n & 1).collect::<Vec<_>>();
            bytes.iter().flat_map(bit).collect()
        };
        let mut moved = bits(&AV1[2..]);
        moved.splice(24..30, [0, 0, 1, 0, 0]);
        moved.push(0);
        let byte = |bits: &[u8]| bits.iter().fold(0, |byte, bit| byte * 2 + bit);
        let moved: Vec<u8> = moved.chunks(8).map(byte).collect();
        assert!(same(&[&AV1[..2], &moved].concat()));
        // Width, order hints.
        for (at, bit) in [(6, 1), (9, 1)] {
            let mut other = AV1.to_vec();
            other[at] ^= bit;
            assert!(!same(&other), "byte {at}");
        }
        assert!(!same_decoding(VideoCodec::Av1, &[], &[]));
    }

    #[test]
    fn pictures_are_stored_without_the_encoders_headers() {
        let picture = [&[0, 0, 0, 1, 0x4e, 1, 5][..], HEVC, &[0, 0, 1, 0x26, 1, 9]].concat();
        let stored = stored_picture(VideoCodec::Hevc, &[], true, &picture).unwrap();
        assert_eq!(stored, [0, 0, 0, 3, 0x26, 1, 9]);

        let config = [&[0x81, 0, 0x0c, 0], AV1].concat();
        // Temporal delimiter, another header, a frame.
        let picture = [0x12, 0, 0x0a, 1, 7, 0x32, 2, 8, 9];
        let stored = |key| stored_picture(VideoCodec::Av1, &config, key, &picture).unwrap();
        assert_eq!(stored(true), [AV1, &[0x32, 2, 8, 9]].concat());
        assert_eq!(stored(false), [0x32, 2, 8, 9]);
    }

    #[test]
    fn copies_of_the_header_are_taken_out_of_hevc_pictures() {
        let sets = hevc_parameter_sets(&hvcc(HEVC));
        assert_eq!(sets.len(), 3);
        let slice = [0, 0, 0, 3, 0x26, 1, 9];
        let mut picture = Vec::new();
        for set in &sets {
            picture.extend((set.len() as u32).to_be_bytes());
            picture.extend(set);
        }
        picture.extend(slice);
        assert_eq!(
            without_parameter_sets(&picture, &sets).as_deref(),
            Some(&slice[..])
        );
        assert_eq!(without_parameter_sets(&slice, &sets), None);
        assert_eq!(
            without_parameter_sets(&picture[..picture.len() - 1], &sets),
            None
        );
    }
}
