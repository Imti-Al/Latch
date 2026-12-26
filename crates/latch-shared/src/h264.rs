//! H.264 byte formats: Annex B (what encoders deliver) and AVCC (what MKV stores).

pub fn annex_b_to_avcc(data: &[u8]) -> Result<Vec<u8>, String> {
    let nals = annex_b_nals(data)?;
    let mut output = Vec::with_capacity(data.len() + nals.len() * 4);
    for nal in nals {
        let len = u32::try_from(nal.len()).map_err(|_| "H.264 NAL unit is too large".to_owned())?;
        output.extend_from_slice(&len.to_be_bytes());
        output.extend_from_slice(nal);
    }
    Ok(output)
}

pub fn avcc_config(sequence_header: &[u8]) -> Result<Vec<u8>, String> {
    let mut sps = None;
    let mut pps = None;
    for nal in annex_b_nals(sequence_header)? {
        match nal.first().map(|byte| byte & 0x1f) {
            Some(7) if sps.is_none() => sps = Some(nal),
            Some(8) if pps.is_none() => pps = Some(nal),
            _ => {}
        }
    }
    let sps = sps.ok_or_else(|| "NVENC sequence header has no SPS".to_owned())?;
    let pps = pps.ok_or_else(|| "NVENC sequence header has no PPS".to_owned())?;
    if sps.len() < 4 || sps.len() > u16::MAX as usize || pps.len() > u16::MAX as usize {
        return Err("invalid H.264 SPS/PPS size".into());
    }
    let mut config = Vec::with_capacity(11 + sps.len() + pps.len());
    config.extend_from_slice(&[1, sps[1], sps[2], sps[3], 0xff, 0xe1]);
    config.extend_from_slice(&(sps.len() as u16).to_be_bytes());
    config.extend_from_slice(sps);
    config.push(1);
    config.extend_from_slice(&(pps.len() as u16).to_be_bytes());
    config.extend_from_slice(pps);
    Ok(config)
}

pub fn annex_b_nals(mut data: &[u8]) -> Result<Vec<&[u8]>, String> {
    let mut nals = Vec::new();
    while !data.is_empty() {
        let (prefix, start) =
            find_start_code(data).ok_or_else(|| "H.264 data is not Annex-B".to_owned())?;
        data = &data[start..];
        let end =
            find_start_code(&data[prefix..]).map_or(data.len(), |(offset, _)| prefix + offset);
        if end > prefix {
            nals.push(&data[prefix..end]);
        }
        data = &data[end..];
    }
    if nals.is_empty() {
        return Err("H.264 Annex-B data has no NAL units".into());
    }
    Ok(nals)
}

fn find_start_code(data: &[u8]) -> Option<(usize, usize)> {
    let index = data.windows(3).position(|window| window == [0, 0, 1])?;
    if index >= 1 && data[index - 1] == 0 {
        Some((index - 1, index + 3))
    } else {
        Some((index, index + 3))
    }
}

/// Whether pictures encoded under one `avcC` record decode correctly under the other. The level and the
/// VUI (display and buffering hints) may differ; they take no part in decoding.
pub fn same_decoding(a: &[u8], b: &[u8]) -> bool {
    let fields = |config| {
        let (sps, pps) = avcc_headers(config)?;
        let used = pps.iter().rposition(|byte| *byte != 0)?;
        Some((sps_fields(sps)?, &pps[..=used]))
    };
    let first = fields(a);
    first.is_some() && first == fields(b)
}

/// The SPS and PPS of an `avcC` record with one of each and 4-byte NAL lengths, as Latch writes it.
fn avcc_headers(config: &[u8]) -> Option<(&[u8], &[u8])> {
    fn unit(data: &[u8]) -> Option<(&[u8], &[u8])> {
        let (length, rest) = data.split_first_chunk()?;
        rest.split_at_checked(u16::from_be_bytes(*length) as usize)
    }
    let (start, rest) = config.split_at_checked(6)?;
    if start[0] != 1 || start[4] & 3 != 3 || start[5] & 0x1f != 1 {
        return None;
    }
    let (sps, rest) = unit(rest)?;
    let (count, rest) = rest.split_first()?;
    let (pps, _) = unit(rest)?;
    (*count == 1).then_some((sps, pps))
}

/// Everything in the SPS before the VUI except the level. `None` for forms Latch's encoder does not
/// produce (profiles other than High, scaling lists, interlaced).
fn sps_fields(nal: &[u8]) -> Option<Vec<u32>> {
    let (header, body) = nal.split_at_checked(4)?;
    if header[0] & 0x1f != 7 || header[1] != 100 {
        return None;
    }
    let data = without_emulation(body);
    let mut bits = Bits { data, at: 0 };
    // Id, chroma format, luma and chroma depth, lossless mode.
    let mut fields = vec![bits.golomb()?, bits.golomb()?, bits.golomb()?];
    fields.extend([bits.golomb()?, bits.bit()?]);
    let scaling_lists = bits.bit()?;
    // Bits of the picture number, how the display order is coded.
    fields.extend([bits.golomb()?, bits.golomb()?]);
    match fields.last() {
        Some(0) => fields.push(bits.golomb()?),
        Some(2) => {}
        _ => return None,
    }
    // Reference pictures, gaps allowed, width, height.
    fields.extend([bits.golomb()?, bits.bit()?, bits.golomb()?, bits.golomb()?]);
    let progressive = bits.bit()?;
    if scaling_lists == 1 || progressive == 0 {
        return None;
    }
    fields.push(bits.bit()?);
    let cropped = bits.bit()?;
    fields.push(cropped);
    for _ in 0..cropped * 4 {
        fields.push(bits.golomb()?);
    }
    Some(fields)
}

