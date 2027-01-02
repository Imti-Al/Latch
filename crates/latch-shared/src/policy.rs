//! Process-capture exclusions shared by the injection policy and the Vulkan layer.

use std::fmt;
use std::path::{Path, PathBuf};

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

/// Protected games by executable stem: only those whose protection leaves no file or module that
/// `ANTI_CHEAT_FILES` and `ANTI_CHEAT_MODULES` recognise. Process names cross-checked with Steam's
/// launch data and Discord's list of detectable games.
// shortcut: a fixed list; a protected game without other evidence must be added here.
const PROTECTED_GAMES: &[&str] = &[
    // Riot Vanguard
    "valorant-win64-shipping",
    "league of legends",
    "tftclient-win64-shipping",
    "lion-win64-shipping",
    // Valve Anti-Cheat and Valve's own protection
    "cs2",
    "csgo",
    "cstrike",
    "cstrike_win64",
    "deadlock",
    "project8",
    "dod",
    "dod_win64",
    "dota2",
    "gmod",
    "hl2mp",
    "hl2mp_win64",
    "left4dead",
    "left4dead2",
    "tf",
    "tf_win64",
    // shortcut: also the single-player games and mods on these engines, which then use WGC; tell
    // them apart by the `-game` argument if that matters.
    "hl",
    "hl2",
    // Denuvo Anti-Cheat
    "discovery",
    "pioneergame",
    // HoYoverse
    "genshinimpact",
    "starrail",
    "zenlesszonezero",
    // In-house or other
    "cod",
    "fortniteclient-win64-shipping",
    "marvel-win64-shipping",
    "overwatch",
    "robloxplayerbeta",
];

/// Endings of executable stems: BattlEye and Easy Anti-Cheat launchers or builds, and the
/// per-title Call of Duty executables (`cod24-cod`, `sp24-cod`).
const PROTECTED_SUFFIXES: &[&str] = &["_be", "_eac", "_eac_eos", "-cod"];

/// Beginnings of the names of files and folders that anti-cheats ship inside the game's folder,
/// lower-case. Mostly from SteamDB's FileDetectionRuleSets (MIT, (c) 2021 SteamDB).
const ANTI_CHEAT_FILES: &[&str] = &[
    // Easy Anti-Cheat
    "easyanticheat",
    "start_protected_game.exe",
    "eac_server64.dll",
    // BattlEye
    "battleye",
    "beservice",
    // EA Javelin
    "eaanticheat",
    // Anti-Cheat Expert
    "anticheatexpert",
    "aceantibotclient",
    // Nexon Game Security
    "blackcipher",
    "blackcall",
    "blackcat64.sys",
    // PunkBuster
    "punkbuster",
    "pbsvc",
    "pbsv.dll",
    "pnkbstr",
    // Others
    "anybrainsdk.dll",
    "equ8",
    "fredaikisanticheat",
    "gameguard",
    "hshield",
    "neacsafe64",
    "nep2.dll",
    "randgrid.sys",
    "tp3helper.exe",
    "xigncode",
];

/// Extension of XIGNCODE3's files and modules.
const XIGNCODE_EXTENSION: &str = ".xem";

/// Evidence kept one folder deeper than the folders `game_folders` lists.
const NESTED_ANTI_CHEAT_FILES: &[&str] = &[
    r"__Installer\EAAntiCheat",
    r"Elytra\Elytra-Setup.exe",
    r"pb\pbcl.dll",
    r"pb\pbsv.dll",
];

/// Beginnings of anti-cheat client modules loaded into protected game processes.
const ANTI_CHEAT_MODULES: &[&str] = &[
    "easyanticheat",
    "eac_",
    "beclient",
    "eaanticheat",
    "ace-",
    "anybrainsdk.dll",
    "blackcall",
    "blackcipher",
    "equ8",
    "nep2.dll",
    "npgg",
    "pbcl.dll",
    "pbsv.dll",
    "xigncode",
];

/// Folders that hold many games or programs: one game's anti-cheat says nothing about another's.
const LIBRARY_FOLDERS: &[&str] = &[
    "program files",
    "program files (x86)",
    "programdata",
    "windowsapps",
    "modifiablewindowsapps",
    "steamapps",
    "steamlibrary",
    "epic games",
    "xboxgames",
    "gog games",
    "ea games",
    "origin games",
    "riot games",
    "amazon games",
    "ubisoft game launcher",
    "games",
    "users",
    "appdata",
    "local",
    "locallow",
    "roaming",
    "programs",
    "desktop",
    "documents",
    "downloads",
];

/// The executable's folder and up to five parents: `<Root>\Game\<Project>\Binaries\Win64`, plus one.
const GAME_FOLDER_DEPTH: usize = 6;

/// Why a process counts as protected by anti-cheat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AntiCheat {
    KnownGame,
    /// A module loaded in the process.
    Module(String),
    /// A file or folder of the game.
    File(PathBuf),
}

