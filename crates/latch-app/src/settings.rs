//! The settings pages: shows the engine's settings, stores every change at once and finds settings by
//! their words. Only the engine writes them; what is shown here is a copy.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use latch_shared::{
    AntiCheat, Appearance, AudioDeviceInfo, AudioTracks, CaptureSources, CaptureTarget,
    ControlCommand, ControlRequest, DeviceView, EngineConfig, EngineStatus, ExportAudio, FpsAccess,
    GameProfile, Hotkeys, InterfaceSize, MIN_STORAGE_LIMIT_GB, MeterFeed, MeterLevel,
    MonitorConfig, MonitorInfo, MonitorSetting, MonitorViewFollower, NotificationGroup,
    NotificationPosition, ProfileField, ProtectedProgram, SecondSource, SidebarMonitor,
    SidebarMonitorView, SidebarSide, VIDEO_CODECS, VideoCodec, captured_hotkey, clears_hotkey,
    device_view, edit_config, fetch_audio_devices, fetch_config, format_warning, length_label,
    mebibytes, memory_label, microphone_mode, parse_held_key, profile_choice, profile_summary,
    program_key, request, second_source_view, set_microphone_mode, set_mixed_tracks,
    set_profile_choice, sidebar_monitor_view, source_level, target_view,
};
use slint::{ComponentHandle, Global, Model, ModelRc, SharedString, Timer, TimerMode, Weak};

use crate::{
    App, FoundSetting, GameDefaults, GameRow, GameSettings, HookSetting, NumberSetting, Settings,
    Theme, app_window, editor, gallery, library, model, plain, refill, send, share_page,
    start_engine, update_page,
};

/// `App.page` of the pages named here.
const CAPTURE_PAGE: i32 = 1;
const AUDIO_PAGE: i32 = 2;
const SHORTCUTS_PAGE: i32 = 3;
const GENERAL_PAGE: i32 = 4;
const GAMES_PAGE: i32 = 5;
const APPEARANCE_PAGE: i32 = 7;
const STORAGE_PAGE: i32 = 8;
const NOTIFICATIONS_PAGE: i32 = 9;
const MONITOR_PAGE: i32 = 11;

/// The fields that are typed in, in the order of `Settings.numbers`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Bitrate,
    Length,
    Memory,
    Limit,
    GameBitrate,
    GameLength,
    GameMemory,
    /// The only text.
    Ignored,
}

const NUMBERS: [Field; 7] = [
    Field::Bitrate,
    Field::Length,
    Field::Memory,
    Field::Limit,
    Field::GameBitrate,
    Field::GameLength,
    Field::GameMemory,
];

const LENGTHS: &[(u32, &str)] = &[(30, "30 s"), (60, "60 s"), (120, "2 min"), (300, "5 min")];
const MEMORIES: &[(u32, &str)] = &[(512, "512 MB"), (1024, "1 GB"), (2048, "2 GB")];

impl Field {
    fn at(index: i32) -> Self {
        let field = usize::try_from(index).ok().and_then(|at| NUMBERS.get(at));
        field.copied().unwrap_or(Self::Ignored)
    }

    fn of_game(self) -> bool {
        matches!(
            self,
            Self::GameBitrate | Self::GameLength | Self::GameMemory
        )
    }

    fn choices(self) -> &'static [(u32, &'static str)] {
        match self {
            Self::Bitrate => &[(20, "20"), (30, "30"), (50, "50")],
            Self::GameBitrate => &[(20, "20"), (30, "30"), (50, "50")],
            Self::Length | Self::GameLength => LENGTHS,
            Self::Memory | Self::GameMemory => MEMORIES,
            Self::Limit => &[
                (0, "No limit"),
                (50, "50 GB"),
                (100, "100 GB"),
                (250, "250 GB"),
            ],
            Self::Ignored => &[],
        }
    }

    fn parse(self, text: &str) -> Result<u32, String> {
        const MOST: u32 = 1_000_000;
        let (least, most, range) = match self {
            Self::Bitrate | Self::GameBitrate => (1, 200, "1 to 200"),
            Self::Length | Self::GameLength => (1, MOST, "1 or more"),
            Self::Memory | Self::GameMemory => (16, MOST, "16 or more"),
            Self::Limit => (MIN_STORAGE_LIMIT_GB, MOST, "5 or more, or 0 for no limit"),
            Self::Ignored => (0, 0, ""),
        };
        let number = text.trim().parse::<u32>().ok();
        number
            .filter(|n| (least..=most).contains(n) || (self == Self::Limit && *n == 0))
            .ok_or_else(|| format!("Enter a whole number: {range}."))
    }

    /// The number in the general settings, also for the field of a game.
    fn general(self, config: &EngineConfig) -> u32 {
        match self {
            Self::Bitrate | Self::GameBitrate => config.bitrate_mbps,
            Self::Length | Self::GameLength => config.replay.duration_seconds,
            Self::Memory | Self::GameMemory => mebibytes(config.replay.memory_bytes),
            Self::Limit => config.storage_limit_gb,
            Self::Ignored => 0,
        }
    }

    /// The number of a game; `None` follows the general one.
    fn own(self, profile: &GameProfile) -> Option<u32> {
        match self {
            Self::GameBitrate => profile.bitrate_mbps,
            Self::GameLength => profile.replay_seconds,
            Self::GameMemory => profile.replay_memory_bytes.map(mebibytes),
            _ => None,
        }
    }

    /// `game` is the `program_key` of the game whose settings are open.
    fn set(
        self,
        config: &mut EngineConfig,
        game: Option<&str>,
        value: Option<u32>,
    ) -> Result<(), String> {
        let bytes = |mebibytes: u32| u64::from(mebibytes) << 20;
        if self.of_game() {
            let profile = profile_mut(config, game)?;
            match self {
                Self::GameBitrate => profile.bitrate_mbps = value,
                Self::GameLength => profile.replay_seconds = value,
                _ => profile.replay_memory_bytes = value.map(bytes),
            }
            return Ok(());
        }
        let value = value.ok_or("a number is missing")?;
        match self {
            Self::Bitrate => config.bitrate_mbps = value,
            Self::Length => config.replay.duration_seconds = value,
            Self::Memory => config.replay.memory_bytes = bytes(value),
            Self::Limit => config.storage_limit_gb = value,
            _ => return Err("not a number".into()),
        }
        Ok(())
    }
}

fn profile_mut<'a>(
    config: &'a mut EngineConfig,
    game: Option<&str>,
) -> Result<&'a mut GameProfile, String> {
    let mut profiles = config.game_profiles.iter_mut();
    profiles
        .find(|profile| Some(program_key(&profile.exe).as_str()) == game)
        .ok_or_else(|| "this game's settings were removed".into())
}

type Edit = Arc<dyn Fn(&mut EngineConfig) -> Result<(), String> + Send + Sync>;

enum Job {
    /// With the slider it comes from, if any.
    Change(Edit, Option<MonitorSetting>),
    Refresh,
}

/// What the open question is about. Leaving the page or the game closes it.
enum Question {
    /// The page that is open.
    Reset,
    CtrlAltKeys,
    Update,
    /// The game hook in games with anti-cheat.
    AllowHook,
    /// The same in this game (`program_key`).
    HookGame(String),
}

/// Of the files in the library, in bytes.
#[derive(Clone, Copy, Default)]
struct Usage {
    files: usize,
    all: u64,
    limited: u64,
}

#[derive(Default)]
struct State {
    /// The engine's settings with the changes that are still on their way to it.
    config: Option<EngineConfig>,
    /// As the engine has told them last.
    confirmed: Option<EngineConfig>,
    /// Done one after the other, so that no change is lost or shown too early.
    jobs: VecDeque<Job>,
    busy: bool,
    /// The change that is being stored.
    storing: Option<JoinHandle<()>>,
    /// Something was stored that the library may depend on.
    library_stale: bool,
    /// Typed, valid and not stored yet.
    draft: Option<(Field, String)>,
    /// `program_key` of the game whose settings are open.
    game: Option<String>,
    asked: Option<Question>,
    sources: CaptureSources,
    /// The settings behind the entries of "Monitor of the sidebar" as they are shown.
    sidebar_monitors: Vec<SidebarMonitor>,
    /// The same for "Second source".
    second_sources: Vec<SecondSource>,
    /// The format of the running capture and whether it is in HDR, as the engine has told last.
    running_format: Option<(VideoCodec, bool)>,
    /// Programs with anti-cheat, as the engine has told last.
    protected: Vec<ProtectedProgram>,
    view: MonitorViewFollower,
    devices: Vec<AudioDeviceInfo>,
    usage: Usage,
    meters: MeterFeed,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
    static TYPING: Timer = Timer::default();
}

impl State {
    /// Back to what the engine has, with the changes that are still waiting.
    fn restore(&mut self) {
        let mut config = self.confirmed.clone();
        if let Some(config) = &mut config {
            for job in &self.jobs {
                if let Job::Change(edit, _) = job {
                    let _ = edit(config);
                }
            }
        }
        self.config = config;
    }

    /// Takes over the monitor's view from the status, unless an answer is still to come: it is done again then.
    fn follow_view(&mut self) -> bool {
        if self.busy || !self.jobs.is_empty() {
            return false;
        }
        let Some(config) = &mut self.config else {
            return false;
        };
        let changed = self.view.follow(config);
        if changed && let Some(confirmed) = &mut self.confirmed {
            confirmed.monitor.view = config.monitor.view;
        }
        changed
    }

    fn changing(&self) -> bool {
        self.storing.is_some() || self.jobs.iter().any(|job| matches!(job, Job::Change(..)))
    }
}

fn show_format(page: &Settings) {
    let formats = STATE.with_borrow(|state| {
        let config = state.config.as_ref()?;
        let chosen = (config.video_codec, config.hdr_recording);
        Some((chosen, state.running_format))
    });
    let Some(((chosen, hdr), running)) = formats else {
        return;
    };
    let index = VIDEO_CODECS.iter().position(|codec| *codec == chosen);
    page.set_video_format(index.unwrap_or(0) as i32);
    page.set_format_warning(format_warning(chosen, hdr, running).into());
}

/// Order of the choices on the Audio page.
pub const EXPORT_AUDIO: [ExportAudio; 3] =
    [ExportAudio::Ask, ExportAudio::Merge, ExportAudio::Separate];

pub fn export_choice(setting: ExportAudio) -> i32 {
    let index = EXPORT_AUDIO.iter().position(|choice| *choice == setting);
    index.unwrap_or(0) as i32
}

const THEMES: [latch_shared::Theme; 2] = [latch_shared::Theme::BlueGrey, latch_shared::Theme::Oled];
const SIZES: [InterfaceSize; 3] = [
    InterfaceSize::Compact,
    InterfaceSize::Normal,
    InterfaceSize::Roomy,
];

fn strings<T: AsRef<str>>(items: &[T]) -> Vec<SharedString> {
    items.iter().map(|item| item.as_ref().into()).collect()
}

fn on_off(on: bool) -> &'static str {
    if on { "On" } else { "Off" }
}

fn megabytes_label(megabytes: f64) -> String {
    if megabytes < 1000.0 {
        return format!("{megabytes:.0} MB");
    }
    let text = format!("{:.1}", megabytes / 1000.0);
    format!("{} GB", text.trim_end_matches(".0"))
}

/// The memory the replay needs, and what the limit means for its length.
fn memory_need(config: &EngineConfig) -> (String, String) {
    let bits = f64::from(config.bitrate_mbps) * 1e6;
    let bytes = f64::from(config.replay.duration_seconds) * bits / 8.0;
    let limit = config.replay.memory_bytes;
    let warning = if bytes > limit as f64 {
        let kept = (limit as f64 * 8.0 / bits) as u32;
        format!(
            "Over the {} limit: only about {} is kept.",
            memory_label(mebibytes(limit)),
            length_label(kept)
        )
    } else {
        String::new()
    };
    (format!("about {}", megabytes_label(bytes / 1e6)), warning)
}

fn game_name(profile: &GameProfile) -> &str {
    let exe = profile.exe.trim();
    exe.strip_suffix(".exe").unwrap_or(exe)
}

fn game_row(profile: &GameProfile, hook_allowed: bool) -> GameRow {
    let exe = profile.exe.trim();
    let hooked = uses_hook(profile, hook_allowed);
    // The warning says it already, and without the permission it does nothing.
    let others = GameProfile {
        hook_despite_anti_cheat: false,
        ..profile.clone()
    };
    let bare = GameProfile {
        exe: profile.exe.clone(),
        ..Default::default()
    };
    GameRow {
        name: game_name(profile).into(),
        exe: exe.into(),
        detail: if hooked && others == bare {
            exe.into()
        } else {
            format!("{exe} · {}", profile_summary(&others)).into()
        },
        warning: if hooked {
            "Hook used despite anti-cheat".into()
        } else {
            "".into()
        },
    }
}

/// Whether the hook is loaded into this game although it has anti-cheat. `allowed`: the general setting.
fn uses_hook(profile: &GameProfile, allowed: bool) -> bool {
    allowed && profile.hook_despite_anti_cheat && profile.capture.is_none()
}

/// Sets the general permission. It never enables a game, and without it none stays enabled.
fn allow_hook(config: &mut EngineConfig, allowed: bool) {
    if config.allow_hook_with_anti_cheat == allowed && allowed {
        return;
    }
    config.allow_hook_with_anti_cheat = allowed;
    for profile in &mut config.game_profiles {
        profile.hook_despite_anti_cheat = false;
    }
}

