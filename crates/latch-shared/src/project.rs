//! Where the unfinished edit of a recording is kept: a small file beside it, so that it moves with the
//! library, works on every drive and stays when the recording is gone. Its content belongs to the app.

use std::path::{Path, PathBuf};

pub const PROJECT_EXTENSION: &str = "latch";

/// `game.mkv.latch` for `game.mkv`.
pub fn project_file(recording: &Path) -> PathBuf {
    let mut file = recording.as_os_str().to_owned();
    file.push(".");
    file.push(PROJECT_EXTENSION);
    file.into()
}

/// The storage limit neither counts nor deletes such a recording.
pub fn has_project(recording: &Path) -> bool {
    // Any other error must not make the recording look free to delete.
    !matches!(std::fs::metadata(project_file(recording)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound)
}
