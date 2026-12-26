//! Process-capture exclusions shared by the injection policy and the Vulkan layer.

use std::path::Path;

/// Applications that are never games, by executable stem (case-insensitive). Based on OBS's
/// `blacklisted_exes`, extended with browsers, Electron apps, players and recorders.
// shortcut: a fixed list; per-game profiles in the full app add user overrides.
const EXCLUDED: &[&str] = &[
    // OBS's list
    "explorer",
    "steam",
    "battle.net",
    "galaxyclient",
    "skype",
    "uplay",
    "origin",
    "devenv",
    "taskmgr",
    "chrome",
    "discord",
    "firefox",
    "systemsettings",
    "applicationframehost",
    "cmd",
    "shellexperiencehost",
    "winstore.app",
    "searchui",
    "lockapp",
    "windowsinternal.composableshell.experiences.textinput.inputapp",
    // Latch additions
    "steamwebhelper",
    "epicgameslauncher",
    "eadesktop",
    "ubisoftconnect",
    "upc",
    "msedge",
    "opera",
    "brave",
    "vivaldi",
    "librewolf",
    "waterfox",
    "floorp",
    "chromium",
    "slack",
    "teams",
    "ms-teams",
    "spotify",
    "code",
    "whatsapp",
    "obsidian",
    "notion",
    "figma",
    "windowsterminal",
    "powershell",
    "pwsh",
    "conhost",
    "searchhost",
    "startmenuexperiencehost",
    "textinputhost",
    "vlc",
    "mpc-hc64",
    "mpc-be64",
    "potplayermini64",
    "obs64",
    "nvidia overlay",
    "nvidia share",
];

/// Games whose anti-cheat forbids or punishes third-party DLLs and that ship no detectable
/// anti-cheat folder (kernel or in-house protection).
const PROTECTED_GAMES: &[&str] = &[
    "valorant-win64-shipping",
    "league of legends",
    "cs2",
    "csgo",
    "cod",
    "overwatch",
    "fortniteclient-win64-shipping",
];

/// Anti-cheat folders and files shipped next to protected games (Easy Anti-Cheat, BattlEye).
const ANTI_CHEAT_FILES: &[&str] = &[
    "easyanticheat",
    "battleye",
    "start_protected_game.exe",
    "easyanticheat_eos_setup.exe",
];

/// Anti-cheat client modules loaded into protected game processes.
const ANTI_CHEAT_MODULES: &[&str] = &["easyanticheat", "beclient", "eac_", "xigncode", "npgg"];

pub fn excluded(executable: &str) -> bool {
    EXCLUDED
        .iter()
        .any(|name| name.eq_ignore_ascii_case(executable))
}

/// Anti-cheat evidence: a known protected game, an anti-cheat folder or file beside the
/// executable, or an anti-cheat module in the process. Module names are lower-case.
pub fn anti_cheat(executable: &str, path: &Path, modules: &[String]) -> Option<String> {
    let lower = executable.to_ascii_lowercase();
    if PROTECTED_GAMES.contains(&lower.as_str())
        || lower.ends_with("_be")
        || lower.ends_with("_eac")
    {
        return Some(format!("known protected game {executable}"));
    }
    if let Some(module) = modules
        .iter()
        .find(|module| ANTI_CHEAT_MODULES.iter().any(|ac| module.starts_with(ac)))
    {
        return Some(format!("module {module}"));
    }
    let directory = path.parent()?;
    std::fs::read_dir(directory)
        .ok()?
        .flatten()
        .find_map(|entry| {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            ANTI_CHEAT_FILES
                .contains(&name.as_str())
                .then(|| format!("{name} beside the game"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exclusions_are_case_insensitive() {
        assert!(excluded("Chrome"));
        assert!(excluded("discord"));
        assert!(excluded("librewolf"));
        assert!(!excluded("valheim"));
    }

    #[test]
    fn anti_cheat_evidence() {
        let modules = |names: &[&str]| {
            names
                .iter()
                .map(|name| name.to_string())
                .collect::<Vec<_>>()
        };
        let none = Path::new(r"C:\nowhere-latch-test\game.exe");
        assert!(anti_cheat("valheim", none, &modules(&["d3d11.dll"])).is_none());
        assert!(anti_cheat("cs2", none, &[]).is_some());
        assert!(anti_cheat("game_BE", none, &[]).is_some());
        assert!(anti_cheat("game", none, &modules(&["easyanticheat_x64.dll"])).is_some());
        assert!(anti_cheat("game", none, &modules(&["beclient_x64.dll"])).is_some());
        let directory = std::env::temp_dir().join("latch-ac-test");
        std::fs::create_dir_all(directory.join("EasyAntiCheat")).unwrap();
        assert!(anti_cheat("game", &directory.join("game.exe"), &[]).is_some());
        std::fs::remove_dir_all(&directory).unwrap();
    }
}