/// `evidence` is an `AntiCheat` in words.
fn evidence_text(evidence: &str) -> String {
    if evidence == AntiCheat::KnownGame.to_string() {
        "This game is known to have anti-cheat.".into()
    } else if let Some(file) = evidence.strip_prefix("file ") {
        format!("Anti-cheat found in the game's folder: {file}.")
    } else if let Some(module) = evidence.strip_prefix("module ") {
        format!("Anti-cheat found in the running game: {module}.")
    } else {
        format!("Anti-cheat found: {evidence}.")
    }
}

/// The switch of a game for the hook despite anti-cheat, once that is allowed in general.
fn hook_setting(
    profile: &GameProfile,
    protected: &[ProtectedProgram],
    allowed: bool,
) -> HookSetting {
    let on = profile.hook_despite_anti_cheat;
    let used = uses_hook(profile, allowed);
    let key = program_key(&profile.exe);
    let found = protected.iter().find(|p| program_key(&p.exe) == key);
    HookSetting {
        on,
        possible: on || found.is_some(),
        used,
        explanation: match found {
            Some(program) => evidence_text(&program.evidence).into(),
            None => "No anti-cheat was found in this game so far. Latch looks for it when it captures the game.".into(),
        },
        warning: match (on, used) {
            (_, true) => "Your account can be banned. Turning this off goes on with Windows capture at once: a recording is saved first, the replay starts anew. The hook stays in the game, idle, until the game ends.".into(),
            (true, false) => "Not used with the capture method chosen above.".into(),
            _ => "".into(),
        },
    }
}

fn hook_games(profiles: &[GameProfile]) -> String {
    let games = profiles.iter().filter(|p| p.hook_despite_anti_cheat);
    let games: Vec<&str> = games.map(game_name).collect();
    if games.is_empty() {
        "No game uses it yet. Turn it on in Games, in the settings of the game.".into()
    } else {
        let games = games.join(", ");
        format!("On for {games}. Turning this off turns it off there too, at once.")
    }
}

/// The program name to store for what was typed.
fn new_program(typed: &str, known: &[GameProfile]) -> Result<String, String> {
    let typed = typed.trim();
    if program_key(typed).is_empty() || typed.contains(['\\', '/', ':']) {
        return Err("Enter a program name such as valheim.exe.".into());
    }
    let exe = if typed.to_lowercase().ends_with(".exe") {
        typed.to_owned()
    } else {
        format!("{typed}.exe")
    };
    if known
        .iter()
        .any(|p| program_key(&p.exe) == program_key(&exe))
    {
        return Err(format!("{exe} already has its own settings."));
    }
    Ok(exe)
}

/// In the order of `Settings.hotkeys`.
fn hotkey_mut(keys: &mut Hotkeys, index: usize) -> Option<&mut String> {
    [
        &mut keys.save_replay,
        &mut keys.toggle_recording,
        &mut keys.toggle_replay,
        &mut keys.toggle_sidebar,
        &mut keys.screenshot,
        &mut keys.push_to_talk,
        &mut keys.open_popup,
        &mut keys.switch_source,
        &mut keys.toggle_monitor,
    ]
    .into_iter()
    .nth(index)
}

const HOTKEY_NAMES: [&str; 9] = [
    "Save replay",
    "Start or stop recording",
    "Instant replay on or off",
    "Open the sidebar in a game",
    "Screenshot",
    "Push to talk (hold)",
    "Open the tray menu",
    "Switch source",
    "Performance monitor",
];
const PUSH_TO_TALK: i32 = 6;
/// These may have no keys.
const OPEN_POPUP: i32 = 7;
const SWITCH_SOURCE: i32 = 8;
const TOGGLE_MONITOR: i32 = 9;

/// Shortcuts with the same keys. That of the sidebar only counts while the sidebar is on.
fn hotkey_warnings(keys: &[String], sidebar: bool) -> Vec<String> {
    let used = |at: usize| sidebar || HOTKEY_NAMES[at] != "Open the sidebar in a game";
    let parsed: Vec<_> = keys
        .iter()
        .enumerate()
        .map(|(at, key)| parse_held_key(key).ok().filter(|_| used(at)))
        .collect();
    let talk = PUSH_TO_TALK as usize - 1;
    (0..keys.len())
        .map(|at| {
            let same = |other: &usize| *other != at && parsed[at] == parsed[*other];
            match (0..keys.len()).find(same) {
                // This one is only watched, never taken.
                Some(other) if parsed[at].is_some() && (at == talk || other == talk) => {
                    format!("Same keys as {}. Both will react.", HOTKEY_NAMES[other])
                }
                Some(other) if parsed[at].is_some() => format!(
                    "Same keys as {}. Only one of them will work.",
                    HOTKEY_NAMES[other]
                ),
                _ => String::new(),
            }
        })
        .collect()
}

/// What was pressed for the shortcut `field`: the keys, nothing yet, or what is wrong with them.
fn pressed_keys(
    field: i32,
    text: &str,
    [control, alt, shift, meta]: [bool; 4],
) -> Result<Option<String>, &'static str> {
    if text.starts_with("Mouse") {
        return match field {
            PUSH_TO_TALK => Ok(Some(text.into())),
            _ => Err("Only push to talk can be a mouse button."),
        };
    }
    if [OPEN_POPUP, SWITCH_SOURCE, TOGGLE_MONITOR].contains(&field) && clears_hotkey(text) {
        return Ok(Some(String::new()));
    }
    // Ctrl, Alt, Shift and the Windows keys on their own, as Slint reports them.
    let only_held = text.chars().all(|c| ('\u{10}'..='\u{18}').contains(&c));
    match captured_hotkey(text, control, alt, shift, meta, field == PUSH_TO_TALK) {
        Ok(Some(keys)) => Ok(Some(keys)),
        Ok(None) if only_held => Ok(None),
        Ok(None) => Err("Use a letter, a digit or F1 to F24."),
        Err(_) => Err("Add Ctrl, Alt, Shift or Win, or use an F key."),
    }
}

/// The Ctrl+Alt shortcuts, with the push to talk key of `keys` and those for the tray menu and the
/// source switch. The performance monitor gets one too, unless the user has taken its keys away.
fn ctrl_alt_keys(keys: &Hotkeys) -> Hotkeys {
    let preset = Hotkeys::ctrl_alt();
    Hotkeys {
        push_to_talk: keys.push_to_talk.clone(),
        open_popup: keys.open_popup.clone(),
        switch_source: keys.switch_source.clone(),
        toggle_monitor: if keys.toggle_monitor.is_empty() {
            String::new()
        } else {
            preset.toggle_monitor.clone()
        },
        ..preset
    }
}

/// Whether the shortcuts that the Ctrl+Alt preset replaces are neither the defaults nor its own.
fn own_shortcuts(keys: &Hotkeys) -> bool {
    let presets = [Hotkeys::default(), Hotkeys::ctrl_alt()];
    // Settings from before the performance monitor have its default key beside the Ctrl+Alt ones.
    let own_monitor = !keys.toggle_monitor.is_empty()
        && presets
            .iter()
            .all(|preset| preset.toggle_monitor != keys.toggle_monitor);
    let others = presets.map(|preset| Hotkeys {
        push_to_talk: keys.push_to_talk.clone(),
        open_popup: keys.open_popup.clone(),
        switch_source: keys.switch_source.clone(),
        toggle_monitor: keys.toggle_monitor.clone(),
        ..preset
    });
    own_monitor || !others.contains(keys)
}

/// Whether a reset of the shortcuts would lose keys the user has chosen.
fn reset_loses_keys(keys: &Hotkeys) -> bool {
    own_shortcuts(keys)
        || keys.push_to_talk != Hotkeys::default().push_to_talk
        || !keys.open_popup.is_empty()
        || !keys.switch_source.is_empty()
        || keys.toggle_monitor.is_empty()
}

/// Sets everything on a page back to the defaults, on the Games page that of the open `game`.
fn reset_page(config: &mut EngineConfig, page: i32, game: Option<&str>) -> Result<(), String> {
    let default = EngineConfig::default();
    match page {
        CAPTURE_PAGE => {
            config.bitrate_mbps = default.bitrate_mbps;
            config.video_codec = default.video_codec;
            config.hdr_recording = default.hdr_recording;
            config.replay = default.replay;
            config.recording_includes_replay = default.recording_includes_replay;
            config.capture_target = default.capture_target;
            config.source_switch = default.source_switch;
            config.auto_capture = default.auto_capture;
            config.auto_capture_ignore = default.auto_capture_ignore;
            config.vulkan_layer = default.vulkan_layer;
            allow_hook(config, false);
        }
        AUDIO_PAGE => {
            config.audio = default.audio;
            config.export_audio = default.export_audio;
        }
        SHORTCUTS_PAGE => config.hotkeys = default.hotkeys,
        // Start with Windows is not in the config.
        GENERAL_PAGE => {
            config.overlay_sidebar = default.overlay_sidebar;
            config.sidebar_side = default.sidebar_side;
            config.sidebar_monitor = default.sidebar_monitor;
            config.start_engine_with_app = default.start_engine_with_app;
            config.check_for_updates = default.check_for_updates;
        }
        GAMES_PAGE => {
            let profile = profile_mut(config, game)?;
            *profile = GameProfile {
                exe: std::mem::take(&mut profile.exe),
                ..Default::default()
            };
        }
        APPEARANCE_PAGE => config.appearance = default.appearance,
        STORAGE_PAGE => {
            config.output_directory = default.output_directory;
            config.storage_limit_gb = default.storage_limit_gb;
        }
        NOTIFICATIONS_PAGE => {
            config.notifications = default.notifications;
            config.overlay_notifications = default.overlay_notifications;
            config.notification_types = default.notification_types;
            config.notification_position = default.notification_position;
            config.notification_seconds = default.notification_seconds;
        }
        MONITOR_PAGE => {
            config.monitor = default.monitor;
            config.status_indicators = default.status_indicators;
        }
        _ => return Err("this page has no settings".into()),
    }
    Ok(())
}

/// Whether a reset of the page would change something.
fn resettable(config: &EngineConfig, page: i32, game: Option<&str>, autostart: bool) -> bool {
    let mut changed = config.clone();
    let reset = reset_page(&mut changed, page, game).is_ok() && changed != *config;
    reset || (page == GENERAL_PAGE && autostart)
}

struct Entry {
    page: i32,
    card: &'static str,
    /// `Row.key` in settings.slint, also the name unless there is a `name`.
    key: &'static str,
    name: Option<&'static str>,
    explanation: &'static str,
    /// Other words somebody may look for.
    words: &'static str,
}

const fn entry(
    page: i32,
    card: &'static str,
    key: &'static str,
    explanation: &'static str,
    words: &'static str,
) -> Entry {
    Entry {
        page,
        card,
        key,
        name: None,
        explanation,
        words,
    }
}

impl Entry {
    const fn named(mut self, name: &'static str) -> Self {
        self.name = Some(name);
        self
    }
}

/// Rows of pages in files of their own.
#[rustfmt::skip]
const ELSEWHERE: &[Entry] = &[
    entry(share_page::PAGE, "Discord", "Connect Discord", "", "integration share webhook server channel send clip"),
    entry(share_page::PAGE, "Destinations", "Destinations", "", "integration share discord favourite rename remove"),
];

/// Its row is hidden until the card is opened.
const ANTI_CHEAT_KEY: &str = "Allow the game hook in games with anti-cheat";

