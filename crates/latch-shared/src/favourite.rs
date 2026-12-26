//! The mark of a favourite file: an NTFS stream of the file itself, so it follows the file when it is
//! renamed or moved and there is no list to keep in step.

use std::fs::OpenOptions;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

const FILE_WRITE_ATTRIBUTES: u32 = 0x100;

/// The NTFS stream of this name in a file.
pub(crate) fn stream(path: &Path, name: &str) -> PathBuf {
    let mut stream = path.as_os_str().to_owned();
    stream.push(":");
    stream.push(name);
    stream.into()
}

fn mark(path: &Path) -> PathBuf {
    stream(path, "latch.favourite")
}

/// Changes the streams of an existing file and keeps the time of its last change, which tells when the
/// file was made.
pub(crate) fn keeping_time(
    path: &Path,
    change: impl FnOnce() -> std::io::Result<()>,
) -> std::io::Result<()> {
    // Writing a stream of a missing file would create the file.
    let modified = std::fs::metadata(path)?.modified()?;
    change()?;
    OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .open(path)?
        .set_modified(modified)
}

pub fn is_favourite(path: &Path) -> bool {
    std::fs::metadata(mark(path)).is_ok()
}

/// Keeps the time of the last change.
pub fn set_favourite(path: &Path, favourite: bool) -> std::io::Result<()> {
    keeping_time(path, || {
        if favourite {
            std::fs::write(mark(path), b"1")
        } else if is_favourite(path) {
            std::fs::remove_file(mark(path))
        } else {
            Ok(())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mark_follows_the_file_and_changes_nothing_else() {
        let folder = std::env::temp_dir().join(format!("latch-favourite-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let (path, renamed) = (folder.join("a.mkv"), folder.join("b.mkv"));
        assert!(set_favourite(&path, true).is_err() && !path.exists());
        std::fs::write(&path, b"video").unwrap();
        let modified = || std::fs::metadata(&renamed).unwrap().modified().unwrap();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert!(!is_favourite(&path));
        std::thread::sleep(std::time::Duration::from_millis(20));
        set_favourite(&path, true).unwrap();
        std::fs::rename(&path, &renamed).unwrap();
        assert!(is_favourite(&renamed) && !is_favourite(&path));
        assert_eq!(
            (std::fs::read(&renamed).unwrap(), modified()),
            (b"video".to_vec(), before)
        );
        set_favourite(&renamed, false).unwrap();
        set_favourite(&renamed, false).unwrap();
        assert!(!is_favourite(&renamed));
        assert_eq!(modified(), before);
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
