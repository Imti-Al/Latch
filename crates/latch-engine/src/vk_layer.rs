//! Per-user registration of the opt-in implicit Vulkan layer.

use std::os::windows::process::CommandExt;
use std::sync::atomic::{AtomicBool, Ordering};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const IMPLICIT_LAYERS: &str = r"HKCU\Software\Khronos\Vulkan\ImplicitLayers";
static ENABLED: AtomicBool = AtomicBool::new(false);

pub fn enabled() -> bool {
    ENABLED.load(Ordering::Acquire)
}

/// Cache the startup setting for backend policy and add/remove only Latch's own registry value.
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
    if output.status.success() || !enabled {
        Ok(())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}
