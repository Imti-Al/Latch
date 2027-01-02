//! Focused, process-per-open in-game sidebar. It is only an IPC client: closing it cannot stop
//! capture, recording or replay, and a closed sidebar leaves no renderer or subscription behind.
//!
//! shortcut: taking focus can minimise an exclusive-fullscreen game; document and benchmark that
//! case before enabling the sidebar by default.

#![windows_subsystem = "windows"]

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use latch_shared::{
    Appearance, AudioDeviceInfo, AudioProfile, AudioTracks, CaptureSources, CaptureTarget,
    ControlCommand, ControlRequest, DeviceView, EngineConfig, EngineEvent, EngineStatus,
    MIN_STORAGE_LIMIT_GB, MeterFeed, MeterLevel, MonitorInfo, MonitorSetting, MonitorViewFollower,
    NotificationGroup, NotificationPosition, QUALITY_PRESETS, SecondSource, SidebarMonitor,
    SidebarSide, TargetView, Topic, VIDEO_CODECS, captured_hotkey, clears_hotkey, clock,
    device_view, edit_config, fetch_audio_devices, fetch_config, format_warning, microphone_mode,
    overrides_note, request, saved_note, second_source_view, set_microphone_mode, set_mixed_tracks,
    sidebar_monitor_view, source_level, stored_config, subscribe, switch_view, target_view,
    update_video,
};
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel, Weak};
use windows::Win32::Foundation::{HWND, LPARAM, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Dwm::{
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND, DwmSetWindowAttribute,
};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MonitorFromPoint, MonitorFromWindow,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::UI::Accessibility::{HWINEVENTHOOK, SetWinEventHook};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, GetDpiForWindow,
    MDT_EFFECTIVE_DPI, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, INPUT, INPUT_MOUSE, SendInput, VK_LBUTTON, VK_MBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::Shell::{
    FOLDERID_Videos, KF_FLAG_DEFAULT, SHGetKnownFolderPath, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ClipCursor, EVENT_SYSTEM_FOREGROUND, FindWindowW, GWL_EXSTYLE, GetForegroundWindow,
    GetWindowLongPtrW, GetWindowRect, HWND_TOPMOST, IsIconic, IsWindow, PostMessageW, SW_HIDE,
    SW_SHOWNA, SW_SHOWNORMAL, SWP_NOACTIVATE, SetForegroundWindow, SetWindowLongPtrW, SetWindowPos,
    ShowWindow, WINEVENT_OUTOFCONTEXT, WM_CLOSE, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
};
use windows::core::{HSTRING, PCWSTR, w};

slint::include_modules!();

static SIDEBAR: AtomicIsize = AtomicIsize::new(0);
static WAS_ACTIVE: AtomicBool = AtomicBool::new(false);
/// The window that had the foreground before the sidebar, to give it back on closing.
static PREVIOUS: AtomicIsize = AtomicIsize::new(0);
static CLOSING: AtomicBool = AtomicBool::new(false);

/// The shortcut rows that are treated differently, counted from 1.
const PUSH_TO_TALK: i32 = 6;
const OPEN_POPUP: i32 = 7;
const SWITCH_SOURCE: i32 = 8;
const TOGGLE_MONITOR: i32 = 9;

/// An edit reads the settings, changes them and writes them back: never two at once.
static EDITING: Mutex<()> = Mutex::new(());

type Slid = [Option<i32>; MonitorSetting::ALL.len()];

thread_local! {
    static DEVICES: RefCell<Vec<AudioDeviceInfo>> = const { RefCell::new(Vec::new()) };
    static AUDIO: RefCell<AudioProfile> = RefCell::default();
    static METERS: RefCell<MeterFeed> = RefCell::default();
    /// What the text fields were last filled with; order of `TEXTS`.
    static LOADED: RefCell<[SharedString; 5]> = RefCell::default();
    /// The last settings and status, for what depends on both.
    static CONFIG: RefCell<Option<EngineConfig>> = const { RefCell::new(None) };
    static STATUS: RefCell<Option<EngineStatus>> = const { RefCell::new(None) };
    /// The settings may be asked for once more when that failed.
    static RETRY: Cell<bool> = const { Cell::new(false) };
    static SIDE: Cell<SidebarSide> = const { Cell::new(SidebarSide::Left) };
    /// The monitor it is docked at; none until it is placed.
    static MONITOR: Cell<Option<Rect>> = const { Cell::new(None) };
    /// The stored choices of the notification pickers: position and seconds, as indices.
    static PICKED: Cell<(i32, i32)> = const { Cell::new((0, 0)) };
    /// The displays as last listed; empty until then.
    static DISPLAYS: RefCell<Vec<MonitorInfo>> = RefCell::default();
    /// The stored choice of the monitor picker, and the settings behind the entries it shows.
    static OPENS_ON: RefCell<(SidebarMonitor, Vec<SidebarMonitor>)> = RefCell::default();
    /// Windows and displays for the second source; none until they are listed.
    static SOURCES: RefCell<Option<CaptureSources>> = const { RefCell::new(None) };
    /// The settings behind the entries of the second source picker.
    static SECONDS: RefCell<Vec<SecondSource>> = RefCell::default();
    static VIEW: RefCell<MonitorViewFollower> = RefCell::default();
    /// Values of the monitor's sliders that the engine does not have yet.
    static SLID: Cell<Slid> = const { Cell::new([None; MonitorSetting::ALL.len()]) };
    /// Some of them are being stored.
    static SLIDING: Cell<bool> = const { Cell::new(false) };
}

type Rect = (i32, i32, i32, i32);

#[derive(Default)]
struct Choices {
    windows: Vec<String>,
    /// None until the engine has listed them.
    sources: Option<CaptureSources>,
}

type Text = (fn(&Sidebar) -> SharedString, fn(&Sidebar, SharedString));

/// The text fields: what is typed there is stored only when it is applied.
const TEXTS: [Text; 5] = [
    (Sidebar::get_bitrate_text, Sidebar::set_bitrate_text),
    (
        Sidebar::get_replay_seconds_text,
        Sidebar::set_replay_seconds_text,
    ),
    (
        Sidebar::get_replay_memory_text,
        Sidebar::set_replay_memory_text,
    ),
    (Sidebar::get_output_directory, Sidebar::set_output_directory),
    (
        Sidebar::get_storage_limit_text,
        Sidebar::set_storage_limit_text,
    ),
];

fn page_title(page: i32) -> &'static str {
    match page {
        1 => "Settings",
        2 => "Shortcuts",
        4 => "General",
        5 => "Audio",
        6 => "Quality and replay",
        7 => "Storage",
        8 => "Capture",
        9 => "Notifications",
        10 => "Monitor",
        _ => "Latch",
    }
}

/// The program that is captured and what happens to it, in the words of the app.
fn state_labels(status: &EngineStatus) -> (String, String) {
    if !status.capturing {
        let target = status.capture_target.label();
        return ("Not capturing".into(), format!("Waiting for: {target}"));
    }
    let program = status.executable.as_deref().unwrap_or("Display");
    let detail = match (status.recording, status.replay_enabled) {
        (true, _) => format!("Recording, {}", clock(status.recording_seconds)),
        (_, true) => format!("Replay on, last {}", clock(status.retained_seconds)),
        _ => "Capturing, replay off".into(),
    };
    (
        program.strip_suffix(".exe").unwrap_or(program).into(),
        detail,
    )
}

/// How the target is shown; what is open is not known before the engine has listed it.
fn capture_target_view(target: &CaptureTarget, sources: Option<&CaptureSources>) -> TargetView {
    let mut view = target_view(target, sources.unwrap_or(&CaptureSources::default()));
    if sources.is_none() && !view.labels.is_empty() {
        view.labels = vec![target.label()];
        view.index = 0;
        view.note = "Looking for windows and displays...".into();
        view.warn = false;
    }
    view
}

