//! External-process hook validation: launch `dx11_target` (which never links the hook), inject
//! `latch_hook.dll`, consume until the target exits, encode to MKV.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::convert::VideoConverter;
use crate::gpu::D3d11;
use crate::hook_capture::HookSource;
use crate::mux::MkvMuxer;
use crate::nvenc::NvencEncoder;

pub fn hook_dll_path() -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    Ok(exe.with_file_name("latch_hook.dll"))
}

/// `target_flags` are passed to dx11_target (--resize, --msaa, --srgb).
pub fn run(output: &Path, target_flags: &[String]) -> Result<String, String> {
    let target = std::env::current_exe()
        .map_err(|error| error.to_string())?
        .with_file_name("dx11_target.exe");
    let mut child = Command::new(target)
        .arg("4")
        .args(target_flags)
        .spawn()
        .map_err(|error| format!("cannot start D3D11 target: {error}"))?;
    let result = consume(output, child.id(), None);
    if result.is_err() {
        let _ = child.kill();
    }
    let _ = child.wait();
    result
}

/// Attach to an already running process (e.g. a game) for `seconds` or until it exits.
pub fn attach(output: &Path, pid: u32, seconds: u64) -> Result<String, String> {
    crate::hook_policy::may_hook(pid, &crate::profiles::process_name(pid)?, false)?;
    consume(
        output,
        pid,
        Some(std::time::Instant::now() + Duration::from_secs(seconds)),
    )
}

fn consume(
    output: &Path,
    pid: u32,
    deadline: Option<std::time::Instant>,
) -> Result<String, String> {
    let mut source = HookSource::attach(pid, &hook_dll_path()?, Duration::from_secs(10))?;
    let d3d = D3d11::new_nvidia()?;
    // Size the output from the first frame exactly like the real session: a smaller fixed size
    // made the video processor point-sample a large downscale (coloured speckle).
    let started = std::time::Instant::now();
    let (width, height) = loop {
        if let Some(frame) = source.next_frame(&d3d.device, &d3d.context, 50)? {
            break crate::wgc::scaled_output_dimensions(frame.width, frame.height);
        }
        if started.elapsed() > Duration::from_secs(5) {
            return Err("the hooked process produced no frame".into());
        }
    };
    let mut encoder = NvencEncoder::new(
        d3d,
        latch_shared::VideoCodec::H264,
        false,
        width,
        height,
        60,
        20_000_000,
    )?;
    let mut muxer = MkvMuxer::new_video(
        output,
        width,
        height,
        encoder.codec(),
        None,
        encoder.sequence_header(),
    )?;
    let mut converter: Option<(u32, u32, VideoConverter)> = None;
    let mut frames = 0u64;
    let mut sizes = Vec::new();
    let mut diag = crate::diag::Diag::from_env();
    let mut submitted = 0u64;
    let quality_frames: u64 = std::env::var("LATCH_QUALITY_FRAMES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    while !source.process_exited() && deadline.is_none_or(|end| std::time::Instant::now() < end) {
        let Some(frame) = source.next_frame(encoder.device(), encoder.context(), 50)? else {
            continue;
        };
        if converter
            .as_ref()
            .is_none_or(|(w, h, _)| (*w, *h) != (frame.width, frame.height))
        {
            // Resize: new input size, same encoder size (the processor scales).
            converter = Some((
                frame.width,
                frame.height,
                VideoConverter::new(encoder.d3d(), frame.width, frame.height, width, height, 60)?,
            ));
            sizes.push(format!("{}x{}", frame.width, frame.height));
        }
        let (_, _, converter) = converter.as_ref().expect("converter exists");
        converter.convert(&frame.texture, &encoder.input_texture())?;
        if let Some(diag) = diag.as_mut() {
            diag.frame(frame.timestamp_100ns, latch_hook::qpc_100ns());
            // LATCH_QUALITY_FRAMES=N: keep the first N submitted source frames bit-exactly.
            // Every submitted frame yields exactly one packet in order, so frame k of this file
            // is frame k of the recording.
            if submitted < quality_frames {
                diag.stash(encoder.device(), encoder.context(), &frame.texture)?;
            }
            if submitted == crate::diag::DUMP_FRAME {
                diag.dump(
                    "source",
                    encoder.device(),
                    encoder.context(),
                    &frame.texture,
                    false,
                )?;
                let nv12 = encoder.input_texture();
                diag.dump("nv12", encoder.device(), encoder.context(), &nv12, false)?;
            }
        }
        submitted += 1;
        for packet in encoder.encode(frame.timestamp_100ns / 10, 1_000_000 / 60, false)? {
            muxer.write_video(&packet)?;
            frames += 1;
        }
    }
    for packet in encoder.flush()? {
        muxer.write_video(&packet)?;
        frames += 1;
    }
    if let Some(diag) = diag.as_ref() {
        diag.write_stash(encoder.device(), encoder.context())?;
    }
    muxer.finalize()?;
    let (faults, last_error) = source.producer_faults();
    Ok(format!(
        "{{\"output\":{:?},\"frames\":{frames},\"input_sizes\":{sizes:?},\"consumer_skipped\":{},\"producer_dropped\":{},\"producer_faults\":{faults},\"last_error\":\"{last_error:#x}\",\"consumer_faults\":{}}}",
        output.display(),
        source.skipped,
        source.producer_dropped(),
        source.consumer_faults
    ))
}
