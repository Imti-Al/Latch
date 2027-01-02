//! The sidebar without a window: keyboard, focus and what is said without an engine, and pictures of
//! every page in both themes when `LATCH_SIDEBAR` names a folder (PPM files).

use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Key, Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, Rgb8Pixel, SharedString};

slint::include_modules!();

struct Headless(Rc<MinimalSoftwareWindow>, Instant);
impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
    fn duration_since_start(&self) -> Duration {
        self.1.elapsed()
    }
}

struct Picture {
    size: PhysicalSize,
    pixels: Vec<Rgb8Pixel>,
}

fn draw(window: &MinimalSoftwareWindow) -> Picture {
    slint::platform::update_timers_and_animations();
    let size = window.size();
    let mut pixels = vec![Rgb8Pixel::default(); (size.width * size.height) as usize];
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        renderer.render(&mut pixels, size.width as usize);
    });
    Picture { size, pixels }
}

/// The straight top of a focus ring: two rows of the accent colour, a chosen chip has only one.
fn shows_focus_ring(picture: &Picture) -> bool {
    let accent = Rgb8Pixel::new(0x5a, 0xa7, 0xff);
    let rows: Vec<bool> = picture
        .pixels
        .chunks(picture.size.width as usize)
        .map(|row| row.windows(40).any(|run| run.iter().all(|p| *p == accent)))
        .collect();
    rows.windows(2).any(|pair| pair[0] && pair[1])
}

fn save(window: &MinimalSoftwareWindow, name: &str) {
    if let Some(folder) = std::env::var_os("LATCH_SIDEBAR") {
        let Picture { size, pixels } = draw(window);
        let mut file = format!("P6\n{} {}\n255\n", size.width, size.height).into_bytes();
        file.extend(pixels.iter().flat_map(|p| [p.r, p.g, p.b]));
        std::fs::write(
            std::path::Path::new(&folder).join(format!("{name}.ppm")),
            file,
        )
        .unwrap();
    }
}

fn model(entries: &[&str]) -> ModelRc<SharedString> {
    let entries: Vec<SharedString> = entries.iter().map(|entry| (*entry).into()).collect();
    ModelRc::from(entries.as_slice())
}

fn fill(ui: &Sidebar) {
    ui.set_connection(Connection::Online);
    ui.set_capturing(true);
    ui.set_headline("valheim".into());
    ui.set_detail("Replay on, last 1:23".into());
    ui.set_replay_on(true);
    ui.set_can_save(true);
    ui.set_mode(1);
    ui.set_picker_model(model(&["valheim - Valheim", "factorio - Factorio"]));
    ui.set_target_note("Applies the next time capture starts. Now capturing valheim.".into());
    ui.set_config_loaded(true);
    ui.set_notifications(true);
    ui.set_overlay_notifications(true);
    ui.set_monitor_model(model(&[
        "Focused window",
        "Mouse pointer",
        "Main display",
        "Display 1: 3840x2160 (primary)",
    ]));
    ui.set_notification_types(ModelRc::from([true; 7]));
    ui.set_notification_position(2);
    ui.set_notification_seconds(2);
    ui.set_audio_system(true);
    ui.set_microphone_mode(1);
    ui.set_system_devices(model(&["Windows default (Speakers of a long name)", "Mix"]));
    ui.set_system_level(0.7);
    ui.set_system_level_text("-17 dB".into());
    ui.set_microphone_devices(model(&["Windows default (Microphone)"]));
    ui.set_microphone_level(0.95);
    ui.set_microphone_level_text("-3 dB".into());
    ui.set_bitrate_text("30".into());
    ui.set_replay_seconds_text("120".into());
    ui.set_replay_memory_text("1024".into());
    ui.set_storage_limit_text("0".into());
    ui.set_preset(1);
    ui.set_per_hour("30 Mbps, about 13.5 GB per hour of recording.".into());
    ui.set_hotkeys(model(&[
        "Ctrl+Alt+S",
        "Ctrl+Alt+C",
        "Ctrl+Alt+B",
        "Ctrl+Alt+Z",
        "Ctrl+Alt+X",
        "V",
        "",
        "",
        "Alt+R",
    ]));
    ui.set_monitor(ModelRc::from([2, 2, 0, 13, 100, 80, 0]));
    ui.set_monitor_least(ModelRc::from([0, 0, 0, 10, 40, 0, 0]));
    ui.set_monitor_most(ModelRc::from([2, 3, 5, 18, 100, 100, 5]));
    ui.set_monitor_detail(2);
    ui.set_monitor_graph(true);
    ui.set_second_model(model(&["Display the game is on"]));
}

