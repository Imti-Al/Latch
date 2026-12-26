use std::fs::{File, OpenOptions, create_dir_all};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileTimestamp {
    pub year: u16,
    pub month: u16,
    pub day: u16,
    pub hour: u16,
    pub minute: u16,
    pub second: u16,
}

#[cfg(windows)]
pub fn local_timestamp() -> FileTimestamp {
    let time = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    FileTimestamp {
        year: time.wYear,
        month: time.wMonth,
        day: time.wDay,
        hour: time.wHour,
        minute: time.wMinute,
        second: time.wSecond,
    }
}

pub fn output_path(root: &Path, game: &str, timestamp: FileTimestamp, replay: bool) -> PathBuf {
    let game = sanitize_game_name(game);
    let suffix = if replay { "_Replay" } else { "" };
    let filename = format!(
        "{game}_{:04}-{:02}-{:02}_{:02}-{:02}-{:02}{suffix}.mkv",
        timestamp.year,
        timestamp.month,
        timestamp.day,
        timestamp.hour,
        timestamp.minute,
        timestamp.second
    );
    root.join(game).join(filename)
}

pub fn available_output_path(
    root: &Path,
    game: &str,
    timestamp: FileTimestamp,
    replay: bool,
) -> PathBuf {
    available(output_path(root, game, timestamp, replay))
}

pub fn available_screenshot_path(root: &Path, game: &str, timestamp: FileTimestamp) -> PathBuf {
    available(output_path(root, game, timestamp, false).with_extension("png"))
}

/// `base`, or with a counter when that name is taken.
fn available(base: PathBuf) -> PathBuf {
    let extension = base
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or("mkv")
        .to_owned();
    for index in 0..1000 {
        if index == 0 && !base.exists() {
            return base;
        }
        if index > 0 {
            let stem = base
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("recording");
            let candidate = base.with_file_name(format!("{stem}_{index:02}.{extension}"));
            if !candidate.exists() {
                return candidate;
            }
        }
    }
    base.with_file_name(format!(
        "{}_{:04}.{extension}",
        base.file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or("recording"),
        9999
    ))
}

pub fn create_output_file(path: &Path) -> Result<File, String> {
    let parent = path
        .parent()
        .ok_or_else(|| "output path needs a parent directory".to_owned())?;
    create_dir_all(parent).map_err(|error| error.to_string())?;
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|error| format!("cannot create {}: {error}", path.display()))
}

pub fn sanitize_game_name(name: &str) -> String {
    let mut sanitized: String = name
        .chars()
        .map(|character| {
            if character.is_control() || r#"<>:\"/\\|?*"#.contains(character) {
                '_'
            } else {
                character
            }
        })
        .collect();
    // `truncate` panics inside a multi-byte character.
    let cut = (0..=60).rev().find(|&at| sanitized.is_char_boundary(at));
    sanitized.truncate(cut.unwrap_or(0));
    let trimmed = sanitized.trim_end_matches([' ', '.']).trim();
    let sanitized = if trimmed.is_empty() { "Other" } else { trimmed };
    if is_reserved_windows_name(sanitized) {
        format!("_{sanitized}")
    } else {
        sanitized.to_owned()
    }
}

fn is_reserved_windows_name(name: &str) -> bool {
    let uppercase = name.to_ascii_uppercase();
    matches!(uppercase.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (uppercase.len() == 4
            && (uppercase.starts_with("COM") || uppercase.starts_with("LPT"))
            && uppercase.as_bytes()[3].is_ascii_digit())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_uses_safe_game_folder_and_replay_suffix() {
        let path = output_path(
            Path::new("recordings"),
            "Game: Name?",
            FileTimestamp {
                year: 2026,
                month: 12,
                day: 1,
                hour: 2,
                minute: 3,
                second: 4,
            },
            true,
        );
        assert_eq!(
            path,
            Path::new("recordings/Game_ Name_/Game_ Name__2026-12-01_02-03-04_Replay.mkv")
        );
    }

    #[test]
    fn available_path_adds_a_bounded_collision_suffix() {
        let root = Path::new("target");
        let timestamp = FileTimestamp {
            year: 2026,
            month: 12,
            day: 1,
            hour: 2,
            minute: 3,
            second: 4,
        };
        let base = available_output_path(root, "CollisionTest", timestamp, true);
        std::fs::create_dir_all(base.parent().unwrap()).unwrap();
        File::create(&base).unwrap();
        let next = available_output_path(root, "CollisionTest", timestamp, true);
        assert_ne!(base, next);
        assert!(
            next.file_name()
                .unwrap()
                .to_string_lossy()
                .ends_with("_01.mkv")
        );
        let _ = std::fs::remove_file(base);
    }

    #[test]
    fn reserved_blank_and_traversal_names_cannot_escape() {
        assert_eq!(sanitize_game_name("CON"), "_CON");
        assert_eq!(sanitize_game_name(".."), "Other");
        assert_eq!(sanitize_game_name("../outside"), ".._outside");
        assert_eq!(sanitize_game_name("name. "), "name");
    }

    #[test]
    fn long_non_ascii_names_are_cut_at_a_character_boundary() {
        // Byte 60 falls inside a two-byte character.
        let name = format!("a{}", "é".repeat(40));
        assert_eq!(sanitize_game_name(&name), format!("a{}", "é".repeat(29)));
    }
}