/// Everything the search finds. A test compares it with the rows in settings.slint.
#[rustfmt::skip]
const INDEX: &[Entry] = &[
    entry(CAPTURE_PAGE, "Quality", "Bitrate", "", "quality preset performance balanced high mbps file size"),
    entry(CAPTURE_PAGE, "Quality", "Format", "Opens everywhere.", "codec hevc h265 av1 h264 compression video"),
    entry(CAPTURE_PAGE, "Quality", "Record HDR games in HDR", "Off: HDR games are recorded in normal colours, which look right everywhere.", "hdr10 10-bit sdr colours colors bright"),
    entry(CAPTURE_PAGE, "Quality", "Picture", "The size of the game, up to 3840 x 2160, at 60 frames per second.", "resolution fps 4k 1440p nvenc"),
    entry(CAPTURE_PAGE, "Instant replay", "Replay length", "How far back a saved replay goes.", "seconds minutes duration buffer").named("Length"),
    entry(CAPTURE_PAGE, "Instant replay", "Memory needed", "Length times bitrate, held in RAM while replay is on.", "buffer"),
    entry(CAPTURE_PAGE, "Instant replay", "Memory limit", "Replay never uses more than this, even if it then keeps less.", "ram buffer"),
    entry(CAPTURE_PAGE, "Instant replay", "Recordings include the replay", "A new recording starts with what replay already holds.", "buffer"),
    entry(CAPTURE_PAGE, "What is captured", "Source", "A fullscreen or borderless game. For a windowed game, use Window.", "target display monitor screen desktop"),
    entry(CAPTURE_PAGE, "What is captured", "Captured window or display", "", "target program monitor screen").named("Window or display"),
    entry(CAPTURE_PAGE, "What is captured", "Turn on replay when a game starts", "Starts for fullscreen games. Browsers, launchers and video players are left out.", "automatic capture auto"),
    entry(CAPTURE_PAGE, "What is captured", "Never for these programs", "Names separated by commas.", "automatic capture ignore exclude"),
    entry(CAPTURE_PAGE, "Switch source", "Second source", "What a running capture can change to. A display shows everything on it, also messages.", "switch desktop display monitor window"),
    entry(CAPTURE_PAGE, "Switch source", "Return when the game is in front", "Goes back to the game by itself.", "switch source automatic"),
    entry(CAPTURE_PAGE, "Switch source", "Keep capturing after the game closes", "Off, the capture ends with the game. On, no other game is captured by itself meanwhile.", "switch source"),
    entry(CAPTURE_PAGE, "Vulkan games", "Use the Latch Vulkan layer", "Loads into every Vulkan app, including games with anti-cheat. Without it, Windows capture is used.", "hook"),
    entry(CAPTURE_PAGE, "Advanced", ANTI_CHEAT_KEY, "Most people should leave this off. Those games are recorded through Windows capture.", "anticheat protected ban eac battleye"),
    entry(GAMES_PAGE, "Add a game", "Add a game", "Pick an open program or type its name.", "program own settings per game profile"),
    entry(AUDIO_PAGE, "Game sound", "Record system sound", "Everything you hear, at the level the device delivers.", "audio desktop speakers"),
    entry(AUDIO_PAGE, "Game sound", "System sound device", "An output device, or a mixer input.", "audio speakers headphones output").named("Device"),
    entry(AUDIO_PAGE, "Game sound", "System sound level", "What Latch hears now.", "audio volume db").named("Level"),
    entry(AUDIO_PAGE, "Microphone", "Record microphone", "Changes at once, also while recording.", "audio voice mic push to talk mute"),
    entry(AUDIO_PAGE, "Microphone", "Microphone device", "", "audio voice mic input headset").named("Device"),
    entry(AUDIO_PAGE, "Microphone", "Microphone level", "What Latch hears now.", "audio voice mic volume db").named("Level"),
    entry(AUDIO_PAGE, "Files", "Audio tracks in recordings", "Each source can be edited on its own. Many players play only the first track.", "sound separate mixed"),
    entry(AUDIO_PAGE, "Files", "Several tracks in an exported MP4", "Many players and sites use only the first track.", "sound audio export merge"),
    entry(SHORTCUTS_PAGE, "Shortcuts", "Save replay", "Keeps what just happened.", "hotkey keys clip"),
    entry(SHORTCUTS_PAGE, "Shortcuts", "Start or stop recording", "", "hotkey keys"),
    entry(SHORTCUTS_PAGE, "Shortcuts", "Instant replay on or off", "Also starts capture if it is not running.", "hotkey keys"),
    entry(SHORTCUTS_PAGE, "Shortcuts", "Screenshot", "", "hotkey keys picture"),
    entry(SHORTCUTS_PAGE, "Shortcuts", "Open the sidebar in a game", "", "hotkey keys overlay"),
    entry(SHORTCUTS_PAGE, "Shortcuts", "Open the tray menu", "The same as a click on the icon near the clock.", "hotkey keys popup"),
    entry(SHORTCUTS_PAGE, "Shortcuts", "Switch source", "Between the game and the second source (see Capture).", "hotkey keys display desktop"),
    entry(SHORTCUTS_PAGE, "Shortcuts", "Performance monitor", "Off, bar, panel.", "hotkey keys fps overlay"),
    entry(SHORTCUTS_PAGE, "Shortcuts", "Push to talk (hold)", "Used when the microphone is set to Push to talk.", "hotkey keys voice mic mouse button"),
    entry(STORAGE_PAGE, "Folder", "Save to", "One folder per game. Existing files are not moved.", "output directory location path drive"),
    entry(STORAGE_PAGE, "Storage limit", "Keep at most", "Over the limit, the oldest recordings are deleted for good, not moved to the Recycle Bin.", "space disk gb"),
    entry(STORAGE_PAGE, "Storage limit", "Never deleted", "Favourites, recordings with a project, clips, MP4 files, screenshots and recordings you renamed.", ""),
    entry(STORAGE_PAGE, "Storage limit", "Used now", "", "space disk size files"),
    entry(APPEARANCE_PAGE, "Look", "Theme", "OLED black turns pixels off in the dark areas of an OLED screen.", "dark colour color blue-grey"),
    entry(APPEARANCE_PAGE, "Look", "Size", "How much fits on the screen.", "compact normal roomy density text"),
    entry(APPEARANCE_PAGE, "Look", "Storage in the collapsed sidebar", "Shows how full the drive or the storage limit is.", "bar ring circle progress space disk"),
    entry(APPEARANCE_PAGE, "Library", "Play a preview under the mouse", "Silent. Turn it off to save processor time.", "hover video"),
    entry(APPEARANCE_PAGE, "Library", "Time format", "Under a day heading and in Details the exact time is shown.", "date ago relative"),
    entry(MONITOR_PAGE, "Monitor", "Show the monitor", "The shortcut changes it in the game: off, bar, panel.", "fps counter overlay hud statistics").named("Show"),
    entry(MONITOR_PAGE, "Monitor", "Detail", "For the bar and the panel.", "fps cpu gpu use temperature memory 1% low level"),
    entry(MONITOR_PAGE, "Monitor", "Graph", "Frame times of the last 10 seconds. Not at the lowest detail.", "fps chart stutter"),
    entry(MONITOR_PAGE, "Monitor", "Shortcut of the monitor", "", "hotkey keys fps").named("Shortcut"),
    entry(MONITOR_PAGE, "Look", "Position of the monitor", "", "corner top bottom left right centre").named("Position"),
    entry(MONITOR_PAGE, "Look", "Text size", "", "font larger smaller"),
    entry(MONITOR_PAGE, "Look", "Contrast", "", "text brightness fade"),
    entry(MONITOR_PAGE, "Look", "Background opacity", "", "transparent transparency"),
    entry(MONITOR_PAGE, "Status indicators", "Recording", "A red dot and the length.", "mark icon overlay"),
    entry(MONITOR_PAGE, "Status indicators", "Instant replay", "", "mark icon overlay buffer"),
    entry(MONITOR_PAGE, "Status indicators", "Microphone", "", "mark icon overlay voice mic"),
    entry(MONITOR_PAGE, "Status indicators", "Position of the status indicators", "They join the monitor when both share a corner.", "top bottom left right centre").named("Position"),
    entry(MONITOR_PAGE, "Games without the hook", "FPS in games without the hook", "Windows asks once for administrator approval, then sign out and in. Every program you run then gets access to Windows performance data.", "allow permission admin etw"),
    entry(MONITOR_PAGE, "Games without the hook", "Show FPS in these games", "Needs the approval above.", "without hook"),
    entry(MONITOR_PAGE, "Where it is visible", "Visible to other capture apps", "OBS and Discord when they capture the display, and Latch's own display recordings. What is drawn inside a game cannot be hidden from them.", "stream hide"),
    entry(MONITOR_PAGE, "Where it is visible", "Draw it inside the game", "Only in games with the Latch hook; costs the least FPS. Off, a window over the game is used there too.", "overlay performance"),
    entry(NOTIFICATIONS_PAGE, "Notifications", "Show notifications", "Saved replays, recordings and errors.", "messages"),
    entry(NOTIFICATIONS_PAGE, "Notifications", "Show them over the game", "When off, Windows shows them, but not during Do not disturb.", "overlay"),
    entry(NOTIFICATIONS_PAGE, "Which ones", "Capture started or ended", "", "game"),
    entry(NOTIFICATIONS_PAGE, "Which ones", "Capture switched", "To another source, or between the game hook and Windows capture.", "wgc change display window"),
    entry(NOTIFICATIONS_PAGE, "Which ones", "Instant replay on or off", "", "buffer"),
    entry(NOTIFICATIONS_PAGE, "Which ones", "Replay saved", "", "clip"),
    entry(NOTIFICATIONS_PAGE, "Which ones", "Recording started or saved", "", "video"),
    entry(NOTIFICATIONS_PAGE, "Which ones", "Screenshot saved", "", "picture"),
    entry(NOTIFICATIONS_PAGE, "Which ones", "Problems", "Something failed or was refused.", "errors"),
    entry(NOTIFICATIONS_PAGE, "Over the game", "Position", "On the screen the game is on.", "corner top bottom left right"),
    entry(NOTIFICATIONS_PAGE, "Over the game", "Shown for", "", "seconds duration time how long"),
    entry(GENERAL_PAGE, "Start", "Start with Windows", "Latch waits in the notification area.", "autostart boot tray"),
    entry(GENERAL_PAGE, "Start", "Start the engine when this app opens", "The engine captures and keeps the settings. One that you exit stays off until the app is opened again.", "background"),
    entry(GENERAL_PAGE, "Updates", "Version", "", "update about release download"),
    entry(GENERAL_PAGE, "Updates", "Check for updates", "Asks GitHub for the newest version when this app opens. Nothing else is sent.", "version new release download"),
    entry(GENERAL_PAGE, "Sidebar (experimental)", "Sidebar over the game", "Its cost in games is not measured yet, and it may minimise exclusive fullscreen games.", "overlay"),
    entry(GENERAL_PAGE, "Sidebar (experimental)", "Side of the sidebar", "Which edge of the screen it opens at.", "overlay left right edge position"),
    entry(GENERAL_PAGE, "Sidebar (experimental)", "Monitor of the sidebar", "Applies the next time the sidebar opens.", "overlay screen display mouse"),
];

fn page_name(page: i32) -> &'static str {
    match page {
        CAPTURE_PAGE => "Capture",
        AUDIO_PAGE => "Audio",
        SHORTCUTS_PAGE => "Shortcuts",
        GAMES_PAGE => "Games",
        APPEARANCE_PAGE => "Appearance",
        STORAGE_PAGE => "Storage",
        NOTIFICATIONS_PAGE => "Notifications",
        MONITOR_PAGE => "Performance monitor",
        share_page::PAGE => "Integrations",
        _ => "General",
    }
}

/// The settings with every word of `query`; those with all of them in the name come first.
fn find(query: &str, games: &[GameRow], one_target: bool) -> Vec<FoundSetting> {
    let words: Vec<String> = query.split_whitespace().map(str::to_lowercase).collect();
    if words.is_empty() {
        return Vec::new();
    }
    let has = |text: &str| {
        let text = text.to_lowercase();
        words.iter().all(|word| text.contains(word.as_str()))
    };
    let settings = INDEX
        .iter()
        .chain(ELSEWHERE)
        // This row is only there for some sources.
        .filter(|entry| one_target || entry.key != "Captured window or display")
        .map(|entry| {
            let page = page_name(entry.page);
            let place = if page == entry.card {
                page.to_owned()
            } else {
                format!("{page} · {}", entry.card)
            };
            let found = FoundSetting {
                page: entry.page,
                key: entry.key.into(),
                name: entry.name.unwrap_or(entry.key).into(),
                explanation: entry.explanation.into(),
                place: place.into(),
            };
            (found, entry.words)
        });
    let games = games.iter().map(|game| {
        let found = FoundSetting {
            page: GAMES_PAGE,
            key: game.name.clone(),
            name: game.name.clone(),
            explanation: game.detail.clone(),
            place: page_name(GAMES_PAGE).into(),
        };
        (found, "")
    });
    let mut found: Vec<FoundSetting> = settings
        .chain(games)
        .filter(|(found, words)| {
            let FoundSetting {
                name,
                explanation,
                place,
                ..
            } = found;
            has(&format!("{name} {explanation} {place} {words}"))
        })
        .map(|(found, _)| found)
        .collect();
    found.sort_by_key(|found| !has(&found.name));
    found
}

fn current_devices(microphone: bool) -> DeviceView {
    STATE.with_borrow(|state| {
        let audio = state.config.as_ref().map(|config| &config.audio);
        let configured = audio.and_then(|audio| {
            if microphone {
                audio.microphone_device.as_deref()
            } else {
                audio.system_device.as_deref()
            }
        });
        device_view(configured, &state.devices, microphone)
    })
}

fn show_devices(page: &Settings) {
    let missing = |view: &DeviceView| view.labels[view.index].ends_with("(not connected)");
    let system = current_devices(false);
    page.set_system_devices(refill(page.get_system_devices(), strings(&system.labels)));
    page.set_system_device(system.index as i32);
    page.set_system_missing(missing(&system));
    let microphone = current_devices(true);
    page.set_microphone_devices(refill(
        page.get_microphone_devices(),
        strings(&microphone.labels),
    ));
    page.set_microphone_device(microphone.index as i32);
    page.set_microphone_missing(missing(&microphone));
}

fn show_levels(ui: &App, levels: Option<Vec<MeterLevel>>) {
    let page = ui.global::<Settings>();
    let (bar, text) = source_level(levels.as_deref(), "system", page.get_audio_system());
    page.set_system_level(bar);
    page.set_system_level_text(text.into());
    let recorded = page.get_microphone_mode() != 2;
    let (bar, text) = source_level(levels.as_deref(), "microphone", recorded);
    page.set_microphone_level(bar);
    page.set_microphone_level_text(text.into());
}

/// Levels cost the engine work (it may open the devices), so they run only while visible.
fn check_meters(ui: &App) {
    let visible = ui.get_page() == AUDIO_PAGE && !ui.window().is_minimized();
    STATE.with_borrow_mut(|state| {
        if !visible {
            return state.meters.stop();
        }
        let weak = ui.as_weak();
        state.meters.start(move |levels| {
            weak.upgrade_in_event_loop(move |ui| show_levels(&ui, levels))
                .is_ok()
        });
    });
}

