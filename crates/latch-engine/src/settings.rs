//! Loads `%APPDATA%\Latch\config.json` (written with defaults on first run).

use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};

use latch_shared::EngineConfig;
pub use latch_shared::data_directory;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Shell::{FOLDERID_Videos, KF_FLAG_DEFAULT, SHGetKnownFolderPath};

pub fn save(config: &EngineConfig) -> Result<(), String> {
    let text = serde_json::to_string_pretty(config).map_err(|error| error.to_string())?;
    replace(&data_directory().join("config.json"), &text).map_err(|error| error.to_string())
}

/// Replaces the file as a whole: nobody reads half of it, and a crash leaves the old one.
fn replace(path: &Path, text: &str) -> std::io::Result<()> {
    let new = path.with_extension("json.new");
    let mut file = std::fs::File::create(&new)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    // A program that has the settings open can refuse this for a moment.
    for _ in 0..10 {
        if std::fs::rename(&new, path).is_ok() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let renamed = std::fs::rename(&new, path);
    if renamed.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    renamed
}

/// A broken file is reported and left untouched; defaults apply until it is fixed.
pub fn load() -> EngineConfig {
    let path = data_directory().join("config.json");
    let config = match std::fs::read_to_string(&path) {
        Ok(text) => serde_json::from_str::<EngineConfig>(&text)
            .map_err(|error| error.to_string())
            .and_then(|config| config.validate().map(|()| config))
            .unwrap_or_else(|error| {
                eprintln!("{}: {error}; using default settings", path.display());
                EngineConfig::default()
            }),
        Err(error) => {
            let config = EngineConfig::default();
            if error.kind() == std::io::ErrorKind::NotFound {
                let written = std::fs::create_dir_all(data_directory()).and_then(|()| {
                    std::fs::write(
                        &path,
                        serde_json::to_string_pretty(&config).unwrap_or_default(),
                    )
                });
                if let Err(error) = written {
                    eprintln!("cannot write {}: {error}", path.display());
                }
            } else {
                eprintln!("cannot read {}: {error}", path.display());
            }
            config
        }
    };
    crate::vk_layer::configure(config.vulkan_layer);
    config
}

pub fn output_root(config: &EngineConfig) -> PathBuf {
    if !config.output_directory.is_empty() {
        let path = PathBuf::from(&config.output_directory);
        if path.is_absolute() {
            return path;
        }
        eprintln!("output_directory must be an absolute path; using the Videos folder");
    }
    videos_folder().join("Latch")
}

fn videos_folder() -> PathBuf {
    let known = unsafe { SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None) };
    let path = known.ok().and_then(|text| {
        let path = unsafe { text.to_string() }.ok();
        unsafe { CoTaskMemFree(Some(text.0.cast())) };
        path
    });
    path.map(PathBuf::from)
        .unwrap_or_else(|| data_directory().join("Videos"))
}

const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";

pub fn autostart_enabled() -> bool {
    // shortcut: reg.exe instead of the registry API; swap if startup handling grows.
    std::process::Command::new("reg")
        .args(["query", RUN_KEY, "/v", "Latch"])
        .creation_flags(0x0800_0000)
        .output()
        .is_ok_and(|output| output.status.success())
}

pub fn set_autostart(enabled: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|error| error.to_string())?;
    let mut command = std::process::Command::new("reg");
    if enabled {
        let value = format!("\"{}\" --background", exe.display());
        command.args([
            "add", RUN_KEY, "/v", "Latch", "/t", "REG_SZ", "/d", &value, "/f",
        ]);
    } else {
        command.args(["delete", RUN_KEY, "/v", "Latch", "/f"]);
    }
    let output = command
        .creation_flags(0x0800_0000)
        .output()
        .map_err(|error| error.to_string())?;
    // Deleting a value that is not there is already the wanted state.
    if output.status.success() || !enabled {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn settings_are_replaced_and_leave_nothing_behind() {
        let folder = std::env::temp_dir().join(format!("latch-settings-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("config.json");
        super::replace(&file, "first, longer").unwrap();
        super::replace(&file, "second").unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "second");
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);
        std::fs::remove_dir_all(folder).unwrap();
    }
}
