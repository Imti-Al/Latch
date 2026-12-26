//! Storage limit and free-space guard. Deletion is opt-in (`storage_limit_gb`), happens only after a
//! save, and only ever touches recordings that still have the name Latch gave them, are no favourites
//! and have no project of the app.

use std::path::{Path, PathBuf};

use latch_shared::{has_project, is_favourite, latch_name};
use windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
use windows::core::HSTRING;

const GB: u64 = 1024 * 1024 * 1024;
/// About seven minutes at 20 Mbps: enough to notice and stop before the disk is full.
pub const RECORDING_RESERVE: u64 = GB;

struct Recording {
    stamp: String,
    path: PathBuf,
    bytes: u64,
}

fn recordings(root: &Path) -> Vec<Recording> {
    let mut found = Vec::new();
    for folder in std::fs::read_dir(root).into_iter().flatten().flatten() {
        // `file_type` does not follow links, so nothing outside the output folder is reached.
        if !folder.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let game = folder.file_name().to_string_lossy().into_owned();
        for file in std::fs::read_dir(folder.path())
            .into_iter()
            .flatten()
            .flatten()
        {
            let path = file.path();
            let stem = path.file_stem().unwrap_or_default().to_string_lossy();
            let Some(name) = latch_name(&game, &stem) else {
                continue;
            };
            let video = path.extension().is_some_and(|extension| extension == "mkv");
            if let (true, Ok(info)) = (video, file.metadata())
                && info.is_file()
                && !is_favourite(&path)
                && !has_project(&path)
            {
                found.push(Recording {
                    stamp: name.stamp.to_owned(),
                    bytes: info.len(),
                    path,
                });
            }
        }
    }
    found
}

/// Deletes the oldest recordings until the rest fits `limit` bytes. `keep` (the file just saved) stays
/// even if it is larger than the limit; files in use cannot be deleted and are skipped.
fn enforce(root: &Path, limit: u64, keep: &Path) -> Vec<PathBuf> {
    let mut all = recordings(root);
    all.sort_by(|a, b| a.stamp.cmp(&b.stamp).then_with(|| a.path.cmp(&b.path)));
    let mut total: u64 = all.iter().map(|recording| recording.bytes).sum();
    let mut deleted = Vec::new();
    for recording in all {
        if total <= limit {
            break;
        }
        // It may have become a favourite or got a project since they were listed.
        let wanted = is_favourite(&recording.path) || has_project(&recording.path);
        if recording.path == keep || wanted {
            continue;
        }
        match std::fs::remove_file(&recording.path) {
            Ok(()) => {
                total -= recording.bytes;
                deleted.push(recording.path);
            }
            Err(error) => eprintln!(
                "storage limit: {} stays ({error})",
                recording.path.display()
            ),
        }
    }
    deleted
}

/// Applies the limit after `saved` was written, on its own thread.
pub fn after_save(root: PathBuf, limit_gb: u32, saved: PathBuf) {
    // Test override: the real limits are too large for a script.
    let limit = std::env::var("LATCH_TEST_STORAGE_LIMIT")
        .ok()
        .and_then(|bytes| bytes.parse().ok())
        .unwrap_or(u64::from(limit_gb) * GB);
    if limit_gb == 0 {
        return;
    }
    std::thread::spawn(move || {
        for path in enforce(&root, limit, &saved) {
            eprintln!("storage limit: deleted {}", path.display());
        }
    });
}

/// Refuses early when `needed` bytes are not free, instead of leaving a cut-off file.
pub fn check_space(root: &Path, needed: u64) -> Result<(), String> {
    // The folder may not exist yet; any existing parent is on the same drive.
    let Some(existing) = root.ancestors().find(|folder| folder.exists()) else {
        return Ok(());
    };
    let mut free = 0u64;
    let known = unsafe {
        GetDiskFreeSpaceExW(
            &HSTRING::from(existing.as_os_str()),
            Some(&mut free),
            None,
            None,
        )
    };
    // An unusual drive that cannot answer must not stop a recording.
    if known.is_ok() && free < needed {
        return Err(format!(
            "not enough free space in {}: {:.1} GB left, {:.1} GB needed",
            root.display(),
            free as f64 / GB as f64,
            needed as f64 / GB as f64
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limit_deletes_only_the_oldest_latch_recordings() {
        let root = std::env::temp_dir().join(format!("latch-storage-{}", std::process::id()));
        let file = |folder: &str, name: &str| {
            let path = root.join(folder).join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, [0u8; 100]).unwrap();
            path
        };
        let oldest = file("a", "a_2026-01-01_00-00-00.mkv");
        let second = file("b", "b_2026-01-02_00-00-00_Replay.mkv");
        let third = file("a", "a_2026-01-03_00-00-00.mkv");
        let saved = file("a", "a_2026-01-04_00-00-00.mkv");
        let favourite = file("a", "a_2026-01-01_00-00-01.mkv");
        latch_shared::set_favourite(&favourite, true).unwrap();
        let edited = file("a", "a_2026-01-01_00-00-02.mkv");
        std::fs::write(latch_shared::project_file(&edited), "{}").unwrap();
        let mine = [
            favourite,
            edited,
            file("a", "a_2026-01-01_00-00-00_keep.mkv"),
            file("a", "favourite.mkv"),
            file("a", "a_2026-01-01_00-00-00.png"),
            file("a", "b_2026-01-01_00-00-00.mkv"),
        ];
        assert!(enforce(&root, 400, &saved).is_empty());
        assert_eq!(enforce(&root, 250, &saved), [oldest, second]);
        assert!(third.exists());
        // The new file stays even when it alone is over the limit.
        assert_eq!(enforce(&root, 10, &saved), [third]);
        assert!(saved.exists() && mine.iter().all(|path| path.exists()));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn missing_space_is_refused_even_for_a_new_folder() {
        let folder = std::env::temp_dir().join("latch-not-created").join("yet");
        assert!(check_space(&folder, 1).is_ok());
        assert!(
            check_space(&folder, u64::MAX)
                .unwrap_err()
                .contains("free space")
        );
    }
}
