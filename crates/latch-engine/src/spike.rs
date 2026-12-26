use std::fs::{OpenOptions, create_dir_all};
use std::io::Write;
use std::path::Path;

use serde::Serialize;

use crate::gpu::D3d11;
use crate::nvenc::NvencEncoder;

#[derive(Serialize)]
pub struct EncodeSpikeResult {
    pub output: String,
    pub api_version: String,
    pub frames: u64,
    pub bytes: usize,
}

pub fn encode_h264(output: &Path) -> Result<EncodeSpikeResult, String> {
    let parent = output
        .parent()
        .ok_or_else(|| "output path needs a parent directory".to_owned())?;
    create_dir_all(parent).map_err(|error| error.to_string())?;
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(output)
        .map_err(|error| format!("cannot create {}: {error}", output.display()))?;
    let d3d = D3d11::new_nvidia()?;
    let mut encoder = NvencEncoder::new(
        d3d,
        latch_shared::VideoCodec::H264,
        false,
        640,
        360,
        60,
        8_000_000,
    )?;
    let version = encoder.negotiated_version();
    file.write_all(encoder.sequence_header())
        .map_err(|error| error.to_string())?;
    let mut bytes = encoder.sequence_header().len();
    let mut frames = 0;
    for index in 0..=120u64 {
        let packets = if index < 120 {
            encoder.upload_test_pattern();
            encoder.encode((index * 1_000_000 / 60) as i64, 1_000_000 / 60, false)?
        } else {
            encoder.flush()?
        };
        for packet in packets {
            file.write_all(&packet.data)
                .map_err(|error| error.to_string())?;
            bytes += packet.data.len();
            frames += 1;
        }
    }
    file.flush().map_err(|error| error.to_string())?;
    Ok(EncodeSpikeResult {
        output: output.display().to_string(),
        api_version: format!("{}.{}", version.0, version.1),
        frames,
        bytes,
    })
}