/// For the log and the UIs: files by name only, their folders can name the user.
impl fmt::Display for AntiCheat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::KnownGame => f.write_str("known game"),
            Self::Module(name) => write!(f, "module {name}"),
            Self::File(path) => {
                let name = path.file_name().unwrap_or_default();
                write!(f, "file {}", name.to_string_lossy())
            }
        }
    }
}

pub fn excluded(executable: &str) -> bool {
    EXCLUDED
        .iter()
        .any(|name| name.eq_ignore_ascii_case(executable))
}

/// Anti-cheat evidence: a known protected game, an anti-cheat module in the process, or an
/// anti-cheat file in the game's folders. Module names are lower-case. Lists a few folders, and
/// only when the names prove nothing: not for per-frame use.
pub fn anti_cheat(executable: &str, path: &Path, modules: &[String]) -> Option<AntiCheat> {
    let lower = executable.to_ascii_lowercase();
    if PROTECTED_GAMES.contains(&lower.as_str())
        || PROTECTED_SUFFIXES
            .iter()
            .any(|suffix| lower.ends_with(suffix))
    {
        return Some(AntiCheat::KnownGame);
    }
    if let Some(module) = modules
        .iter()
        .find(|module| matches_any(module, ANTI_CHEAT_MODULES))
    {
        return Some(AntiCheat::Module(module.clone()));
    }
    game_folders(path)
        .find_map(anti_cheat_file)
        .map(AntiCheat::File)
}

fn matches_any(name: &str, beginnings: &[&str]) -> bool {
    name.ends_with(XIGNCODE_EXTENSION) || beginnings.iter().any(|start| name.starts_with(start))
}

/// The executable's own folder, then its parents below the library folder or drive root.
fn game_folders(path: &Path) -> impl Iterator<Item = &Path> {
    path.ancestors()
        .skip(1)
        .take(GAME_FOLDER_DEPTH)
        .enumerate()
        .take_while(|(index, folder)| *index == 0 || !holds_many_games(folder))
        .map(|(_, folder)| folder)
}

fn holds_many_games(folder: &Path) -> bool {
    let name = |folder: &Path| {
        folder
            .file_name()
            .map(|name| name.to_string_lossy().to_ascii_lowercase())
    };
    let Some(folder_name) = name(folder) else {
        return true;
    };
    LIBRARY_FOLDERS.contains(&folder_name.as_str())
        || folder_name == "common" && folder.parent().and_then(name).as_deref() == Some("steamapps")
}