pub fn show_status(ui: &App, status: Option<&EngineStatus>) {
    let page = ui.global::<Settings>();
    page.set_online(status.is_some());
    let Some(status) = status else {
        page.set_vulkan_restart(false);
        page.set_format_warning("".into());
        STATE.with_borrow_mut(|state| {
            state.running_format = None;
            state.view.tell(None);
        });
        if STATE.with_borrow_mut(|state| state.draft.take()).is_some() {
            ui.set_notice("Latch is not running. What was typed last is not saved.".into());
        }
        // An update needs no engine.
        if !STATE.with_borrow(|state| matches!(state.asked, Some(Question::Update))) {
            page.set_asking(false);
        }
        return page.set_capturing(0);
    };
    page.set_starting(false);
    page.set_autostart(status.autostart);
    STATE.with_borrow_mut(|state| {
        state.running_format = status.video_codec.map(|codec| (codec, status.hdr));
        // The tray and the sidebar can choose it too.
        if !state.changing()
            && let Some(config) = &mut state.config
        {
            config.capture_target = status.capture_target.clone();
        }
        state.view.tell(status.monitor_view);
        if state.follow_view()
            && let Some(config) = &state.config
        {
            show_monitor(&page, config);
        }
    });
    page.set_fps_access(match status.fps_access {
        FpsAccess::NotAllowed => 0,
        FpsAccess::SignInAgain => 1,
        FpsAccess::Allowed => 2,
    });
    let config = STATE.with_borrow_mut(|state| {
        let same = state.protected == status.protected_programs;
        state.protected.clone_from(&status.protected_programs);
        state.config.clone().filter(|_| !same)
    });
    if let Some(config) = config {
        show_games(ui, &config);
    }
    show_target(&page);
    show_format(&page);
    show_resettable(&page);
}

/// Which pages differ from the defaults, and whether the shortcuts are the Ctrl+Alt ones.
fn show_resettable(page: &Settings) {
    let autostart = page.get_autostart();
    let shown = STATE.with_borrow(|state| {
        let config = state.config.as_ref()?;
        let game = state.game.as_deref();
        let pages = (0..=MONITOR_PAGE).map(|page| resettable(config, page, game, autostart));
        let keys = &config.hotkeys;
        Some((pages.collect(), ctrl_alt_keys(keys) == *keys))
    });
    let Some((pages, ctrl_alt)) = shown else {
        return;
    };
    page.set_resettable(refill(page.get_resettable(), pages));
    page.set_ctrl_alt_keys(ctrl_alt);
}

fn show_target(page: &Settings) {
    let view = STATE.with_borrow(|state| {
        let config = state.config.as_ref()?;
        Some(target_view(&config.capture_target, &state.sources))
    });
    let Some(view) = view else { return };
    page.set_mode(view.mode);
    let warning = if view.warn { view.note } else { String::new() };
    page.set_target_warning(warning.into());
    page.set_targets(refill(page.get_targets(), strings(&view.labels)));
    page.set_target(view.index as i32);
}

fn show_second_source(page: &Settings) {
    let view = STATE.with_borrow_mut(|state| {
        let config = state.config.as_ref()?;
        let second = &config.source_switch.second;
        let mut view = second_source_view(second, &state.sources);
        // Without monitors the sources are not known yet, so nothing is said to be missing.
        if state.sources.monitors.is_empty() {
            if matches!(second, SecondSource::Display { .. }) {
                view.labels[view.index] = "Chosen display".into();
            }
            view.missing = false;
        }
        state.second_sources.clone_from(&view.values);
        Some(view)
    });
    let Some(view) = view else { return };
    let warning = match view.missing {
        true => "Not available now, so there is nothing to switch to.",
        false => "",
    };
    page.set_second_warning(warning.into());
    page.set_second_sources(refill(page.get_second_sources(), strings(&view.labels)));
    page.set_second_source(view.index as i32);
}

fn pick_second_source(ui: &App, index: usize) {
    let value = STATE.with_borrow(|state| state.second_sources.get(index).cloned());
    if let Some(value) = value {
        change(ui, move |config| {
            config.source_switch.second = value.clone();
            Ok(())
        });
    }
}

/// Without monitors the sources are not known yet, so nothing is said to be missing.
fn monitor_view(configured: &SidebarMonitor, monitors: &[MonitorInfo]) -> SidebarMonitorView {
    let mut view = sidebar_monitor_view(configured, monitors);
    if monitors.is_empty() && matches!(configured, SidebarMonitor::Display { .. }) {
        view.labels[view.index] = "Chosen display".into();
    }
    view
}

fn show_sidebar_monitor(page: &Settings) {
    let view = STATE.with_borrow_mut(|state| {
        let config = state.config.as_ref()?;
        let view = monitor_view(&config.sidebar_monitor, &state.sources.monitors);
        state.sidebar_monitors.clone_from(&view.values);
        Some(view)
    });
    let Some(view) = view else { return };
    page.set_sidebar_monitors(refill(page.get_sidebar_monitors(), strings(&view.labels)));
    page.set_sidebar_monitor(view.index as i32);
}

fn pick_sidebar_monitor(ui: &App, index: usize) {
    let value = STATE.with_borrow(|state| state.sidebar_monitors.get(index).cloned());
    if let Some(value) = value {
        change(ui, move |config| {
            config.sidebar_monitor = value.clone();
            Ok(())
        });
    }
}

pub fn show_appearance(ui: &App, appearance: Appearance) {
    let theme = ui.global::<Theme>();
    theme.set_oled(appearance.theme == latch_shared::Theme::Oled);
    let size = SIZES.iter().position(|size| *size == appearance.size);
    theme.set_size(size.unwrap_or(1) as i32);
    let page = ui.global::<Settings>();
    page.set_hover_preview(appearance.hover_preview);
    page.set_relative_times(appearance.relative_times);
    page.set_storage_ring(appearance.storage_ring);
    gallery::set_appearance(ui, appearance);
}

/// The space the files take, from the library.
pub fn show_usage(ui: &App, files: usize, all: u64, limited: u64) {
    STATE.with_borrow_mut(|state| {
        state.usage = Usage {
            files,
            all,
            limited,
        }
    });
    show_consequences(ui);
}

/// What the numbers mean, also while they are being typed.
fn show_consequences(ui: &App) {
    let page = ui.global::<Settings>();
    let Some((config, game, usage, typed_limit)) = STATE.with_borrow(|state| {
        let mut config = state.config.clone()?;
        if let Some((field, text)) = &state.draft
            && let Ok(value) = field.parse(text)
        {
            let _ = field.set(&mut config, state.game.as_deref(), Some(value));
        }
        let game = state.game.as_ref().map(|game| config.for_game(game));
        let stored = state.config.as_ref()?.storage_limit_gb;
        let typed_limit = config.storage_limit_gb != stored;
        Some((config, game, state.usage, typed_limit))
    }) else {
        return;
    };
    let mbps = config.bitrate_mbps;
    let hour = megabytes_label(f64::from(mbps) * 450.0);
    page.set_per_hour(format!("{mbps} Mbps, about {hour} per hour of recording.").into());
    let (needed, warning) = memory_need(&config);
    page.set_memory_needed(needed.into());
    page.set_memory_warning(warning.into());
    let (needed, warning) = memory_need(&game.unwrap_or_else(|| config.clone()));
    page.set_game_memory_needed(needed.into());
    page.set_game_memory_warning(warning.into());

    let limit = u64::from(config.storage_limit_gb) << 30;
    let over = limit > 0 && usage.limited > limit;
    let files = if usage.files == 1 { "file" } else { "files" };
    let mut used = format!(
        "{} {files}, {}.",
        usage.files,
        library::size_label(usage.all)
    );
    if limit > 0 {
        used += &format!(
            " {} count towards the limit of {} GB.",
            library::size_label(usage.limited),
            config.storage_limit_gb
        );
    }
    page.set_storage_used(used.into());
    page.set_limit_typed(typed_limit);
    page.set_storage_limited(limit > 0);
    page.set_storage_share(usage.limited as f32 / limit.max(1) as f32);
    page.set_storage_warning(if over {
        "Already over the limit. The oldest recordings are deleted after the next save.".into()
    } else {
        "".into()
    });
}

fn show_numbers(page: &Settings, config: &EngineConfig, game: Option<&GameProfile>) {
    let shown = page.get_numbers();
    let numbers = NUMBERS.iter().enumerate().map(|(index, field)| {
        let choices = field.choices();
        let general = field.general(config);
        let mut options: Vec<SharedString> =
            choices.iter().map(|(_, name)| (*name).into()).collect();
        let own = game.and_then(|profile| field.own(profile));
        let value = own.unwrap_or(general);
        let place = choices.iter().position(|(choice, _)| *choice == value);
        let mut selected = place.map_or(-1, |place| place as i32);
        if field.of_game() {
            let general = match field {
                Field::GameBitrate => format!("{general} Mbps"),
                Field::GameLength => length_label(general),
                _ => memory_label(general),
            };
            options.insert(0, format!("Default ({general})").into());
            selected = match own {
                None => 0,
                Some(_) if selected < 0 => -1,
                Some(_) => selected + 1,
            };
        }
        // The same model again, so that the buttons in it stay.
        let current: ModelRc<SharedString> = shown
            .row_data(index)
            .map(|row| row.options)
            .unwrap_or_default();
        NumberSetting {
            options: refill(current, options),
            selected,
            value: value.to_string().into(),
        }
    });
    page.set_numbers(refill(shown.clone(), numbers.collect()));
}

fn show_games(ui: &App, config: &EngineConfig) {
    let page = ui.global::<Settings>();
    let allowed = config.allow_hook_with_anti_cheat;
    page.set_hook_with_anti_cheat(allowed);
    page.set_hook_games(hook_games(&config.game_profiles).into());
    let games = config.game_profiles.iter();
    let games = games.map(|profile| game_row(profile, allowed)).collect();
    page.set_games(refill(page.get_games(), games));
    let open = STATE.with_borrow_mut(|state| {
        let mut profiles = config.game_profiles.iter();
        let open = profiles.find(|p| Some(program_key(&p.exe)) == state.game);
        if open.is_none() {
            state.game = None;
        }
        open
    });
    show_numbers(&page, config, open);
    page.set_game_open(open.is_some());
    let Some(profile) = open else {
        // Another program can remove the game while its reset is being asked.
        if ui.get_page() == GAMES_PAGE {
            page.set_asking(false);
        }
        return;
    };
    page.set_game(game_row(profile, allowed));
    page.set_hook(STATE.with_borrow(|state| hook_setting(profile, &state.protected, allowed)));
    let [
        auto_capture,
        capture,
        system_audio,
        microphone,
        audio_tracks,
    ] = ProfileField::ALL.map(|field| profile_choice(profile, field));
    page.set_game_settings(GameSettings {
        auto_capture,
        capture,
        system_audio,
        microphone,
        audio_tracks,
    });
    let microphone = ["Always on", "Push to talk", "Off"];
    page.set_game_defaults(GameDefaults {
        auto_capture: on_off(config.auto_capture).into(),
        system_audio: on_off(config.audio.system).into(),
        microphone: microphone[microphone_mode(&config.audio) as usize].into(),
        audio_tracks: match config.audio.tracks {
            AudioTracks::Separate => "Separate".into(),
            AudioTracks::Mixed => "One mixed track".into(),
        },
    });
}

fn show_monitor(page: &Settings, config: &EngineConfig) {
    let values = MonitorSetting::ALL.map(|setting| setting.get(config));
    page.set_monitor(refill(page.get_monitor(), values.to_vec()));
    let MonitorConfig {
        graph,
        visible_to_capture,
        fps_without_hook,
        draw_in_game,
        ..
    } = config.monitor;
    page.set_monitor_graph(graph);
    page.set_monitor_visible(visible_to_capture);
    page.set_monitor_in_game(draw_in_game);
    page.set_fps_without_hook(fps_without_hook);
    page.set_indicate_recording(config.status_indicators.recording);
    page.set_indicate_replay(config.status_indicators.replay);
    page.set_indicate_microphone(config.status_indicators.microphone);
}