/// The data of a NAL unit without the bytes that only keep it from looking like a start code.
pub(crate) fn without_emulation(nal: &[u8]) -> Vec<u8> {
    let mut data = Vec::with_capacity(nal.len());
    for &byte in nal {
        if byte != 3 || !data.ends_with(&[0, 0]) {
            data.push(byte);
        }
    }
    data
}

pub(crate) struct Bits {
    pub data: Vec<u8>,
    pub at: usize,
}

impl Bits {
    pub fn bit(&mut self) -> Option<u32> {
        let byte = self.data.get(self.at / 8)?;
        let bit = byte >> (7 - self.at % 8) & 1;
        self.at += 1;
        Some(u32::from(bit))
    }

    /// An Exp-Golomb number, `ue(v)` in the standard.
    pub fn golomb(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while self.bit()? == 0 {
            zeros += 1;
        }
        let mut value = 1u32;
        for _ in 0..zeros {
            value = value.checked_mul(2)? + self.bit()?;
        }
        Some(value - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 1440p60 from Latch's encoder, and from FFmpeg's `h264_nvenc`, whose VUI has buffering hints.
    const LATCH: &[u8] = &[
        0x67, 0x64, 0, 0x33, 0xac, 0x2b, 0x20, 5, 0, 0x16, 0xb6, 2, 0x20, 0, 0, 0x7d, 0, 0, 0x3a,
        0x98, 0x10, 0x80,
    ];
    const FFMPEG: &[u8] = &[
        0x67, 0x64, 0, 0x33, 0xac, 0x2b, 0x20, 5, 0, 0x16, 0xb6, 2, 0x20, 0, 0, 0x7d, 0, 0, 0x3a,
        0x98, 0x1c, 0, 0, 0x0f, 0x42, 0x40, 0, 0x0f, 0x42, 0x41, 0x77, 0x97, 5, 1,
    ];
    const PPS: &[u8] = &[0x68, 0xeb, 0x8f, 0x2c];

    fn config(sps: &[u8], pps: &[u8]) -> Vec<u8> {
        avcc_config(&[&[0, 0, 0, 1], sps, &[0, 0, 0, 1], pps].concat()).unwrap()
    }

    #[test]
    fn only_display_hints_and_level_may_differ_between_headers() {
        let latch = config(LATCH, PPS);
        assert!(same_decoding(&latch, &config(FFMPEG, PPS)));
        let mut level = LATCH.to_vec();
        level[3] = 0x34;
        assert!(same_decoding(&latch, &config(&level, PPS)));
        // Another picture number length, size, or PPS.
        for (at, bit) in [(5, 0x01), (9, 0x04)] {
            let mut other = LATCH.to_vec();
            other[at] ^= bit;
            assert!(!same_decoding(&latch, &config(&other, PPS)), "byte {at}");
        }
        assert!(!same_decoding(
            &latch,
            &config(LATCH, &[0x68, 0xeb, 0x8f, 0x3c])
        ));
        assert!(!same_decoding(&[], &[]));
        assert!(!same_decoding(&latch[..20], &latch[..20]));
        let mut short_lengths = latch.clone();
        short_lengths[4] = 0xfd;
        assert!(!same_decoding(&short_lengths, &short_lengths));
    }

    const STREAM: &[u8] = &[
        0, 0, 0, 1, 0x67, 0x64, 0, 0x1f, 0, 0, 1, 0x68, 0xce, 0x06, 0xe2, 0, 0, 1, 0x65, 0x88, 0x80,
    ];

    #[test]
    fn extracts_avcc_decoder_configuration() {
        let config = avcc_config(STREAM).unwrap();
        assert_eq!(&config[..6], &[1, 0x64, 0, 0x1f, 0xff, 0xe1]);
        assert_eq!(&config[6..8], &[0, 4]);
        assert_eq!(&config[8..12], &[0x67, 0x64, 0, 0x1f]);
        assert_eq!(config[12], 1);
        assert_eq!(&config[13..15], &[0, 4]);
    }

    #[test]
    fn converts_all_nals_to_length_prefixed_samples() {
        let sample = annex_b_to_avcc(STREAM).unwrap();
        assert_eq!(&sample[..4], &[0, 0, 0, 4]);
        assert_eq!(&sample[8..12], &[0, 0, 0, 4]);
        assert_eq!(&sample[16..20], &[0, 0, 0, 3]);
        assert_eq!(sample.len(), 23);
    }
}