/// The warning about the format and the note about a game's own settings, both from the last
/// settings and status.
fn show_notes(ui: &Sidebar) {
    CONFIG.with_borrow(|config| {
        STATUS.with_borrow(|status| {
            let (mut warning, mut note, mut microphone) = (String::new(), String::new(), false);
            if let (Some(config), Some(status)) = (config, status) {
                let running = status.video_codec.map(|codec| (codec, status.hdr));
                warning = format_warning(config.video_codec, config.hdr_recording, running);
                note = overrides_note(config, status);
                let profile = status
                    .executable
                    .as_deref()
                    .and_then(|program| config.game_profile(program));
                microphone = !note.is_empty()
                    && profile
                        .is_some_and(|p| p.microphone.is_some() || p.microphone_mode.is_some());
            }
            ui.set_format_warning(warning.into());
            ui.set_overrides(note.into());
            ui.set_microphone_overridden(microphone);
        });
    });
}

fn show(ui: &Sidebar, status: Option<EngineStatus>, choices: &Mutex<Choices>) {
    STATUS.set(status.clone());
    let view = status.as_ref().and_then(|status| status.monitor_view);
    VIEW.with_borrow_mut(|follower| follower.tell(view));
    follow_view(ui);
    show_notes(ui);
    let Some(s) = status else {
        ui.set_connection(Connection::Offline);
        ui.set_config_loaded(false);
        ui.set_hotkey_capture(0);
        // The page says it; what was refused before no longer matters.
        ui.set_notice("".into());
        ui.set_config_note("".into());
        return;
    };
    if ui.get_connection() != Connection::Online {
        RETRY.set(true);
        ui.set_connection(Connection::Online);
    }
    retry_config(ui);
    ui.set_capturing(s.capturing);
    ui.set_replay_on(s.capturing && s.replay_enabled);
    ui.set_can_save(s.capturing && s.retained_seconds > 0.0 && !s.save_in_progress);
    ui.set_recording(s.recording);
    let (headline, detail) = state_labels(&s);
    ui.set_headline(headline.into());
    ui.set_detail(detail.into());
    ui.set_problem(s.last_error.clone().unwrap_or_default().into());
    let switch = switch_view(&s);
    ui.set_switch_second(switch.as_ref().is_some_and(|view| view.second));
    ui.set_switch_note(switch.as_ref().map_or("", |view| view.note.as_str()).into());
    ui.set_switch_action(switch.map_or("", |view| view.action).into());

    let Ok(mut choices) = choices.lock() else {
        return;
    };
    let view = capture_target_view(&s.capture_target, choices.sources.as_ref());
    choices.windows = choices
        .sources
        .iter()
        .flat_map(|sources| &sources.windows)
        .map(|w| w.exe.clone())
        .collect();
    ui.set_mode(view.mode);
    let note = if s.capturing {
        format!(
            "Applies the next time capture starts. Now capturing {}.",
            s.captured().unwrap_or("?")
        )
    } else {
        view.note
    };
    ui.set_target_note(note.into());
    ui.set_target_warn(view.warn);
    let current: Vec<SharedString> = ui.get_picker_model().iter().collect();
    if current
        .iter()
        .map(|s| s.as_str())
        .ne(view.labels.iter().map(String::as_str))
    {
        ui.set_picker_model(ModelRc::new(VecModel::from(
            view.labels
                .iter()
                .map(|l| l.as_str().into())
                .collect::<Vec<SharedString>>(),
        )));
    }
    ui.set_picker_index(view.index as i32);
}

fn current_devices(microphone: bool) -> DeviceView {
    AUDIO.with_borrow(|audio| {
        let configured = if microphone {
            &audio.microphone_device
        } else {
            &audio.system_device
        };
        DEVICES.with_borrow(|devices| device_view(configured.as_deref(), devices, microphone))
    })
}

fn show_devices(ui: &Sidebar) {
    let model = |view: &DeviceView| {
        let labels: Vec<SharedString> = view.labels.iter().map(SharedString::from).collect();
        ModelRc::new(VecModel::from(labels))
    };
    let (system, microphone) = (current_devices(false), current_devices(true));
    ui.set_system_devices(model(&system));
    ui.set_system_device(system.index as i32);
    ui.set_microphone_devices(model(&microphone));
    ui.set_microphone_device(microphone.index as i32);
}

fn show_monitors(ui: &Sidebar) {
    OPENS_ON.with_borrow_mut(|(configured, values)| {
        let mut view = DISPLAYS.with_borrow(|monitors| {
            let mut view = sidebar_monitor_view(configured, monitors);
            // Not called missing before the displays are listed.
            if monitors.is_empty() && matches!(configured, SidebarMonitor::Display { .. }) {
                view.labels[view.index] = "Chosen display".into();
            }
            view
        });
        let current: Vec<SharedString> = ui.get_monitor_model().iter().collect();
        if current
            .iter()
            .map(|s| s.as_str())
            .ne(view.labels.iter().map(String::as_str))
        {
            let labels: Vec<SharedString> = view.labels.drain(..).map(SharedString::from).collect();
            ui.set_monitor_model(ModelRc::new(VecModel::from(labels)));
        }
        ui.set_monitor_index(view.index as i32);
        *values = view.values;
    });
}

/// The second source picker, from the last settings and list of sources.
fn show_second(ui: &Sidebar) {
    let Some(second) =
        CONFIG.with_borrow(|config| config.as_ref().map(|c| c.source_switch.second.clone()))
    else {
        return;
    };
    let view = SOURCES.with_borrow(|sources| {
        let mut view = second_source_view(
            &second,
            sources.as_ref().unwrap_or(&CaptureSources::default()),
        );
        // Not called missing before the sources are listed.
        if sources.is_none() && view.missing {
            view.labels[view.index] = match &second {
                SecondSource::Window { exe } => exe.clone(),
                _ => "Chosen display".into(),
            };
            view.missing = false;
        }
        view
    });
    let current: Vec<SharedString> = ui.get_second_model().iter().collect();
    if current
        .iter()
        .map(|s| s.as_str())
        .ne(view.labels.iter().map(String::as_str))
    {
        let labels: Vec<SharedString> = view.labels.iter().map(SharedString::from).collect();
        ui.set_second_model(ModelRc::new(VecModel::from(labels)));
    }
    ui.set_second_index(view.index as i32);
    ui.set_second_missing(view.missing);
    SECONDS.set(view.values);
}

fn show_picked(ui: &Sidebar) {
    let (position, seconds) = PICKED.get();
    ui.set_notification_position(position);
    ui.set_notification_seconds(seconds);
}

/// The performance monitor, from the last settings and what its sliders were moved to since.
fn show_monitor(ui: &Sidebar) {
    CONFIG.with_borrow(|config| {
        let Some(config) = config else { return };
        let values: Vec<i32> = MonitorSetting::ALL
            .iter()
            .zip(SLID.get())
            .map(|(setting, slid)| slid.unwrap_or_else(|| setting.get(config)))
            .collect();
        ui.set_monitor(ModelRc::from(values.as_slice()));
        ui.set_monitor_detail(MonitorSetting::Detail.get(config));
        ui.set_monitor_graph(config.monitor.graph);
        ui.set_monitor_visible(config.monitor.visible_to_capture);
    });
}

/// Takes over the monitor's view from the status, unless an answer is still to come: it is done again then.
fn follow_view(ui: &Sidebar) {
    if ui.get_config_busy() || SLIDING.get() {
        return;
    }
    let changed = CONFIG.with_borrow_mut(|config| {
        let config = config.as_mut();
        config.is_some_and(|config| VIEW.with_borrow_mut(|view| view.follow(config)))
    });
    if changed {
        show_monitor(ui);
    }
}

/// Shows the value of a slider at once. While one is being stored, only the last one after it waits.
fn slide(ui: &Sidebar, place: usize, value: i32) {
    let mut slid = SLID.get();
    slid[place] = Some(value);
    SLID.set(slid);
    show_monitor(ui);
    if !SLIDING.get() {
        store_slid(ui);
    }
}

