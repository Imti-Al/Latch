//! Whether to inject the game hook, use the Vulkan layer, or use WGC, decided once per arm.
//!
//! Policy (reference: OBS Studio's game capture, `plugins/win-capture/game-capture.c`; its
//! process blacklist is the base of the shared exclusion list, GPL-2.0):
//! - Window targets try the D3D11/D3D12/OpenGL hook first at any window size; WGC is the fallback.
//! - Never inject into excluded applications, anti-cheat-protected games, or processes Latch may
//!   not inspect. The Vulkan layer applies the same shared checks in its own process.
//! - The user can lift the anti-cheat rule, and only that one, for a game at their own risk
//!   (`EngineConfig::hooks_despite_anti_cheat`). Nothing is hidden or worked around: an anti-cheat that
//!   blocks the hook leaves WGC.
//! - A Direct3D game whose Vulkan instances cannot present (published by the layer) gets the hook.
//! - Vulkan uses the implicit layer only when enabled and already loaded; otherwise WGC starts
//!   at once with a restart/enable explanation. A process with `opengl32.dll` and neither Direct3D
//!   nor Vulkan gets the hook (OpenGL swap detours); processes not rendering yet use WGC.
//!
//! Costs one process open, one module list and at most six folder listings per arm; nothing runs in the
//! background.

use std::path::PathBuf;
use std::sync::Mutex;

use latch_shared::{AntiCheat, ProtectedProgram, anti_cheat, program_key};
use windows::Win32::Foundation::{CloseHandle, E_ACCESSDENIED, HMODULE};
use windows::Win32::System::ProcessStatus::{
    EnumProcessModulesEx, GetModuleBaseNameW, LIST_MODULES_ALL,
};
use windows::Win32::System::Threading::{
    OpenEventW, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_INFORMATION, PROCESS_VM_READ,
    QueryFullProcessImageNameW, SYNCHRONIZATION_SYNCHRONIZE,
};
use windows::core::{HSTRING, PWSTR};

pub use latch_shared::excluded;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameBackend {
    Hook,
    VulkanLayer,
}

/// How to capture a game directly.
#[derive(Debug, PartialEq, Eq)]
pub struct Decision {
    pub backend: GameBackend,
    /// Anti-cheat found in the game, whose risk the user accepted.
    pub accepted: Option<AntiCheat>,
}

/// A process that passed the checks both capture backends share.
#[derive(Debug)]
struct Admitted {
    /// Lower-case names.
    modules: Vec<String>,
    accepted: Option<AntiCheat>,
}

/// Executable path and lower-case module names of a process, or why Latch may not look.
type Inspected = Result<(PathBuf, Vec<String>), String>;

/// Part of the reason when Windows does not let Latch open the game. Anti-cheat drivers do the same.
pub const NO_ACCESS: &str = "it runs as administrator or is protected";

fn admit(
    executable: &str,
    inspect: impl FnOnce() -> Inspected,
    despite_anti_cheat: bool,
) -> Result<Admitted, String> {
    if excluded(executable) {
        return Err(format!("{executable} is not a game"));
    }
    let (path, modules) = inspect()
        .map_err(|error| format!("{executable} cannot be inspected ({error}); not injecting"))?;
    let found = anti_cheat(executable, &path, &modules);
    if let Some(evidence) = &found {
        remember(executable, evidence);
        if !despite_anti_cheat {
            return Err(format!(
                "{executable} is protected by anti-cheat ({evidence}); not injecting"
            ));
        }
    }
    Ok(Admitted {
        modules,
        accepted: found,
    })
}

/// `EngineStatus::protected_programs`.
static PROTECTED: Mutex<Vec<ProtectedProgram>> = Mutex::new(Vec::new());
const PROTECTED_LIMIT: usize = 20;

/// Programs with anti-cheat that were seen since the engine started, newest first.
pub fn protected_programs() -> Vec<ProtectedProgram> {
    PROTECTED
        .lock()
        .map(|programs| programs.clone())
        .unwrap_or_default()
}

