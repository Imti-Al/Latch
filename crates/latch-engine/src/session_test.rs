//! Scripted end-to-end session run used for validation (writes to the real per-game folders).

use std::path::PathBuf;
use std::time::Duration;

use crate::control::session_options;
use crate::output::{available_output_path, local_timestamp};
use crate::session::{Backend, Session};
use crate::settings::{self, output_root};

pub fn run(pid: Option<u32>, backend: Backend) -> Result<String, String> {
    let mut config = settings::load();
    config.capture_target = latch_shared::CaptureTarget::Foreground;
    let session = Session::start(session_options(&config, pid, Some(backend))?)?;
    let path = |replay: bool| {
        available_output_path(
            &output_root(&config),
            &session.shared.executable,
            local_timestamp(),
            replay,
        )
    };
    let wait = |seconds| std::thread::sleep(Duration::from_secs(seconds));
    let mut outputs: Vec<(&str, PathBuf)> = Vec::new();

    wait(4);
    let replay_only = session
        .save_replay(path(true))?
        .join()
        .map_err(|_| "save panicked")??;
    outputs.push(("replay_only", replay_only));

    wait(1);
    session.start_recording(path(false), true)?;
    wait(3);
    if let Some(recording) = session.stop_recording()? {
        outputs.push(("preroll_recording", recording));
    }

    wait(1);
    session.start_recording(path(false), false)?;
    wait(2);
    if let Some(recording) = session.stop_recording()? {
        outputs.push(("clean_recording", recording));
    }

    let replay_after = session
        .save_replay(path(true))?
        .join()
        .map_err(|_| "save panicked")??;
    outputs.push(("replay_after_recordings", replay_after));

    let shared = session.shared.clone();
    session.stop()?;
    let error = shared
        .last_error
        .lock()
        .ok()
        .and_then(|error| error.clone());
    let mut report = serde_json::json!({
        "backend": shared.backend().unwrap_or("none"),
        "executable": shared.executable,
        "encoded_frames": shared.encoded_frames.load(std::sync::atomic::Ordering::Relaxed),
        "last_error": error,
    });
    for (name, output) in outputs {
        report[name] = output.display().to_string().into();
    }
    Ok(report.to_string())
}