fn store_slid(ui: &Sidebar) {
    let slid = SLID.get();
    SLIDING.set(slid != Slid::default());
    if !SLIDING.get() {
        return;
    }
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let _editing = EDITING.lock();
        let outcome = edit_config(|config| {
            for (setting, value) in MonitorSetting::ALL.iter().zip(slid) {
                if let Some(value) = value {
                    setting.set(config, value);
                }
            }
            Ok(())
        });
        let _ = weak.upgrade_in_event_loop(move |ui| {
            match outcome {
                Ok((config, _)) => {
                    let mut newer = SLID.get();
                    for (newer, stored) in newer.iter_mut().zip(slid) {
                        newer.take_if(|newer| Some(*newer) == stored);
                    }
                    SLID.set(newer);
                    apply_config(&ui, &config);
                }
                Err(error) => {
                    SLID.set(Slid::default());
                    show_monitor(&ui);
                    ui.set_notice(error.into());
                }
            }
            store_slid(&ui);
            follow_view(&ui);
        });
    });
}

fn show_levels(ui: &Sidebar, levels: Option<Vec<MeterLevel>>) {
    let (bar, text) = source_level(levels.as_deref(), "system", ui.get_audio_system());
    ui.set_system_level(bar);
    ui.set_system_level_text(text.into());
    let (bar, text) = source_level(
        levels.as_deref(),
        "microphone",
        ui.get_microphone_mode() != 2,
    );
    ui.set_microphone_level(bar);
    ui.set_microphone_level_text(text.into());
}

/// Levels cost the engine work (it may open the devices), so they run only on the Audio page.
fn follow_levels(ui: &Sidebar, visible: bool) {
    METERS.with_borrow_mut(|meters| {
        if !visible {
            return meters.stop();
        }
        let weak = ui.as_weak();
        meters.start(move |levels| {
            weak.upgrade_in_event_loop(move |ui| show_levels(&ui, levels))
                .is_ok()
        });
    });
}

fn show_theme(ui: &Sidebar, appearance: Appearance) {
    let oled = appearance.theme == latch_shared::Theme::Oled;
    ui.global::<Theme>().set_oled(oled);
}

/// Moves it to the other edge when the setting has changed. Moving neither activates a window nor
/// raises a foreground event, so it does not count as focus loss.
fn show_side(ui: &Sidebar, side: SidebarSide) {
    ui.set_right_side(side == SidebarSide::Right);
    if SIDE.replace(side) == side {
        return;
    }
    if let Some(monitor) = MONITOR.get() {
        let window = HWND(SIDEBAR.load(Ordering::Relaxed) as *mut _);
        dock(window, monitor, unsafe { GetDpiForWindow(window) });
        log_dock(window);
    }
}

/// The size of an hour of recording: 450 MB for each Mbps.
fn per_hour(mbps: u32) -> String {
    let megabytes = f64::from(mbps) * 450.0;
    let size = if megabytes < 1000.0 {
        format!("{megabytes:.0} MB")
    } else {
        let gigabytes = format!("{:.1}", megabytes / 1000.0);
        format!("{} GB", gigabytes.trim_end_matches(".0"))
    };
    format!("{mbps} Mbps, about {size} per hour of recording.")
}

/// The quality preset and the format of the settings; no preset for another bitrate.
fn show_quality(ui: &Sidebar, config: &EngineConfig) {
    let preset = QUALITY_PRESETS
        .iter()
        .position(|mbps| *mbps == config.bitrate_mbps);
    ui.set_preset(preset.map_or(-1, |at| at as i32));
    ui.set_per_hour(per_hour(config.bitrate_mbps).into());
    let format = VIDEO_CODECS
        .iter()
        .position(|codec| *codec == config.video_codec);
    ui.set_format(format.unwrap_or(0) as i32);
}

/// The storage limit as typed; over the limit recordings are deleted, so nothing is guessed.
fn set_storage_limit(config: &mut EngineConfig, text: &str) -> Result<(), String> {
    config.storage_limit_gb = text
        .trim()
        .parse()
        .ok()
        .filter(|gb| *gb == 0 || (MIN_STORAGE_LIMIT_GB..=1_000_000).contains(gb))
        .ok_or_else(|| {
            format!("Storage limit: enter {MIN_STORAGE_LIMIT_GB} GB or more, or 0 for no limit.")
        })?;
    Ok(())
}

/// What was pressed for the shortcut `field`; an empty string leaves it without keys.
fn pressed_keys(
    field: i32,
    text: &str,
    [control, alt, shift, meta]: [bool; 4],
) -> Result<Option<String>, String> {
    if matches!(field, OPEN_POPUP | SWITCH_SOURCE | TOGGLE_MONITOR) && clears_hotkey(text) {
        return Ok(Some(String::new()));
    }
    captured_hotkey(text, control, alt, shift, meta, field == PUSH_TO_TALK)
}

/// Fills the text fields, but leaves what was typed and not applied yet.
fn show_texts(ui: &Sidebar, config: &EngineConfig) {
    let stored: [SharedString; 5] = [
        config.bitrate_mbps.to_string().into(),
        config.replay.duration_seconds.to_string().into(),
        (config.replay.memory_bytes / (1024 * 1024))
            .to_string()
            .into(),
        config.output_directory.as_str().into(),
        config.storage_limit_gb.to_string().into(),
    ];
    let loaded = LOADED.replace(stored.clone());
    for (((get, set), stored), loaded) in TEXTS.into_iter().zip(stored).zip(loaded) {
        let shown = get(ui);
        if shown == loaded || shown.trim() == stored.as_str() {
            set(ui, stored);
        }
    }
}

fn discard_typed(ui: &Sidebar) {
    for ((_, set), loaded) in TEXTS.into_iter().zip(LOADED.with_borrow(Clone::clone)) {
        set(ui, loaded);
    }
}

fn apply_config(ui: &Sidebar, config: &EngineConfig) {
    show_theme(ui, config.appearance);
    show_side(ui, config.sidebar_side);
    OPENS_ON.with_borrow_mut(|(configured, _)| configured.clone_from(&config.sidebar_monitor));
    show_monitors(ui);
    ui.set_notifications(config.notifications);
    ui.set_overlay_notifications(config.overlay_notifications);
    let shown = NotificationGroup::ALL.map(|group| config.notification_types.shows(group));
    ui.set_notification_types(ModelRc::from(shown));
    let position = NotificationPosition::ALL
        .iter()
        .position(|p| *p == config.notification_position);
    PICKED.set((
        position.unwrap_or_default() as i32,
        config.notification_seconds as i32 - 1,
    ));
    show_picked(ui);
    ui.set_recording_includes_replay(config.recording_includes_replay);
    ui.set_audio_system(config.audio.system);
    ui.set_audio_mixed(config.audio.tracks == AudioTracks::Mixed);
    AUDIO.set(config.audio.clone());
    show_devices(ui);
    show_texts(ui, config);
    show_quality(ui, config);
    CONFIG.set(Some(config.clone()));
    show_notes(ui);
    ui.set_return_with_game(config.source_switch.return_with_game);
    ui.set_keep_after_game(config.source_switch.keep_after_game);
    show_second(ui);
    show_monitor(ui);
    let keys = &config.hotkeys;
    let hotkeys = [
        &keys.save_replay,
        &keys.toggle_recording,
        &keys.toggle_replay,
        &keys.toggle_sidebar,
        &keys.screenshot,
        &keys.push_to_talk,
        &keys.open_popup,
        &keys.switch_source,
        &keys.toggle_monitor,
    ];
    ui.set_hotkeys(ModelRc::from(hotkeys.map(SharedString::from)));
    ui.set_microphone_mode(microphone_mode(&config.audio));
    ui.set_config_loaded(true);
}

