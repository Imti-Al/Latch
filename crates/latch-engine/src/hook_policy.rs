//! Whether to inject the game hook, use the Vulkan layer, or use WGC, decided once per arm.
//!
//! Policy (reference: OBS Studio's game capture, `plugins/win-capture/game-capture.c`; its
//! process blacklist is the base of the shared exclusion list, GPL-2.0):
//! - Window targets try the D3D11/D3D12/OpenGL hook first at any window size; WGC is the fallback.
//! - Never inject into excluded applications, anti-cheat-protected games, or processes Latch may
//!   not inspect. The Vulkan layer applies the same shared checks in its own process.
//! - A Direct3D game whose Vulkan instances cannot present (published by the layer) gets the hook.
//! - Vulkan uses the implicit layer only when enabled and already loaded; otherwise WGC starts
//!   at once with a restart/enable explanation. A process with `opengl32.dll` and neither Direct3D
//!   nor Vulkan gets the hook (OpenGL swap detours); processes not rendering yet use WGC.
//!
//! Costs one process open, one module list and one directory listing per arm; nothing runs in the
//! background.

use windows::Win32::Foundation::{CloseHandle, HMODULE};
use windows::Win32::System::ProcessStatus::{
    EnumProcessModulesEx, GetModuleBaseNameW, LIST_MODULES_ALL,
};
use windows::Win32::System::Threading::{
    OpenEventW, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ,
    QueryFullProcessImageNameW, SYNCHRONIZATION_SYNCHRONIZE,
};
use windows::core::{HSTRING, PWSTR};

pub use latch_shared::{anti_cheat, excluded};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameBackend {
    Hook,
    VulkanLayer,
}

/// Apply the process safety checks that both capture backends share, returning lower-case modules.
fn policy_modules(pid: u32, executable: &str) -> Result<Vec<String>, String> {
    if excluded(executable) {
        return Err(format!("{executable} is not a game"));
    }
    let (path, modules) = inspect(pid)
        .map_err(|error| format!("{executable} cannot be inspected ({error}); not injecting"))?;
    if let Some(reason) = anti_cheat(executable, &path, &modules) {
        return Err(format!(
            "{executable} is protected by anti-cheat ({reason}); not injecting"
        ));
    }
    Ok(modules)
}

/// Whether a process looks like something that draws a game: a graphics API is loaded, or it is
/// protected so well that Latch cannot look (WGC never touches it). Only a supporting signal.
pub fn renders(pid: u32, executable: &str) -> bool {
    match inspect(pid) {
        Ok((path, modules)) => {
            has_direct3d(&modules)
                || has_opengl(&modules)
                || modules.iter().any(|module| {
                    matches!(module.as_str(), "vulkan-1.dll" | "d3d9.dll" | "d3d10.dll")
                })
                || anti_cheat(executable, &path, &modules).is_some()
        }
        Err(_) => true,
    }
}

/// `Ok(())` when the DXGI hook may be injected into `pid`, else the reason not to inject.
pub fn may_hook(pid: u32, executable: &str) -> Result<(), String> {
    let modules = policy_modules(pid, executable)?;
    graphics(&modules).map_err(|reason| format!("{executable} {reason}"))
}

/// Automatic backend choice after the common exclusion and anti-cheat policy.
pub fn decide(pid: u32, executable: &str, vulkan_layer: bool) -> Result<GameBackend, String> {
    let modules = policy_modules(pid, executable)?;
    choose(&modules, executable, vulkan_layer, vulkan_offscreen(pid))
}

/// Whether the Vulkan layer in `pid` has published that none of its instances can present.
fn vulkan_offscreen(pid: u32) -> bool {
    let name = HSTRING::from(latch_hook::vulkan_offscreen_name(pid));
    match unsafe { OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, &name) } {
        Ok(event) => {
            unsafe {
                let _ = CloseHandle(event);
            }
            true
        }
        Err(_) => false,
    }
}

fn choose(
    modules: &[String],
    executable: &str,
    vulkan_layer: bool,
    vulkan_offscreen: bool,
) -> Result<GameBackend, String> {
    let vulkan = modules.iter().any(|module| module == "vulkan-1.dll");
    let layer = modules.iter().any(|module| module == "latch_vk_layer.dll");
    // A loaded layer proves a Vulkan instance exists. Prefer it over D3D module heuristics:
    // NVIDIA's Vulkan WSI can itself load d3d12.dll, and that must not cause Vulkan injection.
    // Only the layer's word that no instance can present makes it a Direct3D game.
    if vulkan && layer && !(vulkan_offscreen && has_direct3d(modules)) {
        if vulkan_layer {
            return Ok(GameBackend::VulkanLayer);
        }
        return Err(format!(
            "{executable} renders with Vulkan and vulkan_layer is disabled; enable it and restart the game"
        ));
    }
    if has_direct3d(modules) {
        return Ok(GameBackend::Hook);
    }
    if vulkan {
        if !vulkan_layer {
            return Err(format!(
                "{executable} renders with Vulkan and vulkan_layer is disabled; enable it and restart the game"
            ));
        }
        return Err(format!(
            "{executable} renders with Vulkan but latch_vk_layer.dll is not loaded; restart the game after enabling vulkan_layer"
        ));
    }
    // OpenGL: many apps load opengl32.dll without rendering with it. The hook faults with
    // E_NOINTERFACE on its first swap if it cannot capture (no interop), a non-rendering process
    // just runs into the attach timeout; either way WGC takes over.
    if has_opengl(modules) {
        return Ok(GameBackend::Hook);
    }
    Err(format!(
        "{executable} has no Direct3D 11/12 or OpenGL device (software or not started rendering yet)"
    ))
}

