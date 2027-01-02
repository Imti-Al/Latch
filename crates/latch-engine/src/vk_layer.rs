//! Per-user registration of the opt-in implicit Vulkan layer.

use std::os::windows::process::CommandExt;
use std::sync::atomic::{AtomicBool, Ordering};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const IMPLICIT_LAYERS: &str = r"HKCU\Software\Khronos\Vulkan\ImplicitLayers";
static ENABLED: AtomicBool = AtomicBool::new(false);

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// Cache the startup setting for backend policy and add/remove Latch's registry value. Values of
/// other programs are never touched.
pub fn configure(enabled: bool) {
    ENABLED.store(enabled, Ordering::Release);
    // Isolated tests provide VK_ADD_IMPLICIT_LAYER_PATH to the test app instead of touching HKCU.
    if std::env::var_os("LATCH_TEST_NO_VK_REGISTER").is_some() {
        return;
    }
    if let Err(error) = set_registered(enabled) {
        eprintln!("Vulkan layer registration failed: {error}");
    }
}

fn manifest_path() -> Result<std::path::PathBuf, String> {
    Ok(std::env::current_exe()
        .map_err(|error| error.to_string())?
        .with_file_name("latch_vk_layer.json"))
}

fn set_registered(enabled: bool) -> Result<(), String> {
    let manifest = manifest_path()?;
    let value = manifest.to_string_lossy().into_owned();
    let mut command = std::process::Command::new("reg");
    // tools\vulkan-check.ps1 points this at a scratch key so tests never touch Khronos' key.
    let key = std::env::var("LATCH_TEST_VK_KEY").unwrap_or_else(|_| IMPLICIT_LAYERS.to_owned());
    let key = key.as_str();
    if enabled {
        if !manifest.is_file() || !manifest.with_file_name("latch_vk_layer.dll").is_file() {
            return Err(format!(
                "{} and latch_vk_layer.dll must be beside the engine",
                manifest.display()
            ));
        }
        command.args(["add", key, "/v", &value, "/t", "REG_DWORD", "/d", "0", "/f"]);
    } else {
        command.args(["delete", key, "/v", &value, "/f"]);
    }
    let output = command
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|error| error.to_string())?;
    // Deleting a value that is already absent is the wanted state.
    if !output.status.success() && enabled {
        return Err(String::from_utf8_lossy(&output.stderr).trim().to_owned());
    }
    if enabled {
        remove_other_copies(key, &value)?;
    }
    Ok(())
}

/// Vulkan loads only the first layer of a name, so the one of another copy of Latch (installed
/// twice, or a folder that was moved) would keep this engine's layer out of every game.
fn remove_other_copies(key: &str, own: &str) -> Result<(), String> {
    let reg = |arguments: &[&str]| {
        std::process::Command::new("reg")
            .args(arguments)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .map_err(|error| error.to_string())
    };
    let listed = reg(&["query", key])?;
    for other in other_copies(&String::from_utf8_lossy(&listed.stdout), own) {
        eprintln!("Vulkan layer: removing the registration of another copy of Latch: {other}");
        reg(&["delete", key, "/v", other, "/f"])?;
    }
    Ok(())
}

/// Layer manifests of Latch other than `own` in the output of `reg query`.
fn other_copies<'a>(listed: &'a str, own: &str) -> Vec<&'a str> {
    listed
        .lines()
        .filter_map(|line| Some(line.split_once("    REG_")?.0.trim()))
        .filter(|name| {
            name.to_ascii_lowercase().ends_with(r"\latch_vk_layer.json")
                && !name.eq_ignore_ascii_case(own)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_other_copies_of_latch_are_found() {
        let listed = concat!(
            "\r\nHKEY_CURRENT_USER\\Software\\Khronos\\Vulkan\\ImplicitLayers\r\n",
            "    C:\\other\\layer.json    REG_DWORD    0x0\r\n",
            "    C:\\My Programs\\Latch\\latch_vk_layer.json    REG_DWORD    0x0\r\n",
            "    D:\\Latch\\latch_vk_layer.json    REG_DWORD    0x0\r\n",
        );
        assert_eq!(
            other_copies(listed, r"d:\latch\latch_vk_layer.json"),
            [r"C:\My Programs\Latch\latch_vk_layer.json"]
        );
    }
}