fn remember(executable: &str, evidence: &AntiCheat) {
    if let Ok(mut programs) = PROTECTED.lock() {
        put_first(&mut programs, executable, evidence);
    }
}

fn put_first(programs: &mut Vec<ProtectedProgram>, executable: &str, evidence: &AntiCheat) {
    let key = program_key(executable);
    programs.retain(|program| program_key(&program.exe) != key);
    programs.insert(
        0,
        ProtectedProgram {
            exe: executable.to_owned(),
            evidence: evidence.to_string(),
        },
    );
    programs.truncate(PROTECTED_LIMIT);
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
                || anti_cheat(executable, &path, &modules)
                    .inspect(|evidence| remember(executable, evidence))
                    .is_some()
        }
        Err(_) => true,
    }
}

/// Whether the shared checks let Latch use a hook that is already in the process.
pub fn may_stay(pid: u32, executable: &str, despite_anti_cheat: bool) -> bool {
    admit(executable, || inspect(pid), despite_anti_cheat).is_ok()
}

/// Whether the DXGI hook may be injected into `pid`, else the reason not to inject.
/// `despite_anti_cheat`: `EngineConfig::hooks_despite_anti_cheat` for this program.
pub fn may_hook(pid: u32, executable: &str, despite_anti_cheat: bool) -> Result<Decision, String> {
    let admitted = admit(executable, || inspect(pid), despite_anti_cheat)?;
    graphics(&admitted.modules).map_err(|reason| format!("{executable} {reason}"))?;
    Ok(Decision {
        backend: GameBackend::Hook,
        accepted: admitted.accepted,
    })
}

/// Automatic backend choice after the common exclusion and anti-cheat policy.
/// `despite_anti_cheat` as for `may_hook`.
pub fn decide(
    pid: u32,
    executable: &str,
    vulkan_layer: bool,
    despite_anti_cheat: bool,
) -> Result<Decision, String> {
    let admitted = admit(executable, || inspect(pid), despite_anti_cheat)?;
    settle(admitted, executable, vulkan_layer, vulkan_offscreen(pid))
}