fn show(ui: &App) {
    let Some(mut config) = STATE.with_borrow(|state| state.config.clone()) else {
        return;
    };
    let page = ui.global::<Settings>();
    show_appearance(ui, config.appearance);
    show_games(ui, &config);
    show_target(&page);
    show_sidebar_monitor(&page);
    show_second_source(&page);
    show_monitor(&page, &config);
    page.set_return_with_game(config.source_switch.return_with_game);
    page.set_keep_after_game(config.source_switch.keep_after_game);
    show_format(&page);
    show_resettable(&page);
    page.set_notifications(config.notifications);
    page.set_overlay_notifications(config.overlay_notifications);
    let types = config.notification_types;
    let types = NotificationGroup::ALL.map(|group| types.shows(group));
    page.set_notification_types(refill(page.get_notification_types(), types.to_vec()));
    let position = NotificationPosition::ALL
        .iter()
        .position(|position| *position == config.notification_position);
    page.set_notification_position(position.unwrap_or_default() as i32);
    page.set_notification_time(config.notification_seconds as i32 - 1);
    page.set_recording_includes_replay(config.recording_includes_replay);
    page.set_overlay_sidebar(config.overlay_sidebar);
    page.set_sidebar_side((config.sidebar_side == SidebarSide::Right).into());
    page.set_vulkan_layer(config.vulkan_layer);
    page.set_hdr_recording(config.hdr_recording);
    page.set_auto_capture(config.auto_capture);
    page.set_start_engine_with_app(config.start_engine_with_app);
    page.set_check_for_updates(config.check_for_updates);
    page.set_ignored(config.auto_capture_ignore.join(", ").into());
    page.set_microphone_mode(microphone_mode(&config.audio));
    page.set_audio_system(config.audio.system);
    page.set_audio_mixed(config.audio.tracks == AudioTracks::Mixed);
    page.set_export_audio(export_choice(config.export_audio));
    show_devices(&page);
    let own = !config.output_directory.trim().is_empty();
    page.set_own_folder(own);
    page.set_folder(if own {
        config.output_directory.trim().into()
    } else {
        r"Videos\Latch (default)".into()
    });
    let keys: Vec<String> = (0..HOTKEY_NAMES.len())
        .filter_map(|index| hotkey_mut(&mut config.hotkeys, index).cloned())
        .collect();
    let warnings = hotkey_warnings(&keys, config.overlay_sidebar);
    page.set_hotkeys(refill(page.get_hotkeys(), strings(&keys)));
    page.set_hotkey_warnings(refill(page.get_hotkey_warnings(), strings(&warnings)));
    show_consequences(ui);
    page.set_loaded(true);
}

/// Loads the settings and the windows, displays and devices they can name.
pub fn refresh(weak: &Weak<App>) {
    let Some(ui) = weak.upgrade() else { return };
    STATE.with_borrow_mut(|state| {
        if !state.jobs.iter().any(|job| matches!(job, Job::Refresh)) {
            state.jobs.push_back(Job::Refresh);
        }
    });
    next_job(&ui);
}

fn next_job(ui: &App) {
    let weak = ui.as_weak();
    let audio_page = ui.get_page() == AUDIO_PAGE;
    STATE.with_borrow_mut(|state| {
        if state.busy {
            return;
        }
        match state.jobs.pop_front() {
            None => return,
            Some(Job::Change(edit, slider)) => {
                state.library_stale |= slider.is_none();
                state.storing = Some(std::thread::spawn(move || {
                    let outcome = edit_config(|config| edit(config));
                    let _ = weak.upgrade_in_event_loop(move |ui| stored(&ui, outcome));
                }));
            }
            Some(Job::Refresh) => {
                std::thread::spawn(move || {
                    let config = fetch_config();
                    let command = ControlCommand::ListCaptureSources;
                    let sources = request(&ControlRequest::new(502, command))
                        .ok()
                        .and_then(|response| response.sources);
                    let devices = audio_page.then(fetch_audio_devices);
                    let _ = weak.upgrade_in_event_loop(move |ui| {
                        loaded(&ui, config.ok(), sources, devices);
                    });
                });
            }
        }
        state.busy = true;
    });
}

fn loaded(
    ui: &App,
    config: Option<EngineConfig>,
    sources: Option<CaptureSources>,
    devices: Option<Result<Vec<AudioDeviceInfo>, String>>,
) {
    let page = ui.global::<Settings>();
    if let Some(sources) = &sources {
        let caption = "Open programs".to_owned();
        let programs = sources.windows.iter().map(|window| window.exe.clone());
        let programs: Vec<String> = std::iter::once(caption).chain(programs).collect();
        page.set_open_programs(refill(page.get_open_programs(), strings(&programs)));
    }
    STATE.with_borrow_mut(|state| {
        state.busy = false;
        // Changes that are waiting are not in it yet.
        if let Some(config) = config {
            state.confirmed = Some(config);
            state.restore();
        }
        if let Some(sources) = sources {
            state.sources = sources;
        }
        match devices {
            Some(Ok(devices)) => state.devices = devices,
            Some(Err(error)) if page.get_online() => ui.set_notice(plain(error).into()),
            _ => {}
        }
        state.follow_view();
    });
    show(ui);
    next_job(ui);
}

/// The engine has answered to a change.
fn stored(ui: &App, outcome: Result<(EngineConfig, Vec<String>), String>) {
    let library_stale = STATE.with_borrow_mut(|state| {
        state.busy = false;
        state.storing = None;
        !state.changing() && std::mem::take(&mut state.library_stale)
    });
    match outcome {
        Ok((config, restart)) => {
            if restart.iter().any(|setting| setting == "vulkan_layer") {
                ui.global::<Settings>().set_vulkan_restart(true);
            }
            if restart.iter().any(|setting| setting != "vulkan_layer") {
                let text = "Windows refused a shortcut. Another program probably uses its keys.";
                ui.set_notice(text.into());
            }
            STATE.with_borrow_mut(|state| {
                state.confirmed = Some(config);
                state.restore();
                state.follow_view();
            });
            show(ui);
        }
        Err(error) => {
            ui.set_notice(plain(error).into());
            STATE.with_borrow_mut(State::restore);
            show(ui);
            // Shows what the engine still has.
            refresh(&ui.as_weak());
        }
    }
    if library_stale {
        gallery::refresh(&ui.as_weak());
    }
    next_job(ui);
}

/// Shows a change and hands it to the engine.
fn change(
    ui: &App,
    edit: impl Fn(&mut EngineConfig) -> Result<(), String> + Send + Sync + 'static,
) {
    commit(ui);
    submit(ui, Arc::new(edit), None);
}

/// A slider sends many values while it is dragged: one that still waits is replaced by the next.
fn set_monitor(ui: &App, setting: MonitorSetting, value: i32) {
    commit(ui);
    let edit = Arc::new(move |config: &mut EngineConfig| {
        setting.set(config, value);
        Ok(())
    });
    submit(ui, edit, setting.slides().then_some(setting));
}

fn submit(ui: &App, edit: Edit, slider: Option<MonitorSetting>) {
    if !ui.global::<Settings>().get_editable() {
        return;
    }
    let tried = STATE.with_borrow_mut(|state| {
        let mut config = state.config.clone().ok_or("the settings are not loaded")?;
        edit(&mut config)?;
        config.validate()?;
        state.config = Some(config);
        if slider.is_some()
            && let Some(Job::Change(_, last)) = state.jobs.back()
            && *last == slider
        {
            state.jobs.pop_back();
        }
        state.jobs.push_back(Job::Change(edit, slider));
        Ok::<(), String>(())
    });
    ui.set_notice(tried.err().unwrap_or_default().into());
    show(ui);
    next_job(ui);
}

/// Stores what was typed. Not the storage limit: a half-typed one could delete recordings.
fn commit(ui: &App) {
    let limit = |(field, _): &(Field, String)| *field == Field::Limit;
    if !STATE.with_borrow(|state| state.draft.as_ref().is_some_and(limit)) {
        confirm(ui);
    }
}

/// Stores what was typed, whatever it is.
fn confirm(ui: &App) {
    TYPING.with(Timer::stop);
    let typed =
        STATE.with_borrow_mut(|state| state.draft.take().map(|draft| (draft, state.game.clone())));
    let Some(((field, text), game)) = typed else {
        return;
    };
    let edit = typed_edit(field, text, game);
    let known = STATE.with_borrow(|state| {
        state.config.as_ref().is_none_or(|config| {
            let mut changed = config.clone();
            edit(&mut changed).is_ok() && changed == *config
        })
    });
    if known {
        show_consequences(ui);
    } else {
        submit(ui, edit, None);
    }
}

fn typed_edit(field: Field, text: String, game: Option<String>) -> Edit {
    Arc::new(move |config| {
        if field == Field::Ignored {
            let names = text.split(',').map(|name| name.trim().to_owned());
            config.auto_capture_ignore = names.filter(|name| !name.is_empty()).collect();
            return Ok(());
        }
        field.set(config, game.as_deref(), Some(field.parse(&text)?))
    })
}

/// Notes what is typed; what is valid is stored after a pause.
fn typed(ui: &App, field: Field, text: SharedString) -> String {
    let problem = match field {
        Field::Ignored => String::new(),
        _ => field.parse(&text).err().unwrap_or_default(),
    };
    let valid = problem.is_empty();
    STATE.with_borrow_mut(|state| state.draft = valid.then(|| (field, text.into())));
    if valid && field != Field::Limit {
        let weak = ui.as_weak();
        TYPING.with(|timer| {
            timer.start(TimerMode::SingleShot, Duration::from_secs(1), move || {
                if let Some(ui) = weak.upgrade() {
                    commit(&ui);
                }
            });
        });
    } else {
        TYPING.with(Timer::stop);
    }
    show_consequences(ui);
    problem
}

/// After the window was closed: stores what is still open.
pub fn finish() {
    let (storing, draft, game, jobs) = STATE.with_borrow_mut(|state| {
        (
            state.storing.take(),
            state.draft.take(),
            state.game.take(),
            std::mem::take(&mut state.jobs),
        )
    });
    if let Some(storing) = storing {
        let _ = storing.join();
    }
    let edits = jobs.into_iter().filter_map(|job| match job {
        Job::Change(edit, _) => Some(edit),
        Job::Refresh => None,
    });
    let draft = draft.filter(|(field, _)| *field != Field::Limit);
    for edit in edits.chain(draft.map(|(field, text)| typed_edit(field, text, game))) {
        let _ = edit_config(|config| edit(config));
    }
}

fn navigate(ui: &App, page: i32) {
    commit(ui);
    ui.set_notice("".into());
    ui.set_note("".into());
    // May say that a project could not be saved.
    editor::close(ui);
    gallery::leave(ui);
    STATE.with_borrow_mut(|state| {
        state.game = None;
        // Only a limit that was not confirmed is left.
        state.draft = None;
    });
    show_consequences(ui);
    let settings = ui.global::<Settings>();
    settings.set_asking(false);
    settings.set_capturing(0);
    settings.set_query("".into());
    settings.set_found("".into());
    settings.set_game_open(false);
    settings.set_new_game("".into());
    settings.set_new_game_problem("".into());
    settings.set_advanced(false);
    ui.set_page(page);
    check_meters(ui);
    if page == 0 {
        gallery::refresh(&ui.as_weak());
    } else {
        refresh(&ui.as_weak());
    }
}

/// Opens the settings of a game in the library, or offers to add it.
pub fn open_game(ui: &App, game: &str) {
    navigate(ui, GAMES_PAGE);
    let key = program_key(game);
    let known = STATE.with_borrow_mut(|state| {
        let profiles = state.config.iter().flat_map(|config| &config.game_profiles);
        let known = profiles.into_iter().any(|p| program_key(&p.exe) == key);
        if known {
            state.game = Some(key);
        }
        known
    });
    if known {
        return show(ui);
    }
    let name = format!("{}.exe", game.trim_end_matches(".exe"));
    ui.global::<Settings>().set_new_game(name.into());
}

fn open_result(ui: &App, index: usize) {
    let results = ui.global::<Settings>().get_results();
    let Some(found) = results.row_data(index) else {
        return;
    };
    navigate(ui, found.page);
    if found.key == ANTI_CHEAT_KEY {
        ui.global::<Settings>().set_advanced(true);
    }
    let weak = ui.as_weak();
    // The page has to be laid out before the row knows its place.
    Timer::single_shot(Duration::from_millis(60), move || {
        let Some(ui) = weak.upgrade() else { return };
        ui.global::<Settings>().set_found(found.key.clone());
        Timer::single_shot(Duration::from_secs(3), move || {
            if let Some(ui) = weak.upgrade()
                && ui.global::<Settings>().get_found() == found.key
            {
                ui.global::<Settings>().set_found("".into());
            }
        });
    });
}

fn set_flag(config: &mut EngineConfig, flag: i32, value: bool) -> Result<(), String> {
    *match flag {
        1 => &mut config.notifications,
        2 => &mut config.overlay_notifications,
        3 => &mut config.recording_includes_replay,
        4 => &mut config.audio.system,
        6 => &mut config.overlay_sidebar,
        7 => &mut config.vulkan_layer,
        8 => &mut config.auto_capture,
        9 => {
            set_mixed_tracks(&mut config.audio, value);
            return Ok(());
        }
        10 => &mut config.start_engine_with_app,
        16 => &mut config.check_for_updates,
        11 => &mut config.appearance.hover_preview,
        15 => &mut config.hdr_recording,
        17 => &mut config.source_switch.return_with_game,
        18 => &mut config.source_switch.keep_after_game,
        12 => &mut config.appearance.relative_times,
        13 => &mut config.appearance.storage_ring,
        14 => {
            config.sidebar_side = match value {
                true => SidebarSide::Right,
                false => SidebarSide::Left,
            };
            return Ok(());
        }
        20..=26 => {
            let group = NotificationGroup::ALL[(flag - 20) as usize];
            config.notification_types.switch(group)
        }
        30 => &mut config.monitor.graph,
        31 => &mut config.monitor.visible_to_capture,
        32 => &mut config.monitor.draw_in_game,
        33 => &mut config.status_indicators.recording,
        34 => &mut config.status_indicators.replay,
        35 => &mut config.status_indicators.microphone,
        36 => &mut config.monitor.fps_without_hook,
        _ => return Err("unknown setting".into()),
    } = value;
    Ok(())
}

