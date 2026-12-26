//! The name Latch gave a file, kept in an NTFS stream of the file before it is renamed: the type, the time
//! and the link between a clip and its recording are read from that name.

use std::path::Path;

use crate::favourite::{keeping_time, stream};

const STREAM: &str = "latch.name";

/// The name (without extension) the file had when Latch made it, if it was kept.
pub fn original_name(path: &Path) -> Option<String> {
    let name = std::fs::read_to_string(stream(path, STREAM)).ok()?;
    (!name.is_empty()).then_some(name)
}

/// Writes the name only if none is kept yet, so that a second rename does not lose the first name.
pub fn keep_original_name(path: &Path, stem: &str) -> std::io::Result<()> {
    if original_name(path).is_some() {
        return Ok(());
    }
    keeping_time(path, || std::fs::write(stream(path, STREAM), stem))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_name_stays_with_the_file() {
        let folder = std::env::temp_dir().join(format!("latch-original-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let (path, renamed) = (folder.join("a.mkv"), folder.join("b.mkv"));
        assert!(keep_original_name(&path, "a").is_err() && !path.exists());
        std::fs::write(&path, b"video").unwrap();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        assert_eq!(original_name(&path), None);
        std::thread::sleep(std::time::Duration::from_millis(20));
        keep_original_name(&path, "a").unwrap();
        std::fs::rename(&path, &renamed).unwrap();
        keep_original_name(&renamed, "b").unwrap();
        assert_eq!(original_name(&renamed).as_deref(), Some("a"));
        let after = std::fs::metadata(&renamed).unwrap().modified().unwrap();
        assert_eq!(
            (std::fs::read(&renamed).unwrap(), after),
            (b"video".to_vec(), before)
        );
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