fn has_direct3d(modules: &[String]) -> bool {
    modules
        .iter()
        .any(|module| module == "d3d11.dll" || module == "d3d12.dll")
}

fn has_opengl(modules: &[String]) -> bool {
    modules.iter().any(|module| module == "opengl32.dll")
}

/// The hook needs Direct3D 11/12 or OpenGL; Vulkan must never take the injection path.
fn graphics(modules: &[String]) -> Result<(), String> {
    if has_direct3d(modules) {
        Ok(())
    } else if modules.iter().any(|module| module == "vulkan-1.dll") {
        Err("renders with Vulkan; use the Vulkan layer rather than injection".into())
    } else if has_opengl(modules) {
        Ok(())
    } else {
        Err("has no Direct3D 11/12 or OpenGL device (software or not started rendering yet)".into())
    }
}

/// Executable path and lower-case module names of `pid`.
fn inspect(pid: u32) -> Result<(std::path::PathBuf, Vec<String>), String> {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid)
            .map_err(|error| error.message())?;
        let result = (|| {
            let mut buffer = [0u16; 1024];
            let mut length = buffer.len() as u32;
            QueryFullProcessImageNameW(
                process,
                PROCESS_NAME_WIN32,
                PWSTR(buffer.as_mut_ptr()),
                &mut length,
            )
            .map_err(|error| error.message())?;
            let path =
                std::path::PathBuf::from(String::from_utf16_lossy(&buffer[..length as usize]));
            let mut handles = vec![HMODULE::default(); 1024];
            let mut needed = 0u32;
            EnumProcessModulesEx(
                process,
                handles.as_mut_ptr(),
                (handles.len() * size_of::<HMODULE>()) as u32,
                &mut needed,
                LIST_MODULES_ALL,
            )
            .map_err(|error| error.message())?;
            let count = (needed as usize / size_of::<HMODULE>()).min(handles.len());
            let modules = handles[..count]
                .iter()
                .filter_map(|module| {
                    let mut name = [0u16; 260];
                    let length = GetModuleBaseNameW(process, Some(*module), &mut name) as usize;
                    (length > 0)
                        .then(|| String::from_utf16_lossy(&name[..length]).to_ascii_lowercase())
                })
                .collect();
            Ok((path, modules))
        })();
        let _ = CloseHandle(process);
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn modules(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn graphics_accepts_direct3d_11_12_or_opengl_but_never_vulkan() {
        assert!(graphics(&modules(&["kernel32.dll", "d3d11.dll"])).is_ok());
        assert!(graphics(&modules(&["d3d12.dll", "dxgi.dll"])).is_ok());
        assert!(graphics(&modules(&["kernel32.dll", "opengl32.dll"])).is_ok());
        assert!(
            graphics(&modules(&["vulkan-1.dll"]))
                .unwrap_err()
                .contains("Vulkan")
        );
        // A Vulkan process that also loaded opengl32.dll is still a Vulkan process.
        assert!(
            graphics(&modules(&["vulkan-1.dll", "opengl32.dll"]))
                .unwrap_err()
                .contains("Vulkan")
        );
        assert!(graphics(&modules(&["kernel32.dll"])).is_err());
    }

    #[test]
    fn a_direct3d_game_gets_the_hook_only_when_its_vulkan_cannot_present() {
        let both = modules(&["d3d11.dll", "vulkan-1.dll", "latch_vk_layer.dll"]);
        let vulkan = modules(&["vulkan-1.dll", "latch_vk_layer.dll"]);
        for setting in [true, false] {
            assert_eq!(choose(&both, "game", setting, true), Ok(GameBackend::Hook));
        }
        // Unknown or able to present: the layer or WGC, never the hook.
        assert_eq!(
            choose(&both, "game", true, false),
            Ok(GameBackend::VulkanLayer)
        );
        assert!(choose(&both, "game", false, false).is_err());
        assert_eq!(
            choose(&vulkan, "game", true, true),
            Ok(GameBackend::VulkanLayer)
        );
    }
}