fn refresh_config(weak: &Weak<Sidebar>) {
    if let Some(ui) = weak.upgrade() {
        if ui.get_config_busy() {
            return;
        }
        ui.set_config_busy(true);
        // Controls stay disabled until the fresh copy lands, so a stale value is never edited
        // and a late reply cannot overwrite something the user just typed.
        ui.set_config_loaded(false);
        ui.set_notice("".into());
        ui.set_config_note("".into());
    }
    let audio_page = weak.upgrade().is_some_and(|ui| ui.get_page() == 5);
    let weak = weak.clone();
    std::thread::spawn(move || {
        let outcome = fetch_config();
        let devices = audio_page.then(fetch_audio_devices).and_then(Result::ok);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.set_config_busy(false);
            if let Some(devices) = devices {
                DEVICES.set(devices);
            }
            match outcome {
                Ok(config) => apply_config(&ui, &config),
                // Without an engine the page itself says so.
                Err(error) if ui.get_connection() == Connection::Online => {
                    ui.set_notice(error.into());
                    retry_config(&ui);
                }
                Err(_) => {}
            }
            follow_view(&ui);
        });
    });
}

/// Asks once more for settings that could not be read, such as while the engine was starting.
fn retry_config(ui: &Sidebar) {
    let missing = ui.get_connection() == Connection::Online
        && !ui.get_config_loaded()
        && !ui.get_config_busy();
    if missing && RETRY.replace(false) {
        refresh_config(&ui.as_weak());
    }
}

fn change_config<F>(weak: &Weak<Sidebar>, next_arm: bool, change: F)
where
    F: FnOnce(&mut EngineConfig) -> Result<(), String> + Send + 'static,
{
    if let Some(ui) = weak.upgrade() {
        if ui.get_config_busy() || !ui.get_config_loaded() {
            return;
        }
        ui.set_config_busy(true);
        ui.set_notice("".into());
        ui.set_config_note("".into());
    }
    let weak = weak.clone();
    std::thread::spawn(move || {
        let _editing = EDITING.lock();
        let outcome = edit_config(change);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.set_config_busy(false);
            match outcome {
                Ok((config, restart)) => {
                    apply_config(&ui, &config);
                    ui.set_config_note(saved_note(&restart, next_arm).into());
                }
                Err(error) => {
                    // A picker may show the refused choice.
                    show_devices(&ui);
                    show_picked(&ui);
                    show_monitors(&ui);
                    show_second(&ui);
                    show_monitor(&ui);
                    ui.set_notice(error.into());
                }
            }
            follow_view(&ui);
        });
    });
}

fn open_output(configured: String) -> Result<(), String> {
    let configured = PathBuf::from(configured.trim());
    let folder = if configured.is_absolute() {
        configured
    } else {
        let known = unsafe { SHGetKnownFolderPath(&FOLDERID_Videos, KF_FLAG_DEFAULT, None) }
            .map_err(|error| error.to_string())?;
        let videos = unsafe { known.to_string() }.map_err(|error| error.to_string())?;
        unsafe { CoTaskMemFree(Some(known.0.cast())) };
        PathBuf::from(videos).join("Latch")
    };
    std::fs::create_dir_all(&folder).map_err(|error| error.to_string())?;
    unsafe {
        ShellExecuteW(
            None,
            w!("open"),
            &HSTRING::from(folder.as_os_str()),
            PCWSTR::null(),
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
    }
    Ok(())
}

fn send(weak: &Weak<Sidebar>, command: ControlCommand) {
    let weak = weak.clone();
    if let Some(ui) = weak.upgrade() {
        if ui.get_sending() {
            return;
        }
        ui.set_sending(true);
        ui.set_notice("".into());
        ui.set_config_note("Working...".into());
    }
    std::thread::spawn(move || {
        let outcome = request(&ControlRequest::new(410, command)).and_then(|r| {
            if r.ok {
                Ok(())
            } else {
                Err(r.error.unwrap_or_else(|| "command failed".into()))
            }
        });
        let _ = weak.upgrade_in_event_loop(move |ui| {
            ui.set_sending(false);
            ui.set_config_note("".into());
            ui.set_notice(outcome.err().unwrap_or_default().into());
        });
    });
}

type Latest = Mutex<Option<(EngineStatus, Instant)>>;

/// Lists windows and displays on its own thread: a capture that is starting can keep the engine from
/// answering for up to 20 s, and the status must not wait for that.
fn list_sources(weak: &Weak<Sidebar>, choices: &Arc<Mutex<Choices>>, latest: &Arc<Latest>) {
    let (weak, choices, latest) = (weak.clone(), choices.clone(), latest.clone());
    std::thread::spawn(move || {
        let sources = request(&ControlRequest::new(
            413,
            ControlCommand::ListCaptureSources,
        ))
        .ok()
        .and_then(|response| response.sources);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let sources = sources.unwrap_or_default();
            DISPLAYS.set(sources.monitors.clone());
            show_monitors(&ui);
            SOURCES.set(Some(sources.clone()));
            show_second(&ui);
            if let Ok(mut choices) = choices.lock() {
                choices.sources = Some(sources);
            }
            let status = latest.lock().ok().and_then(|latest| latest.clone());
            if let Some((status, _)) = status {
                show(&ui, Some(status), &choices);
            }
        });
    });
}

fn set_page(ui: &Sidebar, page: i32) {
    discard_typed(ui);
    ui.set_page(page);
    follow_levels(ui, page == 5);
    ui.set_hotkey_capture(0);
    ui.set_page_title(page_title(page).into());
    if page != 1 {
        refresh_config(&ui.as_weak());
    }
}