// shortcut: a folder that cannot be listed gives no evidence; the names, the modules and the
// other folders still count.
fn anti_cheat_file(folder: &Path) -> Option<PathBuf> {
    std::fs::read_dir(folder)
        .into_iter()
        .flatten()
        .flatten()
        .find(|entry| {
            let name = entry.file_name().to_string_lossy().to_ascii_lowercase();
            matches_any(&name, ANTI_CHEAT_FILES)
        })
        .map(|entry| entry.path())
        .or_else(|| {
            NESTED_ANTI_CHEAT_FILES
                .iter()
                .map(|nested| folder.join(nested))
                .find(|path| path.exists())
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

    /// A private folder tree, removed when dropped.
    struct Tree(PathBuf);

    impl Tree {
        fn new(name: &str, files: &[&str]) -> Self {
            let root =
                std::env::temp_dir().join(format!("latch-policy-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            for file in files {
                let file = root.join(file);
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                std::fs::write(file, []).unwrap();
            }
            Self(root)
        }

        fn check(&self, executable: &str) -> Option<AntiCheat> {
            anti_cheat("game", &self.0.join(executable), &[])
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const NOWHERE: &str = r"C:\nowhere-latch-test\game.exe";

    #[test]
    fn anti_cheat_known_games() {
        let known = |name| anti_cheat(name, Path::new(NOWHERE), &[]);
        for name in [
            "cs2",
            "TF_win64",
            "RobloxPlayerBeta",
            "game_BE",
            "game_EAC",
            "FortniteClient-Win64-Shipping_EAC_EOS",
            "cod24-cod",
        ] {
            assert_eq!(known(name), Some(AntiCheat::KnownGame), "{name}");
        }
        for name in ["valheim", "portal2", "codename", "discovery tour", "hlvr"] {
            assert_eq!(known(name), None, "{name}");
        }
    }

    #[test]
    fn anti_cheat_modules() {
        let loaded = |name: &str| anti_cheat("game", Path::new(NOWHERE), &[name.to_string()]);
        for name in [
            "easyanticheat_x64.dll",
            "beclient_x64.dll",
            "ace-drv64.dll",
            "npggnt.des",
            "x3.xem",
            "pbcl.dll",
        ] {
            assert_eq!(loaded(name), Some(AntiCheat::Module(name.into())), "{name}");
        }
        for name in ["d3d11.dll", "eossdk-win64-shipping.dll", "steam_api64.dll"] {
            assert_eq!(loaded(name), None, "{name}");
        }
    }

    #[test]
    fn evidence_names_no_folders() {
        let file = AntiCheat::File(r"C:\Games\Game\EasyAntiCheat".into());
        assert_eq!(file.to_string(), "file EasyAntiCheat");
        let module = AntiCheat::Module("beclient_x64.dll".into());
        assert_eq!(module.to_string(), "module beclient_x64.dll");
        assert_eq!(AntiCheat::KnownGame.to_string(), "known game");
    }

    #[test]
    fn anti_cheat_files_of_each_family() {
        for (index, file) in [
            r"EasyAntiCheat\EasyAntiCheat_EOS_Setup.exe",
            "start_protected_game.exe",
            r"BattlEye\BEService_x64.exe",
            "EAAntiCheat.GameServiceLauncher.exe",
            r"__Installer\EAAntiCheat\EAAntiCheat.Installer.exe",
            r"Elytra\Elytra-Setup.exe",
            r"AntiCheatExpert\InGame\x64\ACE-DRV64.dll",
            r"AceAntibotClient\InGame\x64\ACE-ATS64.dll",
            r"BlackCipher\BlackCall64.aes",
            "pbsvc.exe",
            r"pb\pbsv.dll",
            "anybrainSDK.dll",
            "equ8_conf.json",
            r"FredaikisAntiCheat\cfg.json",
            "GameGuard.des",
            r"HShield\HSInst.dll",
            "NeacSafe64.sys",
            "NEP2.dll",
            "Randgrid.sys",
            "TP3Helper.exe",
            "x3.xem",
        ]
        .into_iter()
        .enumerate()
        {
            let tree = Tree::new(&format!("family-{index}"), &[file]);
            assert!(
                matches!(tree.check("game.exe"), Some(AntiCheat::File(_))),
                "{file}"
            );
        }
    }

    #[test]
    fn anti_cheat_files_in_the_root_of_an_unreal_game() {
        let tree = Tree::new(
            "unreal",
            &[
                r"steamapps\common\Shooter\EasyAntiCheat\Settings.json",
                r"steamapps\common\Shooter\Game\Project\Binaries\Win64\game.exe",
                r"steamapps\common\Neighbour\Project\Binaries\Win64\game.exe",
            ],
        );
        let common = tree.0.join(r"steamapps\common");
        assert_eq!(
            tree.check(r"steamapps\common\Shooter\Game\Project\Binaries\Win64\game.exe"),
            Some(AntiCheat::File(common.join(r"Shooter\EasyAntiCheat")))
        );
        assert_eq!(
            tree.check(r"steamapps\common\Neighbour\Project\Binaries\Win64\game.exe"),
            None
        );
        // A folder that does not exist does not end the search in its parents.
        assert!(
            tree.check(r"steamapps\common\Shooter\Missing\Win64\game.exe")
                .is_some()
        );
    }

    #[test]
    fn anti_cheat_search_stops_at_the_library() {
        let tree = Tree::new(
            "library",
            &[
                r"steamapps\common\BattlEye\BEService.exe",
                r"steamapps\common\Clean\bin\game.exe",
                r"Epic Games\EasyAntiCheat\Setup.exe",
                r"Epic Games\Clean\game.exe",
                r"Protected\common\game.exe",
                r"Protected\BattlEye\BEService.exe",
            ],
        );
        assert_eq!(tree.check(r"steamapps\common\Clean\bin\game.exe"), None);
        assert_eq!(tree.check(r"Epic Games\Clean\game.exe"), None);
        assert!(tree.check(r"Protected\common\game.exe").is_some());

        let folders = |path| game_folders(Path::new(path)).count();
        assert_eq!(folders(r"D:\Clean\game.exe"), 1);
        assert_eq!(folders(r"C:\Program Files\Clean\bin\game.exe"), 2);
        assert_eq!(folders(r"D:\a\b\c\d\e\f\g\h\game.exe"), GAME_FOLDER_DEPTH);
    }

    #[test]
    fn anti_cheat_ignores_an_ordinary_unity_game() {
        let tree = Tree::new(
            "clean",
            &[
                r"steamapps\common\Clean\game.exe",
                r"steamapps\common\Clean\UnityPlayer.dll",
                r"steamapps\common\Clean\D3D12\D3D12Core.dll",
                r"steamapps\common\Clean\Clean_Data\StreamingAssets\Bundles\eac409ee",
                r"steamapps\common\Clean\MonoBleedingEdge\EmbedRuntime\mono-2.0-bdwgc.dll",
            ],
        );
        assert_eq!(tree.check(r"steamapps\common\Clean\game.exe"), None);
    }
}