fn settle(
    admitted: Admitted,
    executable: &str,
    vulkan_layer: bool,
    vulkan_offscreen: bool,
) -> Result<Decision, String> {
    let Admitted { modules, accepted } = admitted;
    let backend = choose(&modules, executable, vulkan_layer, vulkan_offscreen)?;
    // shortcut: the layer decides in the game, does not know the user's choice and stays inert there;
    // asking it would only cost the attach timeout. Lift this when the layer is told.
    if let (GameBackend::VulkanLayer, Some(evidence)) = (backend, &accepted) {
        return Err(format!(
            "{executable} renders with Vulkan and has anti-cheat ({evidence}); the Vulkan layer stays off there"
        ));
    }
    Ok(Decision { backend, accepted })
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

fn inspect(pid: u32) -> Inspected {
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_INFORMATION | PROCESS_VM_READ, false, pid)
            .map_err(|error| {
                if error.code() == E_ACCESSDENIED {
                    NO_ACCESS.to_owned()
                } else {
                    error.message()
                }
            })?;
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
            let path = PathBuf::from(String::from_utf16_lossy(&buffer[..length as usize]));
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
    use latch_shared::{EngineConfig, GameProfile};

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

    /// `None` = refused; else whether the risk was taken for anti-cheat.
    fn admitted(executable: &str, names: &[&str], despite: bool) -> Option<bool> {
        let process = (
            PathBuf::from(r"C:\nowhere-latch-test\game.exe"),
            modules(names),
        );
        admit(executable, || Ok(process), despite)
            .ok()
            .map(|admitted| admitted.accepted.is_some())
    }

    fn config(global: bool, game: bool) -> EngineConfig {
        EngineConfig {
            allow_hook_with_anti_cheat: global,
            game_profiles: vec![GameProfile {
                exe: "MyGame.exe".into(),
                hook_despite_anti_cheat: game,
                ..Default::default()
            }],
            ..Default::default()
        }
    }

    #[test]
    fn anti_cheat_is_accepted_only_with_both_switches_and_for_that_game() {
        const MODULE: &[&str] = &["d3d11.dll", "easyanticheat_x64.dll"];
        for (global, game) in [(false, false), (true, false), (false, true), (true, true)] {
            let both = global && game;
            let config = config(global, game);
            let check = |executable: &str, names: &[&str]| {
                let despite = config.hooks_despite_anti_cheat(executable);
                admitted(executable, names, despite)
            };
            assert_eq!(check("mygame", MODULE), both.then_some(true));
            // Without anti-cheat the switches change nothing.
            assert_eq!(check("mygame", &["d3d11.dll"]), Some(false));
            // Another game, also the same one under another name.
            assert_eq!(check("renamed", MODULE), None);
            assert_eq!(check("cs2", &["d3d11.dll"]), None);
        }
    }

    #[test]
    fn accepting_the_risk_covers_every_kind_of_evidence() {
        let folder = std::env::temp_dir().join(format!("latch-hook-policy-{}", std::process::id()));
        std::fs::create_dir_all(folder.join("EasyAntiCheat")).unwrap();
        let by_file = |despite| {
            let process = (folder.join("game.exe"), modules(&["d3d11.dll"]));
            admit("filegame", || Ok(process), despite)
        };
        let (refused, accepted) = (by_file(false), by_file(true));
        std::fs::remove_dir_all(&folder).unwrap();
        assert!(
            refused
                .unwrap_err()
                .contains("anti-cheat (file EasyAntiCheat)")
        );
        assert!(matches!(
            accepted.unwrap().accepted,
            Some(AntiCheat::File(_))
        ));
        assert_eq!(admitted("cs2", &["d3d11.dll"], false), None);
        assert_eq!(admitted("cs2", &["d3d11.dll"], true), Some(true));
        // Remembered whether or not the risk was accepted.
        let seen = protected_programs();
        assert!(seen.iter().any(|program| program.exe == "filegame"));
    }

    #[test]
    fn a_process_windows_keeps_closed_is_named_as_such() {
        // The System process: closed to everyone, administrators included.
        let refused = admit("game", || inspect(4), false).unwrap_err();
        assert!(refused.contains(NO_ACCESS), "{refused}");
    }

    #[test]
    fn accepting_the_risk_lifts_no_other_refusal() {
        assert_eq!(admitted("chrome", &["d3d11.dll"], true), None);
        assert_eq!(admitted("chrome", &["easyanticheat_x64.dll"], true), None);
        let closed = admit("game", || Err("access denied".into()), true);
        assert!(closed.unwrap_err().contains("cannot be inspected"));

        let decision = |names: &[&str], layer: bool| {
            let admitted = Admitted {
                modules: modules(names),
                accepted: Some(AntiCheat::KnownGame),
            };
            settle(admitted, "game", layer, false)
        };
        assert_eq!(
            decision(&["d3d11.dll"], true),
            Ok(Decision {
                backend: GameBackend::Hook,
                accepted: Some(AntiCheat::KnownGame),
            })
        );
        for layer in [true, false] {
            assert!(decision(&["vulkan-1.dll"], layer).is_err());
            assert!(decision(&["vulkan-1.dll", "latch_vk_layer.dll"], layer).is_err());
            assert!(decision(&["kernel32.dll"], layer).is_err());
        }
    }

    #[test]
    fn protected_programs_are_listed_once_newest_first() {
        let mut programs = Vec::new();
        for index in 0..30 {
            put_first(
                &mut programs,
                &format!("game{index}"),
                &AntiCheat::KnownGame,
            );
        }
        assert_eq!(programs.len(), PROTECTED_LIMIT);
        let module = AntiCheat::Module("beclient_x64.dll".into());
        put_first(&mut programs, "GAME20", &module);
        assert_eq!(programs.len(), PROTECTED_LIMIT);
        assert_eq!(programs[0].exe, "GAME20");
        assert_eq!(programs[0].evidence, "module beclient_x64.dll");
        assert_eq!(programs[1].exe, "game29");
    }
}