/// When the sidebar last became the foreground window (ms since process start).
static ACTIVE_AT_MS: AtomicU64 = AtomicU64::new(0);
static RECLAIMED: AtomicBool = AtomicBool::new(false);
static STARTED: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn now_ms() -> u64 {
    STARTED.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// Whether a mouse button is down or was pressed since the last call.
fn clicked() -> bool {
    [VK_LBUTTON, VK_RBUTTON, VK_MBUTTON]
        .map(|button| unsafe { GetAsyncKeyState(i32::from(button.0)) } != 0)
        .contains(&true)
}

unsafe extern "system" fn on_foreground(
    _: HWINEVENTHOOK,
    _: u32,
    window: HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    let sidebar = HWND(SIDEBAR.load(Ordering::Relaxed) as *mut _);
    if window == sidebar {
        ACTIVE_AT_MS.store(now_ms(), Ordering::Relaxed);
        WAS_ACTIVE.store(true, Ordering::Relaxed);
        // Only clicks from now on count.
        clicked();
        // A game may hold the pointer inside its window.
        let _ = unsafe { ClipCursor(None) };
    } else if WAS_ACTIVE.load(Ordering::Relaxed) && !CLOSING.load(Ordering::Relaxed) {
        // A game (or a late activation requested before the hotkey) can take focus back right
        // after the sidebar opens; reclaim it once within 750 ms instead of closing. A click is
        // the user's own choice.
        let recent = now_ms().saturating_sub(ACTIVE_AT_MS.load(Ordering::Relaxed)) < 750;
        if recent && !clicked() && !RECLAIMED.swap(true, Ordering::Relaxed) && take_focus(sidebar) {
            return;
        }
        WAS_ACTIVE.store(false, Ordering::Relaxed);
        unsafe {
            // Winit owns the event loop; native close is safe from this WinEvent callback and is
            // the same path the engine's second-hotkey toggle uses.
            let _ = PostMessageW(Some(sidebar), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

/// Brings the sidebar to the front. The game must lose the focus once and cleanly: with its input
/// queue attached to ours, or the focus going back and forth, a game that holds the pointer keeps
/// turning the camera or does not take the pointer again afterwards (Valheim).
fn take_focus(window: HWND) -> bool {
    unsafe {
        if SetForegroundWindow(window).as_bool() && GetForegroundWindow() == window {
            return true;
        }
        // The engine's permission ends with the next input to another window, so while the mouse
        // moves. Windows lets the sender of the last input take the front; this one moves nothing.
        let nothing = INPUT {
            r#type: INPUT_MOUSE,
            ..Default::default()
        };
        SendInput(&[nothing], size_of::<INPUT>() as i32);
        let _ = SetForegroundWindow(window);
        GetForegroundWindow() == window
    }
}

/// Gives the foreground back while the sidebar still has it, before its window goes away. When the
/// user has chosen another window, that one keeps it.
fn give_focus_back() {
    // What follows is no focus loss to take back.
    CLOSING.store(true, Ordering::Relaxed);
    let sidebar = HWND(SIDEBAR.load(Ordering::Relaxed) as *mut _);
    let previous = HWND(PREVIOUS.load(Ordering::Relaxed) as *mut _);
    unsafe {
        if sidebar.is_invalid() || GetForegroundWindow() != sidebar {
            return;
        }
        if previous.is_invalid()
            || !IsWindow(Some(previous)).as_bool()
            || IsIconic(previous).as_bool()
        {
            return;
        }
        if SetForegroundWindow(previous).as_bool() {
            eprintln!("sidebar: focus given back");
        }
    }
}

/// Physical-pixel dock rectangle for a 380-logical-pixel sidebar on an edge of the monitor, never
/// wider than it.
fn dock_rect(monitor: Rect, dpi: u32, side: SidebarSide) -> Rect {
    let (left, top, right, bottom) = monitor;
    let width = ((380 * dpi.max(1) + 48) / 96).min((right - left).max(0) as u32) as i32;
    match side {
        SidebarSide::Left => (left, top, left + width, bottom),
        SidebarSide::Right => (right - width, top, right, bottom),
    }
}

fn dock(window: HWND, monitor: Rect, dpi: u32) {
    let (x, y, right, bottom) = dock_rect(monitor, dpi, SIDE.get());
    unsafe {
        let _ = SetWindowPos(
            window,
            Some(HWND_TOPMOST),
            x,
            y,
            right - x,
            bottom - y,
            SWP_NOACTIVATE,
        );
    }
}

fn log_dock(window: HWND) {
    let mut actual = RECT::default();
    let dpi = unsafe {
        let _ = GetWindowRect(window, &mut actual);
        GetDpiForWindow(window)
    };
    eprintln!(
        "sidebar: docked {:?}, dpi {dpi}; actual {},{}-({},{})",
        SIDE.get(),
        actual.left,
        actual.top,
        actual.right,
        actual.bottom
    );
}

fn fallback_monitor() -> Rect {
    unsafe {
        let monitor = MonitorFromWindow(GetForegroundWindow(), MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        let _ = GetMonitorInfoW(monitor, &mut info);
        (
            info.rcMonitor.left,
            info.rcMonitor.top,
            info.rcMonitor.right,
            info.rcMonitor.bottom,
        )
    }
}

fn monitor_dpi(rect: Rect) -> u32 {
    let (left, top, right, bottom) = rect;
    let centre = POINT {
        x: (left + right) / 2,
        y: (top + bottom) / 2,
    };
    unsafe {
        let monitor = MonitorFromPoint(centre, MONITOR_DEFAULTTONEAREST);
        let (mut x, mut y) = (96, 96);
        let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y);
        x
    }
}

/// Docks to the game monitor, hides from taskbar/Alt-Tab and takes focus.
fn place(monitor: Option<Rect>) -> bool {
    unsafe {
        let Ok(window) = FindWindowW(None, w!("Latch Sidebar")) else {
            return false;
        };
        let _ = ShowWindow(window, SW_HIDE);
        let style = GetWindowLongPtrW(window, GWL_EXSTYLE);
        // winit sets APPWINDOW, which forces a taskbar button even on a tool window.
        let style = style & !(WS_EX_APPWINDOW.0 as isize) | WS_EX_TOOLWINDOW.0 as isize;
        SetWindowLongPtrW(window, GWL_EXSTYLE, style);
        let _ = DwmSetWindowAttribute(
            window,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &DWMWCP_DONOTROUND as *const _ as *const std::ffi::c_void,
            4,
        );
        let monitor = monitor.unwrap_or_else(fallback_monitor);
        dock(window, monitor, monitor_dpi(monitor));
        // The window was created off-screen. Even a correctly predicted target DPI does not stop
        // winit accepting Windows' scaled suggestion on the move, so reassert the full dock once.
        let dpi = GetDpiForWindow(window);
        if dpi != 0 {
            dock(window, monitor, dpi);
        }
        log_dock(window);
        MONITOR.set(Some(monitor));
        SIDEBAR.store(window.0 as isize, Ordering::Relaxed);
        // Hook before activation: installing it afterwards can miss our own foreground event and
        // make a subsequent return to the same game look like no new event to Windows.
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            None,
            Some(on_foreground),
            0,
            0,
            WINEVENT_OUTOFCONTEXT,
        );
        let _ = ShowWindow(window, SW_SHOWNA);
        take_focus(window);
    }
    true
}

fn main() -> Result<(), slint::PlatformError> {
    // Physical monitor coordinates from the engine and DPI-correct logical Slint sizing.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let args: Vec<String> = std::env::args().collect();
    // --sidebar left top right bottom: the foreground application's monitor in physical pixels.
    let monitor = args
        .iter()
        .position(|arg| arg == "--sidebar")
        .and_then(|at| {
            let value = |i: usize| args.get(at + i)?.parse::<i32>().ok();
            Some((value(1)?, value(2)?, value(3)?, value(4)?))
        });
    // Read before there is a window of our own that could take the foreground.
    PREVIOUS.store(
        unsafe { GetForegroundWindow() }.0 as isize,
        Ordering::Relaxed,
    );
    // Shown without focus: it would come and go while the window is docked.
    slint::BackendSelector::new()
        .with_winit_window_attributes_hook(|attributes| attributes.with_active(false))
        .select()?;
    let ui = Sidebar::new()?;
    let stored = stored_config();
    show_theme(&ui, stored.appearance);
    show_side(&ui, stored.sidebar_side);
    let choices = Arc::new(Mutex::new(Choices::default()));
    let latest = Arc::new(Mutex::new(None::<(EngineStatus, Instant)>));
    let history = Rc::new(RefCell::new(Vec::<i32>::new()));

    let weak = ui.as_weak();
    ui.on_dismiss(|| {
        give_focus_back();
        let _ = slint::quit_event_loop();
    });
    // WM_CLOSE: the sidebar hotkey again, or another window in front.
    ui.window().on_close_requested(|| {
        give_focus_back();
        slint::CloseRequestResponse::HideWindow
    });
    ui.on_navigate({
        let weak = weak.clone();
        let history = history.clone();
        move |page| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            if page != ui.get_page() {
                history.borrow_mut().push(ui.get_page());
                set_page(&ui, page);
            }
        }
    });
    ui.on_back({
        let weak = weak.clone();
        let history = history.clone();
        move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let page = history.borrow_mut().pop().unwrap_or(0);
            set_page(&ui, page);
        }
    });
    ui.on_toggle_replay({
        let weak = weak.clone();
        move || {
            let on = weak.upgrade().is_some_and(|ui| ui.get_replay_on());
            send(&weak, ControlCommand::SetReplayEnabled { enabled: !on });
        }
    });
    ui.on_save_replay({
        let weak = weak.clone();
        move || send(&weak, ControlCommand::SaveReplay)
    });
    ui.on_toggle_recording({
        let weak = weak.clone();
        move || {
            let recording = weak.upgrade().is_some_and(|ui| ui.get_recording());
            send(
                &weak,
                if recording {
                    ControlCommand::StopRecording
                } else {
                    ControlCommand::StartRecording {
                        include_replay: true,
                    }
                },
            );
        }
    });
    ui.on_toggle_capture({
        let weak = weak.clone();
        move || {
            let capturing = weak.upgrade().is_some_and(|ui| ui.get_capturing());
            send(
                &weak,
                if capturing {
                    ControlCommand::StopCapture
                } else {
                    ControlCommand::StartCapture {
                        pid: None,
                        backend: None,
                    }
                },
            );
        }
    });
    ui.on_take_screenshot({
        let weak = weak.clone();
        move || send(&weak, ControlCommand::TakeScreenshot)
    });
    ui.on_set_microphone_mode({
        let weak = weak.clone();
        move |mode| {
            // A microphone that was off has no track in the running capture.
            let was_off = weak
                .upgrade()
                .is_some_and(|ui| ui.get_microphone_mode() == 2);
            change_config(&weak, was_off, move |config| {
                set_microphone_mode(&mut config.audio, mode);
                Ok(())
            });
        }
    });
    ui.on_set_mode({
        let weak = weak.clone();
        let choices = choices.clone();
        move |mode| {
            let (first_window, listed) = choices.lock().map_or((None, false), |c| {
                (c.windows.first().cloned(), c.sources.is_some())
            });
            let target = match mode {
                0 => CaptureTarget::AnyGame,
                2 => CaptureTarget::Foreground,
                1 => match first_window {
                    Some(exe) => CaptureTarget::Window { exe },
                    None => {
                        if let Some(ui) = weak.upgrade() {
                            let problem = if listed {
                                "No window is open to pick. Open the program, then open this sidebar again."
                            } else {
                                "Still looking for open windows. Try again in a moment."
                            };
                            ui.set_notice(problem.into());
                        }
                        return;
                    }
                },
                _ => CaptureTarget::Display { index: 0 },
            };
            send(&weak, ControlCommand::SetCaptureTarget { target });
        }
    });
    ui.on_pick({
        let weak = weak.clone();
        let choices = choices.clone();
        move |index| {
            let Some(mode) = weak.upgrade().map(|ui| ui.get_mode()) else {
                return;
            };
            let index = index.max(0) as usize;
            let target = if mode == 1 {
                choices
                    .lock()
                    .ok()
                    .and_then(|c| c.windows.get(index).cloned())
                    .map(|exe| CaptureTarget::Window { exe })
            } else {
                choices
                    .lock()
                    .ok()
                    .filter(|c| c.sources.as_ref().is_some_and(|s| index < s.monitors.len()))
                    .map(|_| CaptureTarget::Display {
                        index: index as u32,
                    })
            };
            if let Some(target) = target {
                send(&weak, ControlCommand::SetCaptureTarget { target });
            }
        }
    });
    ui.on_switch_source({
        let weak = weak.clone();
        move |second| send(&weak, ControlCommand::SwitchSource { second })
    });
    ui.on_pick_second({
        let weak = weak.clone();
        move |index| {
            let Some(second) = SECONDS.with_borrow(|values| values.get(index as usize).cloned())
            else {
                return;
            };
            change_config(&weak, false, move |config| {
                config.source_switch.second = second;
                Ok(())
            });
        }
    });
    ui.on_set_flag({
        let weak = weak.clone();
        move |field, value| {
            change_config(&weak, matches!(field, 3 | 4 | 9), move |config| {
                match field {
                    1 => config.notifications = value,
                    2 => config.overlay_notifications = value,
                    3 => config.recording_includes_replay = value,
                    4 => config.audio.system = value,
                    9 => set_mixed_tracks(&mut config.audio, value),
                    10 => config.source_switch.return_with_game = value,
                    11 => config.source_switch.keep_after_game = value,
                    12 => config.monitor.graph = value,
                    13 => config.monitor.visible_to_capture = value,
                    20..=26 => {
                        let group = NotificationGroup::ALL[field as usize - 20];
                        *config.notification_types.switch(group) = value;
                    }
                    _ => return Err("unknown setting".into()),
                }
                Ok(())
            });
        }
    });
    ui.on_set_side({
        let weak = weak.clone();
        move |side| {
            change_config(&weak, false, move |config| {
                config.sidebar_side = if side == 1 {
                    SidebarSide::Right
                } else {
                    SidebarSide::Left
                };
                Ok(())
            });
        }
    });
    ui.on_pick_monitor({
        let weak = weak.clone();
        move |index| {
            let Some(monitor) =
                OPENS_ON.with_borrow(|(_, values)| values.get(index as usize).cloned())
            else {
                return;
            };
            change_config(&weak, false, move |config| {
                config.sidebar_monitor = monitor;
                Ok(())
            });
        }
    });
    ui.on_pick_position({
        let weak = weak.clone();
        move |index| {
            let Some(&position) = NotificationPosition::ALL.get(index as usize) else {
                return;
            };
            change_config(&weak, false, move |config| {
                config.notification_position = position;
                Ok(())
            });
        }
    });
    ui.on_pick_seconds({
        let weak = weak.clone();
        move |index| {
            change_config(&weak, false, move |config| {
                config.notification_seconds = index as u32 + 1;
                Ok(())
            });
        }
    });
    let ranges = MonitorSetting::ALL.map(MonitorSetting::range);
    ui.set_monitor_least(ModelRc::from(ranges.map(|(least, _)| least)));
    ui.set_monitor_most(ModelRc::from(ranges.map(|(_, most)| most)));
    ui.on_set_monitor({
        let weak = weak.clone();
        move |place, value| {
            let place = place as usize;
            let (Some(ui), Some(&setting)) = (weak.upgrade(), MonitorSetting::ALL.get(place))
            else {
                return;
            };
            if setting.slides() {
                return slide(&ui, place, value);
            }
            change_config(&weak, false, move |config| {
                setting.set(config, value);
                Ok(())
            });
        }
    });
    ui.on_save_video({
        let weak = weak.clone();
        move |bitrate, seconds, memory| {
            let (bitrate, seconds, memory) =
                (bitrate.to_string(), seconds.to_string(), memory.to_string());
            change_config(&weak, true, move |config| {
                update_video(config, &bitrate, &seconds, &memory)
            });
        }
    });
    ui.on_pick_preset({
        let weak = weak.clone();
        move |index| {
            let Some(&mbps) = QUALITY_PRESETS.get(index as usize) else {
                return;
            };
            // The bitrate field follows the preset; what is typed in the others stays.
            if let Some(ui) = weak.upgrade() {
                ui.set_bitrate_text(LOADED.with_borrow(|loaded| loaded[0].clone()));
            }
            change_config(&weak, true, move |config| {
                config.bitrate_mbps = mbps;
                Ok(())
            });
        }
    });
    ui.on_pick_format({
        let weak = weak.clone();
        move |index| {
            let Some(&codec) = VIDEO_CODECS.get(index as usize) else {
                return;
            };
            change_config(&weak, true, move |config| {
                config.video_codec = codec;
                Ok(())
            });
        }
    });
    ui.on_save_limit({
        let weak = weak.clone();
        move |limit| {
            change_config(&weak, false, move |config| {
                set_storage_limit(config, &limit)
            });
        }
    });
    ui.on_pick_device({
        let weak = weak.clone();
        move |microphone, index| {
            let view = current_devices(microphone);
            let Some(value) = view.values.get(index as usize).cloned() else {
                return;
            };
            change_config(&weak, true, move |config| {
                if microphone {
                    config.audio.microphone_device = value;
                } else {
                    config.audio.system_device = value;
                }
                Ok(())
            });
        }
    });
    ui.on_save_output({
        let weak = weak.clone();
        move |folder| {
            let folder = folder.to_string();
            change_config(&weak, true, move |config| {
                config.output_directory = folder.trim().to_owned();
                Ok(())
            });
        }
    });
    ui.on_open_output({
        let weak = weak.clone();
        move |folder| {
            if let Err(error) = open_output(folder.to_string()) {
                if let Some(ui) = weak.upgrade() {
                    ui.set_notice(error.into());
                }
            }
        }
    });
    ui.on_capture_hotkey({
        let weak = weak.clone();
        move |field, text, control, alt, shift, meta| {
            let captured = pressed_keys(field, &text, [control, alt, shift, meta]);
            let combo = match captured {
                Ok(Some(combo)) => combo,
                Ok(None) => return,
                Err(error) => {
                    if let Some(ui) = weak.upgrade() {
                        ui.set_notice(error.into());
                    }
                    return;
                }
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_hotkey_capture(0);
            }
            change_config(&weak, false, move |config| {
                match field {
                    1 => config.hotkeys.save_replay = combo,
                    2 => config.hotkeys.toggle_recording = combo,
                    3 => config.hotkeys.toggle_replay = combo,
                    4 => config.hotkeys.toggle_sidebar = combo,
                    5 => config.hotkeys.screenshot = combo,
                    PUSH_TO_TALK => config.hotkeys.push_to_talk = combo,
                    OPEN_POPUP => config.hotkeys.open_popup = combo,
                    SWITCH_SOURCE => config.hotkeys.switch_source = combo,
                    TOGGLE_MONITOR => config.hotkeys.toggle_monitor = combo,
                    _ => return Err("unknown hotkey".into()),
                }
                Ok(())
            });
        }
    });

    // Off-screen until the native window can be docked, so no default-position flash.
    ui.window()
        .set_position(slint::PhysicalPosition::new(-20000, -20000));
    ui.show()?;
    let placement_timer = Rc::new(slint::Timer::default());
    let timer_weak = Rc::downgrade(&placement_timer);
    let attempts = std::cell::Cell::new(0);
    let placed = std::cell::Cell::new(false);
    placement_timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(30),
        move || {
            attempts.set(attempts.get() + 1);
            if placed.get() {
                // Input can come between the two steps of `take_focus`: try again for a moment.
                // shortcut: a game running as administrator refuses the input, so with a moving
                // mouse it keeps the focus; upgrade when the engine can run elevated too.
                let sidebar = HWND(SIDEBAR.load(Ordering::Relaxed) as *mut _);
                let previous = PREVIOUS.load(Ordering::Relaxed);
                let front = unsafe { GetForegroundWindow() };
                let settled = if WAS_ACTIVE.load(Ordering::Relaxed)
                    || CLOSING.load(Ordering::Relaxed)
                    || front == sidebar
                {
                    true
                } else if previous != 0 && !front.is_invalid() && front.0 as isize != previous {
                    // The user has gone to another window meanwhile.
                    unsafe {
                        let _ = PostMessageW(Some(sidebar), WM_CLOSE, WPARAM(0), LPARAM(0));
                    }
                    true
                } else {
                    take_focus(sidebar)
                };
                if settled || attempts.get() > 60 {
                    if !settled {
                        eprintln!("sidebar: could not take the focus");
                    }
                    if let Some(timer) = timer_weak.upgrade() {
                        timer.stop();
                    }
                }
            } else if place(monitor) {
                placed.set(true);
            } else if attempts.get() > 60 {
                // Never leave an invisible overlay process alive if window creation failed.
                let _ = slint::quit_event_loop();
            }
        },
    );

    refresh_config(&ui.as_weak());
    let event_weak = ui.as_weak();
    let event_choices = choices.clone();
    let event_latest = latest.clone();
    std::thread::spawn(move || {
        loop {
            let mut listed = false;
            for event in subscribe(vec![Topic::Status]) {
                let Ok(event) = event else { break };
                let EngineEvent::Status { status } = event.event else {
                    continue;
                };
                if let Ok(mut latest) = event_latest.lock() {
                    *latest = Some((status.clone(), Instant::now()));
                }
                let choices = event_choices.clone();
                if event_weak
                    .upgrade_in_event_loop(move |ui| show(&ui, Some(status), &choices))
                    .is_err()
                {
                    return;
                }
                // Once per connection, not a polling stream.
                if !std::mem::replace(&mut listed, true) {
                    list_sources(&event_weak, &event_choices, &event_latest);
                }
            }
            if let Ok(mut latest) = event_latest.lock() {
                *latest = None;
            }
            let choices = event_choices.clone();
            if event_weak
                .upgrade_in_event_loop(move |ui| show(&ui, None, &choices))
                .is_err()
            {
                break;
            }
            // Only an open process can reconnect, at most once a second.
            std::thread::sleep(Duration::from_secs(1));
        }
    });

    // Fast counters arrive at most 1 Hz; extrapolate only this visible process's two clocks.
    let clock_weak = ui.as_weak();
    let clock_choices = choices.clone();
    let clock_latest = latest.clone();
    let clock_timer = slint::Timer::default();
    clock_timer.start(
        slint::TimerMode::Repeated,
        Duration::from_secs(1),
        move || {
            let Some(ui) = clock_weak.upgrade() else {
                return;
            };
            let snapshot = clock_latest.lock().ok().and_then(|latest| latest.clone());
            let Some((mut status, received)) = snapshot else {
                return;
            };
            if !(status.capturing && status.replay_enabled) && !status.recording {
                return;
            }
            let elapsed = received.elapsed().as_secs_f64();
            if status.capturing && status.replay_enabled {
                status.retained_seconds += elapsed;
            }
            if status.recording {
                status.recording_seconds += elapsed;
            }
            show(&ui, Some(status), &clock_choices);
        },
    );
    ui.run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docks_full_height_at_either_edge_across_dpi_and_negative_origins() {
        let docked = |monitor, dpi| {
            [SidebarSide::Left, SidebarSide::Right].map(|side| dock_rect(monitor, dpi, side))
        };
        for (monitor, dpi, left_edge, right_edge) in [
            ((0, 0, 3840, 2160), 96, 380, 3460),
            ((0, 0, 3840, 2160), 144, 570, 3270),
            ((0, 0, 3840, 2160), 288, 1140, 2700),
            ((0, 0, 1280, 720), 144, 570, 710),
            ((-2560, -300, 0, 1140), 120, -2085, -475),
            // Never wider than the monitor.
            ((0, 0, 1024, 768), 288, 1024, 0),
        ] {
            let (left, top, right, bottom) = monitor;
            assert_eq!(
                docked(monitor, dpi),
                [
                    (left, top, left_edge, bottom),
                    (right_edge, top, right, bottom)
                ]
            );
        }
    }

    struct Headless(Rc<slint::platform::software_renderer::MinimalSoftwareWindow>);
    impl slint::platform::Platform for Headless {
        fn create_window_adapter(
            &self,
        ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn a_change_elsewhere_keeps_what_is_typed_and_leaving_the_page_discards_it() {
        let window = slint::platform::software_renderer::MinimalSoftwareWindow::new(
            slint::platform::software_renderer::RepaintBufferType::NewBuffer,
        );
        slint::platform::set_platform(Box::new(Headless(window))).unwrap();
        let ui = Sidebar::new().unwrap();
        let mut config = EngineConfig {
            bitrate_mbps: 30,
            ..Default::default()
        };
        apply_config(&ui, &config);
        assert_eq!(ui.get_bitrate_text(), "30");

        ui.set_bitrate_text("4".into());
        ui.set_output_directory("D:\\Clips ".into());
        config.recording_includes_replay = !config.recording_includes_replay;
        config.replay.duration_seconds = 77;
        apply_config(&ui, &config);
        assert_eq!(ui.get_bitrate_text(), "4");
        assert_eq!(ui.get_output_directory(), "D:\\Clips ");
        assert_eq!(ui.get_replay_seconds_text(), "77", "not typed in");

        // Applied: the field follows the setting again.
        config.output_directory = "D:\\Clips".into();
        apply_config(&ui, &config);
        assert_eq!(ui.get_output_directory(), "D:\\Clips");
        config.output_directory.clear();
        apply_config(&ui, &config);
        assert_eq!(ui.get_output_directory(), "");

        discard_typed(&ui);
        assert_eq!(ui.get_bitrate_text(), "30");

        config.sidebar_monitor = SidebarMonitor::Display { name: "B".into() };
        apply_config(&ui, &config);
        let chosen = || {
            ui.get_monitor_model()
                .row_data(ui.get_monitor_index() as usize)
        };
        assert_eq!(chosen().unwrap(), "Chosen display");
        DISPLAYS.set(vec![MonitorInfo {
            index: 0,
            name: "A".into(),
            width: 1920,
            height: 1080,
            primary: true,
        }]);
        show_monitors(&ui);
        assert_eq!(chosen().unwrap(), "Chosen display (not connected)");

        // A slider keeps its place while an older value comes back from the engine.
        let contrast = || ui.get_monitor().row_data(4).unwrap();
        assert_eq!(contrast(), 100);
        SLIDING.set(true);
        slide(&ui, 4, 60);
        assert_eq!(contrast(), 60);
        config.monitor.contrast = 90;
        config.monitor.view = latch_shared::MonitorView::Bar;
        apply_config(&ui, &config);
        assert_eq!(contrast(), 60);
        assert_eq!(ui.get_monitor().row_data(0), Some(1));
        SLID.set(Slid::default());
        apply_config(&ui, &config);
        assert_eq!(contrast(), 90);

        // The shortcut changes the view; while a slider is stored that waits for the answer.
        let shown = || ui.get_monitor().row_data(0).unwrap();
        VIEW.with_borrow_mut(|view| view.tell(Some(latch_shared::MonitorView::Panel)));
        follow_view(&ui);
        assert_eq!(shown(), 1);
        SLIDING.set(false);
        follow_view(&ui);
        assert_eq!(shown(), 2);
    }

    #[test]
    fn delete_clears_only_the_optional_shortcuts() {
        for text in ["\u{8}", "\u{7f}"] {
            let none = [false; 4];
            for field in [OPEN_POPUP, SWITCH_SOURCE, TOGGLE_MONITOR] {
                assert_eq!(pressed_keys(field, text, none), Ok(Some(String::new())));
            }
            for field in 1..OPEN_POPUP {
                assert_eq!(pressed_keys(field, text, none), Ok(None));
            }
        }
    }

    #[test]
    fn a_storage_limit_is_none_or_large_enough() {
        let mut config = EngineConfig::default();
        for (text, stored) in [(" 250 ", 250), ("5", 5), ("0", 0)] {
            set_storage_limit(&mut config, text).unwrap();
            assert_eq!(config.storage_limit_gb, stored);
        }
        config.storage_limit_gb = 50;
        for text in ["", "4", "-5", "5.5", "1000001", "99999999999"] {
            assert!(set_storage_limit(&mut config, text).is_err(), "{text}");
            assert_eq!(config.storage_limit_gb, 50);
        }
    }

    #[test]
    fn says_the_size_of_an_hour() {
        assert_eq!(
            per_hour(30),
            "30 Mbps, about 13.5 GB per hour of recording."
        );
        assert_eq!(per_hour(20), "20 Mbps, about 9 GB per hour of recording.");
        assert_eq!(per_hour(1), "1 Mbps, about 450 MB per hour of recording.");
    }

    /// Presets, format and notes, from settings and status that arrive one after the other.
    #[test]
    fn follows_quality_format_and_the_settings_of_a_game() {
        let window = slint::platform::software_renderer::MinimalSoftwareWindow::new(
            slint::platform::software_renderer::RepaintBufferType::NewBuffer,
        );
        slint::platform::set_platform(Box::new(Headless(window))).unwrap();
        let ui = Sidebar::new().unwrap();
        let mut config = EngineConfig {
            bitrate_mbps: 50,
            video_codec: latch_shared::VideoCodec::Hevc,
            ..Default::default()
        };
        config.game_profiles = vec![latch_shared::GameProfile {
            exe: "game.exe".into(),
            microphone: Some(false),
            ..Default::default()
        }];
        let choices = Mutex::new(Choices::default());
        let status = EngineStatus {
            capturing: true,
            executable: Some("game.exe".into()),
            video_codec: Some(latch_shared::VideoCodec::H264),
            ..Default::default()
        };
        show(&ui, Some(status.clone()), &choices);
        assert_eq!(ui.get_overrides(), "", "no settings yet");

        apply_config(&ui, &config);
        assert_eq!((ui.get_preset(), ui.get_format()), (2, 1));
        assert!(ui.get_format_warning().contains("H.264"));
        assert!(ui.get_overrides().starts_with("game has its own settings"));
        assert!(ui.get_microphone_overridden());

        config.bitrate_mbps = 37;
        config.video_codec = latch_shared::VideoCodec::H264;
        config.game_profiles[0].microphone = None;
        config.game_profiles[0].bitrate_mbps = Some(12);
        apply_config(&ui, &config);
        assert_eq!((ui.get_preset(), ui.get_format()), (-1, 0));
        assert_eq!(ui.get_format_warning(), "");
        assert!(ui.get_overrides().contains("12 Mbps"));
        assert!(!ui.get_microphone_overridden());

        show(&ui, None, &choices);
        assert_eq!(ui.get_overrides(), "");
    }

    #[test]
    fn a_target_is_not_called_missing_before_the_windows_are_listed() {
        let target = CaptureTarget::Window { exe: "game".into() };
        let view = capture_target_view(&target, None);
        assert_eq!((view.mode, view.labels.len(), view.warn), (1, 1, false));
        assert!(capture_target_view(&target, Some(&CaptureSources::default())).warn);
        assert!(
            capture_target_view(&CaptureTarget::AnyGame, None)
                .labels
                .is_empty()
        );
    }

    #[test]
    fn offers_the_switch_and_keeps_the_chosen_second_source() {
        let window = slint::platform::software_renderer::MinimalSoftwareWindow::new(
            slint::platform::software_renderer::RepaintBufferType::NewBuffer,
        );
        slint::platform::set_platform(Box::new(Headless(window))).unwrap();
        let ui = Sidebar::new().unwrap();
        let choices = Mutex::new(Choices::default());
        let mut status = EngineStatus {
            capturing: true,
            ..Default::default()
        };
        show(&ui, Some(status.clone()), &choices);
        assert_eq!(ui.get_switch_action(), "");
        status.can_switch_source = true;
        show(&ui, Some(status.clone()), &choices);
        assert!(ui.get_switch_second());
        assert_eq!(ui.get_switch_note(), "");
        status.second_source = Some("Display 2".into());
        show(&ui, Some(status), &choices);
        assert!(!ui.get_switch_second());
        assert_eq!(ui.get_switch_action(), "Back to game");
        assert!(ui.get_switch_note().contains("Display 2"));

        let mut config = EngineConfig::default();
        config.source_switch.second = SecondSource::Window {
            exe: "firefox.exe".into(),
        };
        config.source_switch.keep_after_game = true;
        apply_config(&ui, &config);
        assert!(!ui.get_return_with_game() && ui.get_keep_after_game());
        let chosen = || {
            ui.get_second_model()
                .row_data(ui.get_second_index() as usize)
                .unwrap()
        };
        assert_eq!(chosen(), "firefox.exe");
        assert!(!ui.get_second_missing(), "not listed yet");
        SOURCES.set(Some(CaptureSources::default()));
        show_second(&ui);
        assert_eq!(chosen(), "firefox.exe (not open)");
        assert!(ui.get_second_missing());
    }

    #[test]
    fn says_what_is_captured_and_what_happens_to_it() {
        let mut status = EngineStatus::default();
        assert_eq!(state_labels(&status).0, "Not capturing");
        status.capturing = true;
        status.executable = Some("game.exe".into());
        assert_eq!(
            state_labels(&status),
            ("game".into(), "Capturing, replay off".into())
        );
        status.replay_enabled = true;
        status.retained_seconds = 83.0;
        assert_eq!(state_labels(&status).1, "Replay on, last 1:23");
        status.recording = true;
        assert_eq!(state_labels(&status).1, "Recording, 0:00");
    }
}