fn set_mode(ui: &App, mode: i32) {
    let target = match mode {
        0 => CaptureTarget::AnyGame,
        2 => CaptureTarget::Foreground,
        1 => {
            let first =
                STATE.with_borrow(|state| state.sources.windows.first().map(|w| w.exe.clone()));
            match first {
                Some(exe) => CaptureTarget::Window { exe },
                None => return ui.set_notice("No window is open to pick.".into()),
            }
        }
        _ => CaptureTarget::Display { index: 0 },
    };
    set_target(ui, target);
}

fn set_target(ui: &App, target: CaptureTarget) {
    change(ui, move |config| {
        config.capture_target = target.clone();
        Ok(())
    });
}

fn pick_target(ui: &App, index: usize) {
    let window = ui.global::<Settings>().get_mode() == 1;
    let target = STATE.with_borrow(|state| {
        Some(if window {
            let exe = state.sources.windows.get(index)?.exe.clone();
            CaptureTarget::Window { exe }
        } else {
            let index = state.sources.monitors.get(index)?.index;
            CaptureTarget::Display { index }
        })
    });
    if let Some(target) = target {
        set_target(ui, target);
    }
}

fn pick_number(ui: &App, field: Field, index: usize) {
    STATE.with_borrow_mut(|state| {
        // The choice replaces what was typed for the same setting.
        if state
            .draft
            .as_ref()
            .is_some_and(|(typed, _)| *typed == field)
        {
            state.draft = None;
        }
    });
    let choices = field.choices();
    let value = if field.of_game() {
        index.checked_sub(1).and_then(|index| choices.get(index))
    } else {
        choices.get(index)
    };
    let value = value.map(|(value, _)| *value);
    let game = STATE.with_borrow(|state| state.game.clone());
    change(ui, move |config| field.set(config, game.as_deref(), value));
}

fn pick_device(ui: &App, microphone: bool, index: usize) {
    let Some(value) = current_devices(microphone).values.get(index).cloned() else {
        return;
    };
    change(ui, move |config| {
        if microphone {
            config.audio.microphone_device = value.clone();
        } else {
            config.audio.system_device = value.clone();
        }
        Ok(())
    });
}

fn add_game(ui: &App, typed: &str) {
    let page = ui.global::<Settings>();
    let exe = STATE.with_borrow(|state| {
        let known = state
            .config
            .as_ref()
            .map(|config| &config.game_profiles[..]);
        new_program(typed, known.unwrap_or_default())
    });
    let exe = match exe {
        Ok(exe) => exe,
        Err(problem) => return page.set_new_game_problem(problem.into()),
    };
    page.set_new_game("".into());
    page.set_focus_asked(page.get_focus_asked() + 1);
    let key = program_key(&exe);
    change(ui, move |config| {
        config.game_profiles.push(GameProfile {
            exe: exe.clone(),
            ..Default::default()
        });
        Ok(())
    });
    STATE.with_borrow_mut(|state| state.game = Some(key));
    show(ui);
}

fn remove_game(ui: &App) {
    let game = STATE.with_borrow_mut(|state| {
        state.draft = None;
        state.game.take()
    });
    let Some(game) = game else { return };
    change(ui, move |config| {
        let profiles = &mut config.game_profiles;
        profiles.retain(|profile| program_key(&profile.exe) != game);
        Ok(())
    });
}

fn ask(page: &Settings, asked: Question, question: &str, detail: &str, yes: &str) {
    STATE.with_borrow_mut(|state| state.asked = Some(asked));
    page.set_question(question.into());
    page.set_question_detail(detail.into());
    page.set_question_yes(yes.into());
    page.set_asks_for_hook(false);
    page.set_asking(true);
}

/// Asks before the hook is allowed in general, or in the `game` with this name.
fn ask_for_hook(page: &Settings, asked: Question, game: &str) {
    STATE.with_borrow_mut(|state| state.asked = Some(asked));
    page.set_hook_game(game.into());
    page.set_asks_for_hook(true);
    page.set_asking(true);
}

fn set_hook_with_anti_cheat(ui: &App, allowed: bool) {
    if !allowed {
        return change(ui, |config| {
            allow_hook(config, false);
            Ok(())
        });
    }
    let page = ui.global::<Settings>();
    if page.get_editable() {
        ask_for_hook(&page, Question::AllowHook, "");
    }
}

fn set_game_hook(ui: &App, on: bool) {
    let Some(game) = STATE.with_borrow(|state| state.game.clone()) else {
        return;
    };
    if !on {
        return change(ui, move |config| {
            profile_mut(config, Some(&game))?.hook_despite_anti_cheat = false;
            Ok(())
        });
    }
    let page = ui.global::<Settings>();
    if page.get_editable() && page.get_hook().possible {
        ask_for_hook(&page, Question::HookGame(game), &page.get_game().name);
    }
}

/// Windows asks the user meanwhile; the status tells how it ended.
fn set_fps_access(ui: &App, allowed: bool) {
    ui.set_notice("".into());
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let command = ControlCommand::SetFpsAccess { allowed };
        let outcome =
            request(&ControlRequest::new(503, command)).and_then(|response| match response.ok {
                true => Ok(()),
                false => Err(response.error.unwrap_or_else(|| "command failed".into())),
            });
        let _ = weak.upgrade_in_event_loop(move |ui| match outcome {
            Ok(()) => change(&ui, move |config| {
                config.monitor.fps_without_hook = allowed;
                Ok(())
            }),
            Err(error) => ui.set_notice(plain(error).into()),
        });
    });
}

pub fn ask_update(ui: &App) {
    let detail = update_page::warning(ui.get_recording(), ui.get_capturing());
    let page = ui.global::<Settings>();
    ask(
        &page,
        Question::Update,
        "Install the update now?",
        detail,
        "Install",
    );
}

/// Whether this is so for the shortcuts that are shown.
fn shortcuts_are(test: fn(&Hotkeys) -> bool) -> bool {
    STATE.with_borrow(|state| state.config.as_ref().is_some_and(|c| test(&c.hotkeys)))
}

/// Resets the page that is open, after a question unless nothing the user chose would be lost.
fn ask_reset(ui: &App) {
    let page = ui.global::<Settings>();
    let open = ui.get_page();
    let possible = page.get_resettable().row_data(open as usize);
    if !page.get_editable() || possible != Some(true) {
        return;
    }
    page.set_capturing(0);
    if open == SHORTCUTS_PAGE && !shortcuts_are(reset_loses_keys) {
        return reset(ui, false);
    }
    let name = match open {
        GAMES_PAGE => page.get_game().name,
        _ => page_name(open).into(),
    };
    let hooked = page.get_hook_with_anti_cheat();
    let detail = match open {
        CAPTURE_PAGE if hooked => {
            "The list of programs that never start replay is emptied too, and no game with anti-cheat uses the hook any more. The other pages stay as they are."
        }
        CAPTURE_PAGE => {
            "The list of programs that never start replay is emptied too. The other pages stay as they are."
        }
        AUDIO_PAGE => {
            "The microphone is recorded all the time again, and the devices are those of Windows."
        }
        SHORTCUTS_PAGE => "Your own keys are replaced, also that of push to talk.",
        GENERAL_PAGE if page.get_autostart() => "Latch no longer starts with Windows.",
        GAMES_PAGE => "The game stays in the list and follows the general settings again.",
        STORAGE_PAGE => {
            r"The folder goes back to Videos\Latch, without a limit. No file is moved or deleted."
        }
        MONITOR_PAGE if page.get_fps_access() != 0 => {
            "The approval of Windows for FPS in games without the hook stays, and so does the shortcut."
        }
        MONITOR_PAGE => "The shortcut stays as it is.",
        _ => "",
    };
    let question = format!("Reset {name} to defaults?");
    ask(&page, Question::Reset, &question, detail, "Reset");
}

fn answer(ui: &App, yes: bool) {
    let page = ui.global::<Settings>();
    let open = page.get_asking();
    page.set_asking(false);
    let asked = STATE.with_borrow_mut(|state| state.asked.take());
    // Needs no engine.
    if let (true, true, Some(Question::Update)) = (open, yes, &asked) {
        return update_page::install(ui);
    }
    if !open || !yes || !page.get_editable() {
        return;
    }
    match asked {
        Some(Question::Reset) => reset(ui, true),
        Some(Question::CtrlAltKeys) => use_ctrl_alt_keys(ui, true),
        Some(Question::AllowHook) => change(ui, |config| {
            allow_hook(config, true);
            Ok(())
        }),
        Some(Question::HookGame(game)) => change(ui, move |config| {
            if !config.allow_hook_with_anti_cheat {
                return Err("The hook in games with anti-cheat was switched off elsewhere.".into());
            }
            profile_mut(config, Some(&game))?.hook_despite_anti_cheat = true;
            Ok(())
        }),
        Some(Question::Update) | None => {}
    }
}

/// The settings shown may be older than those of the engine: the sidebar can change shortcuts too.
const KEYS_CHANGED: &str = "The shortcuts were changed elsewhere. Check them and try again.";

/// Resets the page that is open. `asked`: the user has agreed to lose own keys.
fn reset(ui: &App, asked: bool) {
    let page = ui.global::<Settings>();
    // What is being typed must not be stored afterwards.
    TYPING.with(Timer::stop);
    let game = STATE.with_borrow_mut(|state| {
        state.draft = None;
        state.game.clone()
    });
    let open = ui.get_page();
    if open == GENERAL_PAGE && page.get_autostart() {
        send(
            &ui.as_weak(),
            ControlCommand::SetAutostart { enabled: false },
        );
    }
    change(ui, move |config| {
        if open == SHORTCUTS_PAGE && !asked && reset_loses_keys(&config.hotkeys) {
            return Err(KEYS_CHANGED.into());
        }
        reset_page(config, open, game.as_deref())
    });
    page.set_resets(page.get_resets() + 1);
}

fn pick_ctrl_alt_keys(ui: &App) {
    let page = ui.global::<Settings>();
    if !page.get_editable() {
        return;
    }
    page.set_capturing(0);
    if !shortcuts_are(own_shortcuts) {
        return use_ctrl_alt_keys(ui, false);
    }
    let question = "Replace your own shortcuts?";
    let detail = "They become Ctrl+Alt shortcuts. Push to talk stays as it is.";
    ask(&page, Question::CtrlAltKeys, question, detail, "Replace");
}

fn use_ctrl_alt_keys(ui: &App, asked: bool) {
    change(ui, move |config| {
        if !asked && own_shortcuts(&config.hotkeys) {
            return Err(KEYS_CHANGED.into());
        }
        config.hotkeys = ctrl_alt_keys(&config.hotkeys);
        Ok(())
    });
}

fn choose_folder(ui: &App) {
    let weak = ui.as_weak();
    let owner = app_window().map(|window| window.0 as isize);
    std::thread::spawn(move || {
        let chosen = library::pick_folder(owner);
        let _ = weak.upgrade_in_event_loop(move |ui| match chosen {
            Ok(Some(folder)) => set_folder(&ui, folder.to_string_lossy().into_owned()),
            Ok(None) => {}
            Err(error) => ui.set_notice(error.into()),
        });
    });
}

fn set_folder(ui: &App, folder: String) {
    change(ui, move |config| {
        config.output_directory = folder.clone();
        Ok(())
    });
}

fn capture_hotkey(ui: &App, text: &str, held: [bool; 4]) {
    let page = ui.global::<Settings>();
    let field = page.get_capturing();
    match pressed_keys(field, text, held) {
        Ok(None) => {}
        Err(problem) => page.set_key_problem(problem.into()),
        Ok(Some(keys)) => {
            page.set_capturing(0);
            change(ui, move |config| {
                let key = hotkey_mut(&mut config.hotkeys, field as usize - 1);
                *key.ok_or("unknown shortcut")? = keys.clone();
                Ok(())
            });
        }
    }
}