const PAGES: [(i32, &str, &str); 10] = [
    (0, "main", "Latch"),
    (1, "settings", "Settings"),
    (2, "shortcuts", "Shortcuts"),
    (4, "general", "General"),
    (5, "audio", "Audio"),
    (6, "quality", "Quality and replay"),
    (7, "storage", "Storage"),
    (8, "capture", "Capture"),
    (9, "notifications", "Notifications"),
    (10, "monitor", "Monitor"),
];

/// One test: Slint keeps its platform for the thread that set it.
#[test]
fn every_page_works_with_the_keyboard_and_without_an_engine() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(window.clone(), Instant::now()))).unwrap();
    let ui = Sidebar::new().unwrap();
    let resize = |width, height, scale_factor| {
        ui.window()
            .dispatch_event(WindowEvent::ScaleFactorChanged { scale_factor });
        window.set_size(PhysicalSize::new(width, height));
        draw(&window);
    };
    let show_page = |page: i32| {
        let title = PAGES.iter().find(|entry| entry.0 == page).unwrap().2;
        ui.set_page(page);
        ui.set_page_title(title.into());
        draw(&window);
    };
    let key = |text: SharedString| {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text });
        draw(&window);
    };
    let special = |code: Key| key(code.into());
    let tab = |times| (0..times).for_each(|_| special(Key::Tab));

    let done = Rc::new(std::cell::RefCell::new(Vec::<String>::new()));
    let note = |name: &'static str| {
        let done = done.clone();
        move || done.borrow_mut().push(name.into())
    };
    let take = || std::mem::take(&mut *done.borrow_mut());
    ui.on_dismiss(note("dismiss"));
    ui.on_save_replay(note("save"));
    ui.on_toggle_recording(note("record"));
    ui.on_toggle_capture(note("capture"));
    ui.on_toggle_replay(note("replay"));
    ui.on_take_screenshot(note("screenshot"));
    let numbered = done.clone();
    ui.on_switch_source(move |second| numbered.borrow_mut().push(format!("switch {second}")));
    let numbered = done.clone();
    ui.on_pick_second(move |index| numbered.borrow_mut().push(format!("second {index}")));
    ui.on_back(note("back"));
    let numbered = done.clone();
    ui.on_navigate(move |page| numbered.borrow_mut().push(format!("page {page}")));
    let numbered = done.clone();
    ui.on_set_side(move |side| numbered.borrow_mut().push(format!("side {side}")));
    let numbered = done.clone();
    ui.on_set_flag(move |flag, on| numbered.borrow_mut().push(format!("flag {flag} {on}")));
    let numbered = done.clone();
    ui.on_pick_monitor(move |index| numbered.borrow_mut().push(format!("monitor {index}")));
    let numbered = done.clone();
    ui.on_pick_position(move |index| numbered.borrow_mut().push(format!("position {index}")));
    let numbered = done.clone();
    ui.on_pick_seconds(move |index| numbered.borrow_mut().push(format!("seconds {index}")));
    let numbered = done.clone();
    ui.on_set_monitor(move |setting, value| {
        numbered
            .borrow_mut()
            .push(format!("monitor {setting} {value}"))
    });
    let numbered = done.clone();
    ui.on_set_microphone_mode(move |mode| numbered.borrow_mut().push(format!("mic {mode}")));
    let numbered = done.clone();
    ui.on_set_mode(move |mode| numbered.borrow_mut().push(format!("mode {mode}")));
    let numbered = done.clone();
    ui.on_pick_preset(move |index| numbered.borrow_mut().push(format!("preset {index}")));
    let numbered = done.clone();
    ui.on_pick_format(move |index| numbered.borrow_mut().push(format!("format {index}")));
    let numbered = done.clone();
    ui.on_save_limit(move |limit| numbered.borrow_mut().push(format!("limit {limit}")));
    let numbered = done.clone();
    ui.on_save_output(move |_| numbered.borrow_mut().push("folder".into()));
    let numbered = done.clone();
    ui.on_open_output(move |_| numbered.borrow_mut().push("open".into()));
    let numbered = done.clone();
    ui.on_capture_hotkey(move |number, text, _, _, _, _| {
        numbered.borrow_mut().push(format!("key {number} {text}"))
    });

    resize(380, 720, 1.0);
    ui.show().unwrap();
    save(&window, "connecting");
    ui.set_connection(Connection::Offline);
    draw(&window);
    save(&window, "offline");
    show_page(4);
    save(&window, "offline-general");
    show_page(0);

    // Nothing is drawn again while nothing changes, also when the same status arrives once more.
    fill(&ui);
    draw(&window);
    ui.set_detail("Replay on, last 1:23".into());
    ui.set_connection(Connection::Online);
    slint::platform::update_timers_and_animations();
    assert!(!window.draw_if_needed(|_| ()) && !window.has_active_animations());

    // Tab goes through the main page from top to bottom, and round again.
    for _ in 0..11 {
        tab(1);
        key(" ".into());
    }
    let round = [
        "dismiss",
        "save",
        "record",
        "capture",
        "replay",
        "mic 0",
        "mic 1",
        "mic 2",
        "screenshot",
        "page 10",
        "page 1",
    ];
    assert_eq!(take(), round);
    save(&window, "focus");
    tab(1);
    key(" ".into());
    assert_eq!(take(), ["dismiss"]);

    // A button that goes away or cannot be used leaves the keyboard working.
    tab(1);
    ui.set_can_save(false);
    draw(&window);
    key(" ".into());
    assert!(take().is_empty(), "Save replay is not possible now");
    special(Key::Escape);
    assert_eq!(take(), ["dismiss"]);
    ui.set_capturing(false);
    draw(&window);
    special(Key::Escape);
    tab(2);
    key(" ".into());
    assert_eq!(take(), ["dismiss", "capture"]);
    ui.set_connection(Connection::Offline);
    draw(&window);
    special(Key::Escape);
    assert_eq!(take(), ["dismiss"]);

    // While a command is on its way nothing sends another, and the keyboard stays where it was.
    fill(&ui);
    ui.set_page(0);
    draw(&window);
    tab(2);
    ui.set_sending(true);
    draw(&window);
    key(" ".into());
    tab(1);
    key(" ".into());
    assert_eq!(take(), ["mic 0"], "the settings are not sent as a command");
    ui.set_sending(false);
    draw(&window);
    show_page(1);
    show_page(0);
    tab(2);
    ui.set_sending(true);
    draw(&window);
    ui.set_sending(false);
    draw(&window);
    key(" ".into());
    assert_eq!(take(), ["save"]);

    // The chosen target is not chosen again. The picker goes away with another one, and only then
    // gives the keyboard back.
    let click = |x, y| {
        let position = LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        for event in [
            WindowEvent::PointerMoved { position },
            WindowEvent::PointerPressed { position, button },
            WindowEvent::PointerReleased { position, button },
        ] {
            ui.window().dispatch_event(event);
        }
        draw(&window);
    };
    let (fullscreen, chosen) = ((90.0, 122.0), (190.0, 122.0));
    for mode in [0, 2] {
        fill(&ui);
        show_page(8);
        // Back, Close, four chips, the picker.
        tab(7);
        click(chosen.0, chosen.1);
        assert!(take().is_empty());
        click(fullscreen.0, fullscreen.1);
        assert_eq!(take(), ["mode 0"]);
        ui.set_sending(true);
        draw(&window);
        ui.set_mode(mode);
        draw(&window);
        ui.set_sending(false);
        draw(&window);
        special(Key::Escape);
        assert_eq!(take(), ["dismiss"]);
        show_page(1);
    }
    fill(&ui);
    show_page(8);
    tab(3);
    ui.set_mode(2);
    draw(&window);
    key(" ".into());
    assert_eq!(take(), ["mode 0"], "a chip keeps the keyboard");

    // The side, and a shortcut: Esc only ends the wait for its keys.
    fill(&ui);
    show_page(4);
    tab(4);
    key(" ".into());
    assert_eq!(take(), ["side 1"]);
    // It is saved: the control is off for a moment and keeps the keyboard.
    ui.set_config_busy(true);
    draw(&window);
    ui.set_config_busy(false);
    draw(&window);
    key(" ".into());
    assert_eq!(take(), ["side 1"]);
    tab(1);
    key(" ".into());
    special(Key::DownArrow);
    special(Key::DownArrow);
    special(Key::Return);
    assert_eq!(take(), ["monitor 2"]);
    show_page(2);
    tab(3);
    key(" ".into());
    assert_eq!(ui.get_hotkey_capture(), 1);
    save(&window, "press-keys");
    key("k".into());
    assert_eq!(take(), ["key 1 k"]);
    special(Key::Escape);
    assert_eq!(ui.get_hotkey_capture(), 0);
    assert!(take().is_empty());
    special(Key::Escape);
    assert_eq!(take(), ["dismiss"]);
    ui.set_config_note("".into());

    // The tray menu shortcut is the last one; Delete reaches it like any key.
    fill(&ui);
    show_page(1);
    show_page(2);
    tab(9);
    key(" ".into());
    assert_eq!(ui.get_hotkey_capture(), 7);
    assert!(ui.get_config_note().contains("Delete"));
    save(&window, "press-keys-tray-menu");
    special(Key::Delete);
    assert_eq!(take(), ["key 7 \u{7f}"]);
    special(Key::Escape);
    ui.set_config_note("".into());

    // The switch button, after the two buttons of the capture; when it goes away the keyboard stays.
    fill(&ui);
    show_page(1);
    show_page(0);
    ui.set_switch_action("Back to game".into());
    ui.set_switch_note("Capturing Display 2, not the game".into());
    draw(&window);
    save(&window, "switched");
    tab(5);
    key(" ".into());
    assert_eq!(take(), ["switch false"]);
    ui.set_switch_action("".into());
    draw(&window);
    special(Key::Escape);
    assert_eq!(take(), ["dismiss"]);

    // The second source and its switches: Back, Close, four chips, the picker, then these.
    fill(&ui);
    show_page(1);
    show_page(8);
    tab(8);
    key(" ".into());
    special(Key::Return);
    assert_eq!(take(), ["second 0"]);
    for _ in 0..2 {
        tab(1);
        key(" ".into());
    }
    assert_eq!(take(), ["flag 10 true", "flag 11 true"]);
    save(&window, "capture-switch-source");
    ui.set_second_missing(true);
    save(&window, "capture-second-missing");
    ui.set_second_missing(false);

    // Switch source and the monitor are the last shortcuts and can be removed like the one above them.
    fill(&ui);
    show_page(1);
    show_page(2);
    tab(10);
    key(" ".into());
    assert_eq!(ui.get_hotkey_capture(), 8);
    assert!(ui.get_config_note().contains("Delete"));
    special(Key::Escape);
    tab(11);
    key(" ".into());
    assert_eq!(ui.get_hotkey_capture(), 9);
    special(Key::Escape);
    ui.set_config_note("".into());

    // Quality: Back, Close, the presets, the formats.
    fill(&ui);
    show_page(1);
    show_page(6);
    tab(2);
    for _ in 0..6 {
        tab(1);
        key(" ".into());
    }
    let chips = [
        "preset 0", "preset 1", "preset 2", "format 0", "format 1", "format 2",
    ];
    assert_eq!(take(), chips);

    // The storage limit is only stored by Enter or its button: Back, Close, the folder and its
    // two buttons, then the limit.
    fill(&ui);
    show_page(1);
    show_page(7);
    tab(6);
    key("9".into());
    assert!(take().is_empty(), "not while typing");
    key("\n".into());
    let entered = take();
    assert!(
        entered.len() == 1 && entered[0].starts_with("limit ") && entered[0].contains('9'),
        "{entered:?}"
    );
    tab(1);
    key(" ".into());
    assert_eq!(take(), entered);

    // Every notification setting from top to bottom: Back, Close, then the controls.
    fill(&ui);
    show_page(9);
    tab(2);
    for _ in 0..9 {
        tab(1);
        key(" ".into());
    }
    let switches: Vec<String> = [1, 2, 20, 21, 22, 23, 24, 25, 26]
        .iter()
        .map(|flag| format!("flag {flag} false"))
        .collect();
    assert_eq!(take(), switches);
    tab(1);
    key(" ".into());
    special(Key::DownArrow);
    special(Key::Return);
    assert_eq!(take(), ["position 3"]);
    assert_eq!(ui.get_notification_position(), 3);
    tab(1);
    key(" ".into());
    special(Key::End);
    special(Key::Return);
    assert_eq!(take(), ["seconds 14"]);
    // Switched off from elsewhere, the control with the keyboard does not keep it dead.
    ui.set_notifications(false);
    draw(&window);
    key(" ".into());
    assert!(take().is_empty());
    special(Key::Escape);
    assert_eq!(take(), ["dismiss"]);
    // Only the two switches above are left, and of them only the first works.
    show_page(1);
    show_page(9);
    tab(3);
    key(" ".into());
    tab(1);
    key(" ".into());
    assert_eq!(take(), ["flag 1 true", "back"]);
    // Windows places and times its own notifications.
    ui.set_notifications(true);
    ui.set_overlay_notifications(false);
    show_page(1);
    show_page(9);
    tab(11);
    key(" ".into());
    tab(1);
    key(" ".into());
    assert_eq!(take(), ["flag 26 false", "back"]);

    // The monitor from top to bottom: Back, Close, then the controls.
    fill(&ui);
    show_page(1);
    show_page(10);
    save(&window, "monitor");
    tab(2);
    for _ in 0..3 {
        tab(1);
        key(" ".into());
    }
    assert_eq!(take(), ["monitor 0 0", "monitor 0 1", "monitor 0 2"]);
    tab(1);
    key(" ".into());
    special(Key::Home);
    special(Key::Return);
    assert_eq!(take(), ["monitor 1 0"]);
    tab(1);
    key(" ".into());
    assert_eq!(take(), ["flag 12 false"]);
    for _ in 0..6 {
        tab(1);
        key(" ".into());
    }
    let places: Vec<String> = (0..6).map(|place| format!("monitor 2 {place}")).collect();
    assert_eq!(take(), places);
    for _ in 0..3 {
        tab(1);
        special(Key::LeftArrow);
        special(Key::Home);
        special(Key::End);
    }
    let slid = [
        "monitor 3 12",
        "monitor 3 10",
        "monitor 3 18",
        "monitor 4 95",
        "monitor 4 40",
        "monitor 4 100",
        "monitor 5 75",
        "monitor 5 0",
        "monitor 5 100",
    ];
    assert_eq!(take(), slid);
    tab(1);
    key(" ".into());
    assert_eq!(ui.get_hotkey_capture(), 9);
    special(Key::Escape);
    ui.set_config_note("".into());
    tab(12);
    save(&window, "monitor-focus");
    show_page(1);
    show_page(10);
    tab(18);
    key(" ".into());
    assert_eq!(take(), ["flag 13 true"]);
    // At the lowest detail there is no graph.
    ui.set_monitor(ModelRc::from([1, 0, 0, 13, 100, 80, 0]));
    ui.set_monitor_detail(0);
    show_page(1);
    show_page(10);
    save(&window, "monitor-fps-only");
    tab(7);
    key(" ".into());
    assert_eq!(take(), ["monitor 2 0"]);

    // The edge towards the game is marked, the one of the screen is not.
    show_page(1);
    let line = Rgb8Pixel::new(0x2a, 0x33, 0x40);
    for right in [false, true] {
        ui.set_right_side(right);
        let Picture { size, pixels } = draw(&window);
        let row = (size.height - 1) * size.width;
        let (left, inner) = (row as usize, (row + size.width - 1) as usize);
        assert_eq!(
            (pixels[left] == line, pixels[inner] == line),
            (right, !right)
        );
    }
    ui.set_right_side(false);

    // With what a game does differently, and a format the running capture does not record.
    ui.set_overrides(
        "valheim has its own settings: 50 Mbps, microphone off. Change them in the Latch app under Games."
            .into(),
    );
    ui.set_microphone_overridden(true);
    ui.set_format(1);
    ui.set_format_warning("This capture records H.264. HEVC applies to the next one.".into());
    for oled in [false, true] {
        ui.global::<Theme>().set_oled(oled);
        let theme = if oled { "oled" } else { "blue-grey" };
        for (width, height, scale, name) in [
            (380, 720, 1.0, "1x"),
            (570, 720, 1.5, "1.5x"),
            (380, 480, 1.0, "small"),
        ] {
            resize(width, height, scale);
            for (page, file, _) in PAGES {
                show_page(page);
                save(&window, &format!("{theme}-{name}-{file}"));
            }
        }
    }
    ui.global::<Theme>().set_oled(false);

    // On a low screen the last control of a long page comes into view with the keyboard.
    show_page(5);
    assert!(!shows_focus_ring(&draw(&window)));
    special(Key::Backtab);
    std::thread::sleep(Duration::from_millis(500));
    assert!(shows_focus_ring(&draw(&window)));
    save(&window, "small-audio-last-control");
    special(Key::PageDown);
    special(Key::PageDown);
    save(&window, "small-audio-end");

    fill(&ui);
    show_page(9);
    special(Key::Backtab);
    std::thread::sleep(Duration::from_millis(500));
    assert!(shows_focus_ring(&draw(&window)));
    save(&window, "small-notifications-end");

    resize(380, 720, 1.0);
    show_page(0);
    ui.set_recording(true);
    ui.set_detail("Recording, 4:05".into());
    ui.set_problem("The disk is full.".into());
    ui.set_notice("no replay session is active".into());
    draw(&window);
    save(&window, "recording-problem");
    ui.set_notice("".into());
    ui.set_problem("".into());
    ui.set_recording(false);
    ui.set_capturing(false);
    ui.set_replay_on(false);
    ui.set_headline("Not capturing".into());
    ui.set_detail("Waiting for: fullscreen game".into());
    save(&window, "idle");
}