pub fn connect(ui: &App) {
    let page = ui.global::<Settings>();
    // Every row has its place from the start.
    page.set_numbers(model(vec![NumberSetting::default(); NUMBERS.len()]));
    let (least, most) = MonitorSetting::ALL
        .map(MonitorSetting::range)
        .into_iter()
        .unzip();
    page.set_monitor_least(model(least));
    page.set_monitor_most(model(most));
    /// Connects a callback to a function that gets the app first.
    macro_rules! on {
        ($page:ident.$event:ident, |$ui:ident $(, $argument:ident)*| $body:expr) => {{
            let weak = ui.as_weak();
            $page.$event(move |$($argument),*| {
                if let Some($ui) = weak.upgrade() {
                    let $ui = &$ui;
                    $body
                }
            });
        }};
    }
    on!(ui.on_navigate, |ui, page| navigate(ui, page));
    on!(ui.on_check_meters, |ui| check_meters(ui));
    on!(ui.on_capture_hotkey, |ui,
                               text,
                               control,
                               alt,
                               shift,
                               meta| {
        capture_hotkey(ui, &text, [control, alt, shift, meta])
    });
    on!(page.on_start_engine, |ui| {
        let weak = ui.as_weak();
        std::thread::spawn(move || start_engine(&weak));
    });
    on!(ui.on_start_engine, |ui| {
        Settings::get(ui).invoke_start_engine()
    });
    let weak = ui.as_weak();
    page.on_typed(move |field, text| {
        let ui = weak.upgrade();
        ui.map(|ui| typed(&ui, Field::at(field), text))
            .unwrap_or_default()
            .into()
    });
    on!(page.on_commit, |ui| commit(ui));
    on!(page.on_confirm, |ui| confirm(ui));
    on!(page.on_pick_number, |ui, field, index| {
        pick_number(ui, Field::at(field), index as usize)
    });
    on!(page.on_set_flag, |ui, flag, value| {
        change(ui, move |config| set_flag(config, flag, value))
    });
    on!(page.on_set_monitor, |ui, setting, value| {
        if let Some(&setting) = MonitorSetting::ALL.get(setting as usize) {
            set_monitor(ui, setting, value);
        }
    });
    on!(page.on_set_fps_access, |ui, allowed| set_fps_access(
        ui, allowed
    ));
    on!(page.on_set_hook_with_anti_cheat, |ui, allowed| {
        set_hook_with_anti_cheat(ui, allowed)
    });
    on!(page.on_set_game_hook, |ui, on| set_game_hook(ui, on));
    on!(page.on_set_mode, |ui, mode| set_mode(ui, mode));
    on!(page.on_pick_target, |ui, index| pick_target(
        ui,
        index as usize
    ));
    on!(page.on_open_game, |ui, index| {
        commit(ui);
        ui.global::<Settings>().set_asking(false);
        STATE.with_borrow_mut(|state| {
            let config = state.config.as_ref();
            let profile = config.and_then(|config| config.game_profiles.get(index as usize));
            state.game = profile.map(|profile| program_key(&profile.exe));
        });
        show(ui);
    });
    on!(page.on_close_game, |ui| {
        commit(ui);
        ui.global::<Settings>().set_asking(false);
        STATE.with_borrow_mut(|state| state.game = None);
        show(ui);
    });
    on!(page.on_add_game, |ui, name| add_game(ui, &name));
    on!(page.on_remove_game, |ui| remove_game(ui));
    on!(page.on_set_game_choice, |ui, field, choice| {
        let game = STATE.with_borrow(|state| state.game.clone());
        if let Some(&field) = ProfileField::ALL.get(field as usize) {
            change(ui, move |config| {
                set_profile_choice(profile_mut(config, game.as_deref())?, field, choice);
                Ok(())
            });
        }
    });
    on!(page.on_set_microphone_mode, |ui, mode| {
        change(ui, move |config| {
            set_microphone_mode(&mut config.audio, mode);
            Ok(())
        })
    });
    on!(page.on_pick_device, |ui, microphone, index| {
        pick_device(ui, microphone, index as usize)
    });
    on!(page.on_set_video_format, |ui, format| {
        change(ui, move |config| {
            config.video_codec = VIDEO_CODECS[format as usize];
            Ok(())
        })
    });
    on!(page.on_set_export_audio, |ui, choice| {
        change(ui, move |config| {
            config.export_audio = EXPORT_AUDIO[choice as usize];
            Ok(())
        })
    });
    on!(page.on_choose_folder, |ui| choose_folder(ui));
    on!(page.on_default_folder, |ui| set_folder(ui, String::new()));
    on!(page.on_set_appearance, |ui, theme, size| {
        change(ui, move |config| {
            config.appearance.theme = THEMES[theme as usize];
            config.appearance.size = SIZES[size as usize];
            Ok(())
        })
    });
    on!(page.on_set_notification_position, |ui, index| {
        change(ui, move |config| {
            config.notification_position = NotificationPosition::ALL[index as usize];
            Ok(())
        })
    });
    on!(page.on_set_notification_time, |ui, index| {
        change(ui, move |config| {
            config.notification_seconds = index as u32 + 1;
            Ok(())
        })
    });
    on!(page.on_pick_second_source, |ui, index| {
        pick_second_source(ui, index as usize)
    });
    on!(page.on_pick_sidebar_monitor, |ui, index| {
        pick_sidebar_monitor(ui, index as usize)
    });
    on!(page.on_set_autostart, |ui, enabled| {
        send(&ui.as_weak(), ControlCommand::SetAutostart { enabled })
    });
    on!(page.on_ask_reset, |ui| ask_reset(ui));
    on!(page.on_use_ctrl_alt_keys, |ui| pick_ctrl_alt_keys(ui));
    on!(page.on_answer, |ui, yes| answer(ui, yes));
    on!(page.on_search, |ui, query| {
        commit(ui);
        let page = ui.global::<Settings>();
        let games: Vec<GameRow> = page.get_games().iter().collect();
        let one_target = matches!(page.get_mode(), 1 | 3);
        page.set_results(model(find(&query, &games, one_target)));
    });
    on!(page.on_open_result, |ui, index| open_result(
        ui,
        index as usize
    ));
}

/// Nothing is being stored or read.
#[cfg(test)]
pub(crate) fn idle() -> bool {
    STATE.with_borrow(|state| !state.busy && state.jobs.is_empty())
}

/// Shows these settings as if an engine had told them.
#[cfg(test)]
pub(crate) fn pretend(ui: &App, config: EngineConfig) {
    STATE.with_borrow_mut(|state| state.config = Some(config));
    let page = ui.global::<Settings>();
    page.set_online(true);
    show(ui);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The names of the rows on the pages, without those of a single game.
    fn rows() -> Vec<String> {
        let text = include_str!("../ui/settings.slint");
        let from = text.find("component CapturePage").unwrap();
        let game = text.find("component GamePage").unwrap();
        let after = text.find("component AudioPage").unwrap();
        let end = text.find("component Result ").unwrap();
        let quoted = |text: &str, label: &str| {
            let start = text.find(label)? + label.len();
            Some(text[start..].split('"').next()?.to_owned())
        };
        [&text[from..game], &text[after..end]]
            .iter()
            .flat_map(|part| part.split("Row {").skip(1))
            .filter_map(|row| quoted(row, "key: \"").or_else(|| quoted(row, "name: \"")))
            // The same setting is on the Shortcuts page.
            .filter(|name| name != "Push to talk key")
            .collect()
    }

    #[test]
    fn the_search_knows_every_row() {
        let mut rows = rows();
        assert!(rows.len() > 30, "{rows:?}");
        let mut known: Vec<&str> = INDEX.iter().map(|entry| entry.key).collect();
        rows.sort();
        known.sort();
        assert_eq!(rows, known);
        for entry in INDEX {
            let text = include_str!("../ui/settings.slint");
            assert!(text.contains(entry.explanation), "{}", entry.explanation);
        }
    }

    #[test]
    fn a_search_needs_every_word_and_puts_names_first() {
        let names = |query: &str| -> Vec<String> {
            let games = [GameRow {
                name: "valheim".into(),
                exe: "valheim.exe".into(),
                detail: "valheim.exe".into(),
                ..Default::default()
            }];
            let found = find(query, &games, false);
            found.iter().map(|found| found.name.to_string()).collect()
        };
        assert_eq!(names("OLED"), ["Theme"]);
        assert_eq!(names("memory")[..2], ["Memory needed", "Memory limit"]);
        assert_eq!(names("microphone device"), ["Device"]);
        assert_eq!(names("valheim"), ["valheim"]);
        assert!(!names("window display").contains(&"Window or display".into()));
        assert!(names("  ").is_empty() && names("theme nonsense").is_empty());
    }

    #[test]
    fn numbers_are_checked_before_they_are_stored() {
        for (field, good, bad) in [
            (Field::Bitrate, [" 1", "200"], ["0", "201"]),
            (Field::Length, ["1", "3600"], ["0", "2.5"]),
            (Field::GameMemory, ["16", "4096"], ["15", ""]),
            (Field::Limit, ["0", "5"], ["4", "-1"]),
        ] {
            assert!(
                good.iter().all(|text| field.parse(text).is_ok()),
                "{field:?}"
            );
            assert!(
                bad.iter().all(|text| field.parse(text).is_err()),
                "{field:?}"
            );
        }
    }

    #[test]
    fn numbers_of_a_game_leave_the_general_ones_alone() {
        let mut config = EngineConfig::default();
        let set = |config: &mut EngineConfig, value| {
            Field::GameMemory.set(config, Some("valheim"), value)
        };
        assert!(set(&mut config, Some(512)).is_err());
        config.game_profiles.push(GameProfile {
            exe: "Valheim.exe".into(),
            ..Default::default()
        });
        set(&mut config, Some(512)).unwrap();
        assert_eq!(config.game_profiles[0].replay_memory_bytes, Some(512 << 20));
        assert_eq!(config.replay, Default::default());
        set(&mut config, None).unwrap();
        assert_eq!(config.game_profiles[0].replay_memory_bytes, None);
    }

    /// Every setting differs from its default. A new one fails to compile here until it is added.
    fn all_changed() -> EngineConfig {
        let config = EngineConfig {
            output_directory: r"D:\Videos".into(),
            recording_includes_replay: true,
            notifications: false,
            overlay_notifications: false,
            notification_types: latch_shared::NotificationTypes {
                problems: false,
                ..Default::default()
            },
            notification_position: NotificationPosition::BottomLeft,
            notification_seconds: 7,
            overlay_sidebar: true,
            sidebar_side: SidebarSide::Right,
            sidebar_monitor: latch_shared::SidebarMonitor::Mouse,
            monitor: MonitorConfig {
                view: latch_shared::MonitorView::Panel,
                detail: latch_shared::MonitorDetail::Full,
                graph: false,
                position: latch_shared::ScreenPosition::TopRight,
                text_size: 16,
                contrast: 70,
                background: 40,
                visible_to_capture: true,
                fps_without_hook: true,
                draw_in_game: false,
            },
            status_indicators: latch_shared::StatusIndicators {
                recording: true,
                replay: true,
                microphone: true,
                position: latch_shared::ScreenPosition::BottomLeft,
            },
            allow_hook_with_anti_cheat: true,
            vulkan_layer: true,
            auto_capture: false,
            auto_capture_ignore: vec!["obs64".into()],
            storage_limit_gb: 50,
            bitrate_mbps: 80,
            video_codec: VideoCodec::Av1,
            hdr_recording: true,
            capture_target: CaptureTarget::Foreground,
            source_switch: latch_shared::SourceSwitch {
                second: SecondSource::Display {
                    name: "HERE".into(),
                },
                return_with_game: true,
                keep_after_game: true,
            },
            replay: latch_shared::ReplayProfile {
                mode: latch_shared::ReplayMode::Hybrid,
                duration_seconds: 30,
                memory_bytes: 512 << 20,
            },
            audio: latch_shared::AudioProfile {
                system: false,
                microphone: true,
                system_device: Some("Game".into()),
                microphone_device: Some("Headset".into()),
                microphone_mode: latch_shared::MicrophoneMode::PushToTalk,
                tracks: AudioTracks::Mixed,
            },
            export_audio: ExportAudio::Merge,
            appearance: Appearance {
                theme: latch_shared::Theme::Oled,
                size: InterfaceSize::Roomy,
                hover_preview: false,
                relative_times: true,
                storage_ring: true,
            },
            start_engine_with_app: false,
            check_for_updates: false,
            hotkeys: Hotkeys {
                push_to_talk: "Mouse4".into(),
                ..Hotkeys::ctrl_alt()
            },
            game_profiles: ["Hades2.exe", "Valheim.exe"]
                .map(|exe| GameProfile {
                    exe: exe.into(),
                    auto_capture: Some(true),
                    capture: Some(latch_shared::GameCapture::Wgc),
                    hook_despite_anti_cheat: true,
                    bitrate_mbps: Some(50),
                    replay_seconds: Some(60),
                    replay_memory_bytes: Some(512 << 20),
                    system_audio: Some(false),
                    microphone: Some(false),
                    microphone_mode: Some(latch_shared::MicrophoneMode::PushToTalk),
                    audio_tracks: Some(AudioTracks::Mixed),
                })
                .into(),
        };
        config.validate().unwrap();
        config
    }

    /// The top-level settings that differ.
    fn differing(one: &EngineConfig, other: &EngineConfig) -> Vec<String> {
        let [one, other] = [one, other].map(|config| serde_json::to_value(config).unwrap());
        let settings = one.as_object().unwrap().iter();
        let differ = settings.filter(|(name, value)| other[name.as_str()] != **value);
        differ.map(|(name, _)| name.clone()).collect()
    }

    #[test]
    fn a_reset_changes_only_its_page_and_all_of_them_reach_everything() {
        let changed = all_changed();
        let default = EngineConfig::default();
        assert_eq!(
            differing(&changed, &default).len(),
            serde_json::to_value(&default)
                .unwrap()
                .as_object()
                .unwrap()
                .len()
        );
        let mut all = changed.clone();
        for (page, mut settings) in [
            (
                CAPTURE_PAGE,
                vec![
                    "bitrate_mbps",
                    "video_codec",
                    "hdr_recording",
                    "replay",
                    "recording_includes_replay",
                    "capture_target",
                    "source_switch",
                    "auto_capture",
                    "auto_capture_ignore",
                    "vulkan_layer",
                    "allow_hook_with_anti_cheat",
                    // No game keeps the hook despite anti-cheat.
                    "game_profiles",
                ],
            ),
            (AUDIO_PAGE, vec!["audio", "export_audio"]),
            (SHORTCUTS_PAGE, vec!["hotkeys"]),
            (
                GENERAL_PAGE,
                vec![
                    "overlay_sidebar",
                    "sidebar_side",
                    "sidebar_monitor",
                    "start_engine_with_app",
                    "check_for_updates",
                ],
            ),
            (APPEARANCE_PAGE, vec!["appearance"]),
            (MONITOR_PAGE, vec!["monitor", "status_indicators"]),
            (
                NOTIFICATIONS_PAGE,
                vec![
                    "notifications",
                    "overlay_notifications",
                    "notification_types",
                    "notification_position",
                    "notification_seconds",
                ],
            ),
            (STORAGE_PAGE, vec!["output_directory", "storage_limit_gb"]),
        ] {
            let mut one = changed.clone();
            assert!(resettable(&one, page, None, false), "{page}");
            reset_page(&mut one, page, None).unwrap();
            assert!(!resettable(&one, page, None, false), "{page}");
            let mut found = differing(&one, &changed);
            found.sort();
            settings.sort();
            assert_eq!(found, settings, "{page}");
            reset_page(&mut all, page, None).unwrap();
        }
        let mut profiles = changed.game_profiles.clone();
        for profile in &mut profiles {
            profile.hook_despite_anti_cheat = false;
        }
        assert_eq!(all.game_profiles, profiles);
        all.game_profiles.clear();
        assert_eq!(all, default);
        assert!(resettable(&default, GENERAL_PAGE, None, true));
        assert!(!resettable(&default, CAPTURE_PAGE, None, true));
    }

    #[test]
    fn every_notification_switch_has_a_flag_of_its_own() {
        for (flag, group) in (20..).zip(NotificationGroup::ALL) {
            let mut config = EngineConfig::default();
            set_flag(&mut config, flag, false).unwrap();
            let types = config.notification_types;
            for other in NotificationGroup::ALL {
                assert_eq!(types.shows(other), other != group, "{flag}");
            }
        }
        assert!(set_flag(&mut EngineConfig::default(), 27, false).is_err());
    }

    #[test]
    fn every_monitor_switch_has_a_flag_of_its_own() {
        let switches = |config: &EngineConfig| {
            let (monitor, marks) = (&config.monitor, &config.status_indicators);
            [
                monitor.graph,
                monitor.visible_to_capture,
                monitor.draw_in_game,
                marks.recording,
                marks.replay,
                marks.microphone,
                monitor.fps_without_hook,
            ]
        };
        for at in 0..7 {
            let mut config = EngineConfig::default();
            let mut expected = switches(&config);
            expected[at] = !expected[at];
            set_flag(&mut config, 30 + at as i32, expected[at]).unwrap();
            assert_eq!(switches(&config), expected, "{at}");
        }
    }

    #[test]
    fn the_view_waits_for_the_answer_to_an_own_change() {
        use latch_shared::MonitorView;
        let mut state = State {
            config: Some(EngineConfig::default()),
            confirmed: Some(EngineConfig::default()),
            busy: true,
            ..Default::default()
        };
        state.view.tell(Some(MonitorView::Bar));
        assert!(!state.follow_view(), "the answer replaces the settings");
        state.busy = false;
        assert!(state.follow_view());
        // Also where a refused change goes back to.
        state.restore();
        assert_eq!(state.config.unwrap().monitor.view, MonitorView::Bar);
    }

    #[test]
    fn the_hook_despite_anti_cheat_needs_both_switches() {
        let mut config = EngineConfig::default();
        config.game_profiles.push(GameProfile {
            exe: "Ironvale.exe".into(),
            hook_despite_anti_cheat: true,
            ..Default::default()
        });
        assert_eq!(game_row(&config.game_profiles[0], false).warning, "");
        // The general switch enables no game, and off it ends it for all.
        allow_hook(&mut config, true);
        assert!(!config.game_profiles[0].hook_despite_anti_cheat);
        assert!(hook_games(&config.game_profiles).starts_with("No game uses it yet."));
        config.game_profiles[0].hook_despite_anti_cheat = true;
        allow_hook(&mut config, true);
        let profile = &config.game_profiles[0];
        assert!(profile.hook_despite_anti_cheat, "it was on already");
        assert!(hook_games(&config.game_profiles).starts_with("On for Ironvale."));
        let row = game_row(profile, true);
        assert_eq!(row.detail, "Ironvale.exe");
        assert_eq!(row.warning, "Hook used despite anti-cheat");
        allow_hook(&mut config, false);
        assert!(!config.game_profiles[0].hook_despite_anti_cheat);
    }

    #[test]
    fn the_hook_switch_of_a_game_needs_anti_cheat_that_was_found() {
        let mut profile = GameProfile {
            exe: "Ironvale.exe".into(),
            ..Default::default()
        };
        let protected = |evidence: AntiCheat| {
            [ProtectedProgram {
                exe: "ironvale".into(),
                evidence: evidence.to_string(),
            }]
        };
        let none = hook_setting(&profile, &[], true);
        assert!(!none.possible && none.explanation.starts_with("No anti-cheat was found"));
        for (evidence, text) in [
            (
                AntiCheat::KnownGame,
                "This game is known to have anti-cheat.",
            ),
            (
                AntiCheat::Module("easyanticheat_x64.dll".into()),
                "Anti-cheat found in the running game: easyanticheat_x64.dll.",
            ),
            (
                AntiCheat::File(r"D:\Games\Ironvale\EasyAntiCheat".into()),
                "Anti-cheat found in the game's folder: EasyAntiCheat.",
            ),
        ] {
            let found = hook_setting(&profile, &protected(evidence), true);
            assert!(found.possible && !found.on);
            assert_eq!(found.explanation, text);
        }
        // After a restart of the engine nothing is known, but it can still be switched off.
        profile.hook_despite_anti_cheat = true;
        let on = hook_setting(&profile, &[], true);
        assert!(on.possible && on.used && on.warning.contains("banned"));
        profile.capture = Some(latch_shared::GameCapture::Wgc);
        let unused = hook_setting(&profile, &[], true);
        assert!(unused.on && !unused.used && unused.warning.starts_with("Not used"));
    }

    #[test]
    fn a_chosen_monitor_is_missing_only_when_the_monitors_are_known() {
        let chosen = SidebarMonitor::Display {
            name: "GONE".into(),
        };
        let unknown = monitor_view(&chosen, &[]);
        assert_eq!(unknown.labels[unknown.index], "Chosen display");
        assert_eq!(unknown.values[unknown.index], chosen);
        let other = MonitorInfo {
            index: 0,
            name: "HERE".into(),
            width: 1920,
            height: 1080,
            primary: true,
        };
        let known = monitor_view(&chosen, &[other]);
        assert!(known.labels[known.index].ends_with("(not connected)"));
    }

    #[test]
    fn a_reset_game_stays_in_its_place() {
        let changed = all_changed();
        let mut config = changed.clone();
        assert!(!resettable(&config, GAMES_PAGE, None, false));
        assert!(reset_page(&mut config, GAMES_PAGE, Some("other")).is_err());
        reset_page(&mut config, GAMES_PAGE, Some("valheim")).unwrap();
        assert!(!resettable(&config, GAMES_PAGE, Some("valheim"), false));
        assert_eq!(differing(&config, &changed), ["game_profiles"]);
        assert_eq!(config.game_profiles[0], changed.game_profiles[0]);
        let bare = GameProfile {
            exe: "Valheim.exe".into(),
            ..Default::default()
        };
        assert_eq!(config.game_profiles[1..], [bare]);
    }

    #[test]
    fn the_ctrl_alt_keys_leave_push_to_talk_alone() {
        let own = Hotkeys {
            screenshot: "F9".into(),
            push_to_talk: "Mouse4".into(),
            open_popup: "F8".into(),
            switch_source: "F7".into(),
            ..Hotkeys::default()
        };
        let mut keys = ctrl_alt_keys(&own);
        assert_ne!(keys, own);
        assert_eq!((&*keys.push_to_talk, &*keys.open_popup), ("Mouse4", "F8"));
        assert_eq!(keys.switch_source, "F7");
        assert_eq!(keys.toggle_monitor, "Ctrl+Alt+M");
        let without = Hotkeys {
            toggle_monitor: String::new(),
            ..own.clone()
        };
        assert_eq!(ctrl_alt_keys(&without).toggle_monitor, "", "taken away");
        // Recognised as the preset, until one of its keys changes.
        assert_eq!(ctrl_alt_keys(&keys), keys);
        keys.screenshot = "F9".into();
        assert_ne!(ctrl_alt_keys(&keys), keys);
    }

    #[test]
    fn only_the_optional_shortcuts_can_be_without_keys() {
        let none = [false; 4];
        for field in [OPEN_POPUP, SWITCH_SOURCE, TOGGLE_MONITOR] {
            assert_eq!(pressed_keys(field, "\u{7f}", none), Ok(Some(String::new())));
        }
        let mut keys = Hotkeys::default();
        *hotkey_mut(&mut keys, SWITCH_SOURCE as usize - 1).unwrap() = "F7".into();
        assert_eq!(keys.switch_source, "F7");
        *hotkey_mut(&mut keys, TOGGLE_MONITOR as usize - 1).unwrap() = "Alt+R".into();
        assert_eq!(keys.toggle_monitor, "Alt+R");
        assert_eq!(HOTKEY_NAMES.len(), TOGGLE_MONITOR as usize);
        assert!(reset_loses_keys(&keys) && !own_shortcuts(&keys));
        let same = ["F7", "F1", "F2", "F3", "F4", "F5", "F6", "F7"].map(String::from);
        assert!(hotkey_warnings(&same, false)[7].contains(HOTKEY_NAMES[0]));
        assert!(pressed_keys(1, "\u{7f}", none).is_err());
    }

    #[test]
    fn only_keys_the_user_chose_need_a_question() {
        let latch = Hotkeys::default();
        let ctrl_alt = Hotkeys::ctrl_alt();
        let own = Hotkeys {
            screenshot: "F9".into(),
            ..latch.clone()
        };
        let own_monitor = Hotkeys {
            toggle_monitor: "F9".into(),
            ..latch.clone()
        };
        // Settings from before the performance monitor.
        let older = Hotkeys {
            toggle_monitor: latch.toggle_monitor.clone(),
            ..ctrl_alt.clone()
        };
        let without = Hotkeys {
            toggle_monitor: String::new(),
            ..latch.clone()
        };
        assert!(!own_shortcuts(&without) && reset_loses_keys(&without));
        for (keys, own) in [
            (latch, false),
            (ctrl_alt, false),
            (older, false),
            (own, true),
            (own_monitor, true),
        ] {
            assert_eq!(own_shortcuts(&keys), own, "{keys:?}");
            assert_eq!(reset_loses_keys(&keys), own, "{keys:?}");
            let talk = Hotkeys {
                push_to_talk: "Mouse4".into(),
                ..keys
            };
            // Only a reset touches push to talk.
            assert_eq!(own_shortcuts(&talk), own, "{talk:?}");
            assert!(reset_loses_keys(&talk), "{talk:?}");
        }
    }

    #[test]
    fn the_need_for_memory_is_explained() {
        let mut config = EngineConfig::default();
        assert_eq!(memory_need(&config), ("about 450 MB".into(), String::new()));
        config.bitrate_mbps = 50;
        config.replay.duration_seconds = 300;
        let (needed, warning) = memory_need(&config);
        assert_eq!(needed, "about 1.9 GB");
        assert_eq!(
            warning,
            "Over the 1 GB limit: only about 2 min 51 s is kept."
        );
    }

    #[test]
    fn a_game_is_described_by_what_differs() {
        let mut profile = GameProfile {
            exe: "valheim.exe".into(),
            ..Default::default()
        };
        assert_eq!(
            game_row(&profile, false).detail,
            "valheim.exe · same as everywhere"
        );
        profile.bitrate_mbps = Some(50);
        profile.replay_seconds = Some(300);
        set_profile_choice(&mut profile, ProfileField::Microphone, 3);
        assert_eq!(
            profile_summary(&profile),
            "50 Mbps, replay 5 min, microphone off"
        );
        let known = [profile];
        assert_eq!(new_program(" hades2 ", &known), Ok("hades2.exe".into()));
        for bad in ["", ".exe", r"C:\a.exe", "VALHEIM"] {
            assert!(new_program(bad, &known).is_err(), "{bad}");
        }
    }

    #[test]
    fn shortcuts_are_checked_while_they_are_pressed() {
        let none = [false; 4];
        let ctrl = [true, false, false, false];
        assert_eq!(pressed_keys(1, "\u{11}", ctrl), Ok(None));
        assert_eq!(pressed_keys(1, "s", ctrl), Ok(Some("Ctrl+S".into())));
        assert!(pressed_keys(1, "s", none).is_err());
        assert!(pressed_keys(1, " ", ctrl).is_err());
        assert_eq!(pressed_keys(6, "v", none), Ok(Some("V".into())));
        assert_eq!(pressed_keys(6, "Mouse4", none), Ok(Some("Mouse4".into())));
        assert!(pressed_keys(1, "Mouse4", none).is_err());
        let keys = ["Ctrl+Alt+S", "F9", "alt+ctrl+s"].map(String::from);
        let warnings = hotkey_warnings(&keys, false);
        assert!(warnings[0].contains(HOTKEY_NAMES[2]) && warnings[1].is_empty());
        assert!(warnings[2].contains(HOTKEY_NAMES[0]));
        let keys = ["F1", "F2", "F3", "F2", "F4", "F1"].map(String::from);
        let warnings = hotkey_warnings(&keys, false);
        assert!(warnings[1].is_empty() && warnings[3].is_empty());
        assert!(warnings[0].ends_with("Both will react."), "{warnings:?}");
        assert!(!hotkey_warnings(&keys, true)[1].is_empty());
    }
}
