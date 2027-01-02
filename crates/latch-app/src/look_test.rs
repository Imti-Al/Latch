//! Every page without a window, with real files: the smallest window in all sizes, high-DPI scales,
//! what is shown when something is missing, and the way through the pages with the keyboard. With
//! `LATCH_LOOK` naming a folder it saves pictures of all of them (PPM files).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use latch_shared::{Appearance, EngineConfig, InterfaceSize, Theme as Colours};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, Model, PhysicalSize, Rgb8Pixel, SharedString};

use crate::library_test::Page;
use crate::share_page::PAGE;
use crate::{Editor, Library, Settings, Share, gallery, settings, trim};

const SIZES: [(InterfaceSize, &str); 3] = [
    (InterfaceSize::Compact, "compact"),
    (InterfaceSize::Normal, "normal"),
    (InterfaceSize::Roomy, "roomy"),
];

/// Left by 1280 x 720 at 150 %, less a title bar of 31 and a task bar of 48.
const LEAST_SCREEN: (f32, f32) = (853.0, 401.0);

const PAGES: [(i32, &str); 9] = [
    (1, "capture"),
    (5, "games"),
    (2, "audio"),
    (3, "shortcuts"),
    (8, "storage"),
    (7, "appearance"),
    (11, "monitor"),
    (9, "notifications"),
    (4, "general"),
];

struct Look {
    page: Page,
    folder: PathBuf,
}

impl std::ops::Deref for Look {
    type Target = Page;
    fn deref(&self) -> &Page {
        &self.page
    }
}

impl Look {
    fn size(&self, width: f32, height: f32, scale: f32) {
        self.send(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        let pixels = |length: f32| (length * scale).round() as u32;
        self.ui
            .window()
            .set_size(PhysicalSize::new(pixels(width), pixels(height)));
        self.settle();
    }

    /// Until nothing on the screen has changed for a while; the pictures come from another thread.
    fn settle(&self) -> Vec<Rgb8Pixel> {
        self.quiet_for(Duration::from_millis(200))
    }

    fn quiet_for(&self, time: Duration) -> Vec<Rgb8Pixel> {
        let (start, mut quiet) = (Instant::now(), Instant::now());
        self.turn();
        while quiet.elapsed() < time && start.elapsed() < Duration::from_secs(10) {
            std::thread::sleep(Duration::from_millis(5));
            if self.turn_if_changed().is_some() {
                quiet = Instant::now();
            }
        }
        self.turn()
    }

    fn save(&self, name: &str) {
        let Some(folder) = std::env::var_os("LATCH_LOOK") else {
            return;
        };
        let size = self.ui.window().size();
        let mut file = format!("P6\n{} {}\n255\n", size.width, size.height).into_bytes();
        file.extend(self.settle().iter().flat_map(|p| [p.r, p.g, p.b]));
        std::fs::write(Path::new(&folder).join(format!("{name}.ppm")), file).unwrap();
    }

    /// Draws nothing yet.
    fn press(&self, text: impl Into<SharedString>) {
        let text = text.into();
        self.send(WindowEvent::KeyPressed { text: text.clone() });
        self.send(WindowEvent::KeyReleased { text });
        self.run();
    }

    fn key(&self, text: impl Into<SharedString>) {
        self.press(text);
        // What it shows can do something in turn.
        self.turn();
        self.run();
    }

    fn with(&self, held: Key, text: impl Into<SharedString>) {
        let held = SharedString::from(held);
        self.send(WindowEvent::KeyPressed { text: held.clone() });
        self.key(text);
        self.send(WindowEvent::KeyReleased { text: held });
    }

    fn library(&self) -> Library<'_> {
        self.ui.global()
    }

    fn appearance(&self, size: InterfaceSize, theme: Colours) {
        let appearance = Appearance {
            size,
            theme,
            ..Default::default()
        };
        settings::show_appearance(&self.ui, appearance);
        settings::pretend(
            &self.ui,
            EngineConfig {
                appearance,
                overlay_sidebar: true,
                ..Default::default()
            },
        );
        if self.library().get_loaded() {
            gallery::show(&self.ui);
        }
    }

    /// Reads the folder again.
    fn scan(&self) {
        self.library().set_loaded(false);
        gallery::refresh(&self.ui.as_weak());
        self.until("the folder is read", |view| view.get_loaded());
        self.settle();
    }

    fn configure(&self, output: &Path) {
        let config = serde_json::json!({ "output_directory": output });
        std::fs::write(self.folder.join(r"Latch\config.json"), config.to_string()).unwrap();
    }

    /// The first file, once it is there.
    fn play(&self, index: i32) {
        self.library().invoke_click(index, false, false);
        let editor = self.ui.global::<Editor>();
        self.until("the player opens", |_| editor.get_duration() > 5.0);
        editor.invoke_toggle();
        self.settle();
    }
}

#[test]
fn every_page_fits_and_can_be_used_with_the_keyboard() {
    if let Some(folder) = std::env::var_os("LATCH_TEST_LOOK") {
        return look(folder.into());
    }
    let folder = std::env::temp_dir().join(format!("latch-look-{}", std::process::id()));
    let out = folder.join("out");
    for name in [
        "Latch",
        r"out\valheim",
        r"out\a game with quite a long name",
    ] {
        std::fs::create_dir_all(folder.join(name)).unwrap();
    }
    let sample = trim::tests::sample("look", trim::tests::NVENC);
    let games = [("valheim", 1..=5), ("a game with quite a long name", 3..=8)];
    for (game, days) in games {
        for day in days {
            let kind = if day % 2 == 0 { "" } else { "_Replay" };
            let name = format!(r"{game}\{game}_2026-01-0{day}_03-04-05{kind}.mkv");
            std::fs::copy(&sample, out.join(name)).unwrap();
        }
    }
    let broken = out.join(r"valheim\valheim_2026-01-09_03-04-05_Replay.mkv");
    std::fs::write(broken, vec![7; 50_000]).unwrap();
    apart("every_page_fits_and_can_be_used_with_the_keyboard", &folder);
    let _ = std::fs::remove_dir_all(sample.parent().unwrap());
}

/// Runs the test again with neither the user's engine nor their settings, as in `library_test`.
fn apart(test: &str, folder: &Path) {
    let test = format!("look_test::{test}");
    let page = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test.as_str(), "--exact", "--nocapture"])
        .env("LATCH_TEST_LOOK", folder)
        .env("LATCH_PIPE", r"\\.\pipe\latch-test-look")
        .env("APPDATA", folder)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(folder);
    let said = String::from_utf8_lossy(&page.stderr);
    assert!(page.status.success(), "{said}");
    eprintln!("{said}");
}

#[test]
fn the_share_dialog_fits_and_closes_with_the_keyboard() {
    if let Some(folder) = std::env::var_os("LATCH_TEST_LOOK") {
        return share_dialog(folder.into());
    }
    let folder = std::env::temp_dir().join(format!("latch-look-share-{}", std::process::id()));
    let games = folder.join(r"out\valheim");
    std::fs::create_dir_all(&games).unwrap();
    std::fs::create_dir_all(folder.join("Latch")).unwrap();
    let sample = trim::tests::sample("look-share", trim::tests::NVENC);
    std::fs::copy(
        &sample,
        games.join("valheim_2026-01-01_03-04-05_Replay.mkv"),
    )
    .unwrap();
    // The newer one, so first in the list. Only its size matters: over what Discord takes.
    let large = std::fs::File::create(games.join("valheim_2026-01-02_03-04-05_Clip.mp4")).unwrap();
    large.set_len(21 << 20).unwrap();
    drop(large);
    apart(
        "the_share_dialog_fits_and_closes_with_the_keyboard",
        &folder,
    );
    let _ = std::fs::remove_dir_all(sample.parent().unwrap());
}

#[test]
fn the_monitor_page_and_the_questions_about_the_hook() {
    if let Some(folder) = std::env::var_os("LATCH_TEST_LOOK") {
        return monitor_and_hook(folder.into());
    }
    let folder = std::env::temp_dir().join(format!("latch-look-monitor-{}", std::process::id()));
    std::fs::create_dir_all(folder.join("Latch")).unwrap();
    std::fs::create_dir_all(folder.join("out")).unwrap();
    apart("the_monitor_page_and_the_questions_about_the_hook", &folder);
}

fn monitor_and_hook(folder: PathBuf) {
    let look = Look {
        page: Page::open(),
        folder,
    };
    look.configure(&look.folder.join("out"));
    settings::connect(&look.ui);
    let ui = &look.ui;
    let page = ui.global::<Settings>();
    let config = |hook: bool| {
        let mut config = EngineConfig {
            allow_hook_with_anti_cheat: hook,
            ..Default::default()
        };
        config.monitor.view = latch_shared::MonitorView::Panel;
        config.status_indicators.recording = true;
        config.status_indicators.replay = true;
        for exe in ["Ironvale.exe", "Pinewood.exe"] {
            config.game_profiles.push(latch_shared::GameProfile {
                exe: exe.into(),
                ..Default::default()
            });
        }
        config
    };
    let status = |access| latch_shared::EngineStatus {
        fps_access: access,
        protected_programs: vec![latch_shared::ProtectedProgram {
            exe: "ironvale".into(),
            evidence: "file EasyAntiCheat".into(),
        }],
        ..Default::default()
    };
    let show = |config: EngineConfig| {
        // A change before this one fails without an engine, and must not do so later on.
        look.until("the last change is answered", |_| settings::idle());
        crate::STATUS.set(Some(status(latch_shared::FpsAccess::NotAllowed)));
        crate::show_status(ui);
        settings::pretend(ui, config);
    };

    look.size(1160.0, 1320.0, 1.0);
    show(config(false));
    ui.invoke_navigate(11);
    look.save("monitor");
    walk(&look, "monitor");
    // Off at the lowest detail, where there is no graph.
    page.invoke_set_monitor(1, 0);
    look.save("monitor-fps-only");
    for (access, name) in [
        (latch_shared::FpsAccess::SignInAgain, "sign-in"),
        (latch_shared::FpsAccess::Allowed, "allowed"),
    ] {
        settings::show_status(ui, Some(&status(access)));
        look.save(&format!("monitor-{name}"));
    }

    // An engine that refuses, here none at all, leaves the switch off and says why.
    show(config(false));
    ui.set_notice("".into());
    page.invoke_set_fps_access(true);
    look.until("the refusal", |_| !ui.get_notice().is_empty());
    assert!(!page.get_fps_without_hook());

    // The setting is found although its card is closed.
    show(config(false));
    ui.invoke_navigate(1);
    look.save("hook-closed");
    page.invoke_search("anti-cheat allow".into());
    page.invoke_open_result(0);
    look.settle();
    assert!(page.get_advanced() && ui.get_page() == 1);
    look.save("hook-found");
    let width = ui.window().size().width as usize;
    let stops = |count: usize| -> Vec<_> {
        (0..count)
            .map(|_| {
                let before = look.settle();
                look.press(Key::Tab);
                ring(&before, &look.settle(), width)
            })
            .collect()
    };
    // Cancel has the keyboard: Enter changes nothing.
    page.invoke_set_hook_with_anti_cheat(true);
    look.save("hook-question");
    assert!(page.get_asking() && page.get_asks_for_hook());
    let round = stops(4);
    assert!(round[0].is_some() && round[0] != round[1]);
    assert_eq!(round[..2], round[2..], "Tab stays in the question");
    look.key(Key::Return);
    assert!(!page.get_asking() && !page.get_hook_with_anti_cheat());
    page.invoke_set_hook_with_anti_cheat(true);
    look.settle();
    look.key(Key::Tab);
    look.key(Key::Return);
    assert!(!page.get_asking() && page.get_hook_with_anti_cheat());
    look.save("hook-allowed");

    show(config(true));
    ui.invoke_navigate(5);
    page.invoke_open_game(1);
    look.save("hook-game-without-anti-cheat");
    assert!(!page.get_hook().possible);
    page.invoke_set_game_hook(true);
    assert!(!page.get_asking(), "nothing to allow");
    page.invoke_close_game();
    page.invoke_open_game(0);
    look.save("hook-game-off");
    page.invoke_set_game_hook(true);
    look.save("hook-game-question");
    // Without the tick there is only Cancel, and Enter on it changes nothing.
    let round = stops(4);
    assert!(round[0].is_some() && round[0] != round[1]);
    assert_eq!(round[..2], round[2..], "Tab stays in the question");
    look.key(Key::Return);
    assert!(!page.get_asking() && !page.get_hook().on);
    page.invoke_set_game_hook(true);
    look.settle();
    look.key(Key::Tab);
    look.key(" ");
    look.save("hook-game-ticked");
    assert!(page.get_asking());
    look.key(Key::Tab);
    look.key(Key::Tab);
    look.key(Key::Return);
    assert!(!page.get_asking() && page.get_hook().on && page.get_hook().used);
    // There is no engine to keep the change.
    let hooked = || {
        let mut config = config(true);
        config.game_profiles[0].hook_despite_anti_cheat = true;
        config
    };
    show(hooked());
    look.save("hook-game-on");
    page.invoke_close_game();
    look.save("hook-games");
    ui.invoke_navigate(1);
    page.set_advanced(true);
    look.save("hook-allowed-used");
    ui.invoke_navigate(5);
    page.invoke_open_game(0);
    page.invoke_set_game_hook(false);
    assert!(!page.get_hook().on && !page.get_asking());
    look.settle();
    // The tick is not remembered.
    show(config(true));
    page.invoke_set_game_hook(true);
    look.settle();
    look.key(Key::Tab);
    look.key(Key::Tab);
    look.key(Key::Return);
    assert!(!page.get_hook().on);
    look.key(Key::Escape);

    for (size, name) in SIZES {
        look.appearance(size, Colours::BlueGrey);
        let mut config = config(true);
        config.appearance.size = size;
        show(config);
        look.size(ui.get_least_width(), ui.get_least_height(), 1.0);
        ui.invoke_navigate(1);
        page.invoke_set_hook_with_anti_cheat(true);
        look.save(&format!("min-{name}-hook-question"));
        look.key(Key::Escape);
        ui.invoke_navigate(5);
        page.invoke_open_game(0);
        page.invoke_set_game_hook(true);
        look.save(&format!("min-{name}-hook-game-question"));
        look.key(Key::Escape);
        look.size(ui.get_least_width(), 1400.0, 1.0);
        ui.invoke_navigate(11);
        look.save(&format!("tall-{name}-monitor"));
    }
}

/// Never copies: that would replace the user's clipboard.
fn share_dialog(folder: PathBuf) {
    let look = Look {
        page: Page::open(),
        folder,
    };
    look.configure(&look.folder.join("out"));
    settings::connect(&look.ui);
    crate::share_page::connect(&look.ui);
    look.size(1200.0, 760.0, 1.0);
    look.appearance(InterfaceSize::Normal, Colours::BlueGrey);
    look.scan();
    let (ui, view, share) = (&look.ui, look.library(), look.ui.global::<Share>());
    let least = |size, theme| {
        look.appearance(size, theme);
        look.size(ui.get_least_width(), ui.get_least_height(), 1.0);
    };
    least(InterfaceSize::Normal, Colours::BlueGrey);
    view.invoke_act(0, "share".into());
    assert!(share.get_open());
    look.save("min-dialog-share-none");
    look.key(Key::Escape);
    ui.invoke_navigate(PAGE);
    look.save("min-settings-integrations-none");
    // A build without the ID of the application, as for others.
    let could = share.get_can_connect();
    share.set_can_connect(false);
    look.save("min-settings-integrations-public");
    if !could {
        // Even past the button that is off.
        share.invoke_connect();
        assert!(!share.get_connecting());
    }
    share.set_can_connect(could);
    let long = "A channel with quite a long name for its row, which goes on";
    for (index, name) in ["Clips", long, "Raid", "Friends", "Highlights", "Six"]
        .iter()
        .enumerate()
    {
        share.invoke_add_link("https://discord.com/api/webhooks/123/test-token".into());
        assert!(!share.get_message_warn(), "{}", share.get_message());
        let row = share.get_editing();
        assert!(row >= 0, "a new one is named first");
        share.invoke_rename(row, (*name).into());
        assert_eq!(
            (share.get_editing(), share.get_rows().row_count()),
            (-1, index + 1)
        );
    }
    // Another order must not give the name being typed to another one.
    share.set_editing(5);
    share.invoke_favourite(3);
    assert_eq!(share.get_editing(), -1);
    assert!(share.get_rows().row_data(0).unwrap().favourite);

    for (size, name) in SIZES {
        least(size, Colours::BlueGrey);
        ui.invoke_navigate(0);
        for (index, kind) in [(0, "mp4"), (1, "mkv")] {
            view.invoke_act(index, "share".into());
            look.until(kind, |_| share.get_open());
            assert_eq!(share.get_converts(), kind == "mkv");
            assert_eq!(share.get_warning().contains("Discord"), kind == "mp4");
            share.invoke_tick(1);
            assert_eq!(share.get_ticked(), 1);
            look.save(&format!("min-{name}-dialog-share-{kind}"));
            look.key(Key::Escape);
            assert!(!share.get_open(), "{kind}");
        }
        ui.invoke_navigate(PAGE);
        look.save(&format!("min-{name}-settings-integrations"));
        share.invoke_ask_remove(0);
        look.save(&format!("min-{name}-dialog-remove"));
        look.key(Key::Escape);
        assert_eq!(share.get_removing(), "");
    }

    look.size(1000.0, 760.0, 1.0);
    walk(&look, "integrations");
    ui.invoke_navigate(0);
    look.key(Key::Escape);
    look.key(Key::RightArrow);
    look.key(Key::RightArrow);
    look.settle();
    let file = view.get_file_focused();
    assert!(file >= 0);
    look.key("s");
    look.settle();
    assert!(share.get_open(), "S shares the file");
    walk(&look, "share");
    assert!(share.get_open());
    look.key(Key::Escape);
    look.settle();
    assert_eq!((share.get_open(), view.get_file_focused()), (false, file));

    share.set_upload_text("Sending a.mp4 to Clips, 40 %".into());
    share.set_progress(0.4);
    share.set_uploading(true);
    look.save("bar-sending");
    share.set_uploading(false);
    share.set_result("Raid: 21 MB is too large for this destination.".into());
    share.set_result_warn(true);
    share.set_can_shrink(true);
    look.save("bar-refused");
    share.set_result("".into());

    let editor = ui.global::<Editor>();
    view.invoke_act(1, "export".into());
    look.until("the player opens", |_| editor.get_duration() > 5.0);
    editor.set_saved_names(crate::model(vec![
        "valheim_2026-01-01_03-04-05_Replay.mp4".into(),
    ]));
    editor.set_saved_more("18 MB, 0:06 long".into());
    editor.set_saved(true);
    look.save("export-saved");
}

fn look(folder: PathBuf) {
    let page = Page::open();
    let look = Look { page, folder };
    let out = look.folder.join("out");
    look.configure(&out);
    settings::connect(&look.ui);
    look.size(1200.0, 760.0, 1.0);
    look.appearance(InterfaceSize::Normal, Colours::BlueGrey);
    assert!(!look.library().get_loaded());
    look.save("state-loading");
    // The details show no pictures. The tiles must not say then that no file has one.
    look.library().invoke_select_view(4);
    look.scan();
    look.library().invoke_select_view(0);
    let files = look.library().get_files();
    assert!(
        files.iter().all(|file| !file.blank),
        "pictures not loaded yet"
    );

    // A real project, for the page with the projects.
    look.library().invoke_select_folder(0);
    look.settle();
    look.play(2);
    let editor = look.ui.global::<Editor>();
    editor.invoke_seek_to(1.0);
    look.settle();
    editor.invoke_mark_here(false);
    editor.invoke_seek_to(3.0);
    look.settle();
    editor.invoke_mark_here(true);
    look.settle();
    look.ui.invoke_navigate(0);
    look.scan();
    assert_eq!(look.library().get_folders().row_data(5).unwrap().count, "1");

    smallest_windows(&look);
    scales(&look);
    keyboard(&look);
    vanishing(&look);
    states(&look, &out);
}

fn smallest_windows(look: &Look) {
    let ui = &look.ui;
    for (size, name) in SIZES {
        look.appearance(size, Colours::BlueGrey);
        let (width, height) = (ui.get_least_width(), ui.get_least_height());
        assert!(width <= LEAST_SCREEN.0 && height <= LEAST_SCREEN.1);
        look.size(width, height, 1.0);
        ui.invoke_navigate(0);
        let view = look.library();
        // The tallest state card, with the sidebar as icons and, in the narrowest window that can
        // open it, with its words.
        let status = latch_shared::EngineStatus {
            capturing: true,
            recording: true,
            replay_enabled: true,
            executable: Some("valheim.exe".into()),
            can_switch_source: true,
            second_source: Some("Display 2".into()),
            switching_source: true,
            ..Default::default()
        };
        // The game has closed and the display stays captured: there is no button, the note must show.
        let sidebar = |second: Option<&str>| {
            crate::STATUS.set(Some(latch_shared::EngineStatus {
                can_switch_source: false,
                switching_source: false,
                second_source: second.map(Into::into),
                ..status.clone()
            }));
            crate::show_status(ui);
            let picture = look.settle();
            let rows = picture.chunks(width.round() as usize);
            rows.flat_map(|row| &row[..54]).copied().collect::<Vec<_>>()
        };
        let quiet = sidebar(None);
        assert!(
            sidebar(Some("Display 2")) != quiet,
            "no sign of the display"
        );
        assert_eq!(ui.get_switch_action(), "");
        assert!(ui.get_switch_note().contains("Display 2"));
        look.save(&format!("min-{name}-switch-closed"));
        look.size(1120.0, height, 1.0);
        look.save(&format!("open-{name}-switch-closed"));
        look.size(width, height, 1.0);
        // Also with the longest action, which has no note.
        crate::STATUS.set(Some(latch_shared::EngineStatus {
            second_source: None,
            switching_source: false,
            ..status.clone()
        }));
        crate::show_status(ui);
        look.size(1120.0, height, 1.0);
        look.save(&format!("open-{name}-switch-offer"));
        look.size(width, height, 1.0);
        crate::STATUS.set(Some(status.clone()));
        crate::show_status(ui);
        look.save(&format!("min-{name}-switch"));
        look.size(1120.0, height, 1.0);
        look.save(&format!("open-{name}-switch"));
        look.size(1120.0, 760.0, 1.0);
        look.save(&format!("tall-{name}-switch"));
        crate::STATUS.set(None);
        crate::show_status(ui);
        look.size(width, height, 1.0);
        look.appearance(size, Colours::BlueGrey);
        for (index, place) in ["date", "large", "small", "list", "details"]
            .iter()
            .enumerate()
        {
            view.invoke_select_view(index as i32);
            look.save(&format!("min-{name}-library-{place}"));
        }
        view.invoke_select_view(0);
        view.invoke_select_all();
        look.save(&format!("min-{name}-library-selected"));
        view.invoke_end_selection();
        view.invoke_select_folder(5);
        look.save(&format!("min-{name}-projects"));
        view.invoke_select_folder(-1);
        look.save(&format!("min-{name}-games-page"));
        view.invoke_select_folder(0);
        for (page, settings) in PAGES {
            ui.invoke_navigate(page);
            look.save(&format!("min-{name}-settings-{settings}"));
        }
        look.size(width, 1300.0, 1.0);
        for (page, settings) in PAGES {
            ui.invoke_navigate(page);
            look.save(&format!("tall-{name}-settings-{settings}"));
        }
        let mut config = EngineConfig::default();
        config
            .game_profiles
            .push(serde_json::from_str(r#"{"exe":"valheim.exe"}"#).unwrap());
        settings::pretend(ui, config);
        settings::show_appearance(
            ui,
            Appearance {
                size,
                ..Default::default()
            },
        );
        ui.invoke_navigate(5);
        ui.global::<Settings>().invoke_open_game(0);
        look.save(&format!("tall-{name}-settings-game"));
        look.size(width, height, 1.0);
        ui.invoke_navigate(0);
        look.settle();
        for (dialog, action) in [(1, "info"), (2, "rename"), (3, "export"), (0, "delete")] {
            match action {
                "export" => {
                    view.invoke_select_all();
                    view.invoke_act(-2, action.into());
                }
                _ => view.invoke_act(2, action.into()),
            }
            look.until(action, |view| match dialog {
                0 => ui.get_confirming(),
                _ => view.get_dialog() == dialog,
            });
            look.save(&format!("min-{name}-dialog-{action}"));
            look.key(Key::Escape);
            assert!(view.get_dialog() == 0 && !ui.get_confirming(), "{action}");
            view.invoke_end_selection();
        }
        look.play(2);
        look.save(&format!("min-{name}-player"));
        let editor = ui.global::<Editor>();
        editor.set_editing(true);
        look.save(&format!("min-{name}-editing"));
        editor.set_tab(1);
        look.save(&format!("min-{name}-editing-details"));
        editor.set_side(false);
        look.save(&format!("min-{name}-editing-wide"));
        editor.set_side(true);
        editor.set_editing(false);
        ui.invoke_navigate(0);
        look.settle();
    }
}

fn scales(look: &Look) {
    look.appearance(InterfaceSize::Normal, Colours::BlueGrey);
    for scale in [1.0, 1.25, 1.5, 2.0, 3.0] {
        look.size(860.0, 420.0, scale);
        for view in 0..4 {
            look.library().invoke_select_view(view);
            let view = look.library();
            let wide = view.get_picture_width() * scale;
            let high = view.get_picture_height() * scale;
            // The second file is in view in each of them; the newest one has no picture.
            let exact = || {
                let size = view.get_files().row_data(1).unwrap().picture.size();
                (size.width as f32 - wide).abs() + (size.height as f32 - high).abs() < 0.01
            };
            let what = format!("a picture of {wide} x {high} at {scale}");
            look.until(&what, |_| exact());
        }
        look.library().invoke_select_view(0);
        look.save(&format!("scale-{scale}-library"));
        look.ui.invoke_navigate(4);
        look.save(&format!("scale-{scale}-settings"));
        look.ui.invoke_navigate(0);
        look.settle();
        look.play(2);
        look.ui.global::<Editor>().set_editing(true);
        look.save(&format!("scale-{scale}-editing"));
        look.ui.global::<Editor>().set_editing(false);
        look.ui.invoke_navigate(0);
        look.settle();
    }
}

/// Where the focus ring is: the box around what has its colour now and had another one before. Only
/// what is two pixels thick counts: the thinner borders of selected controls move when a page scrolls.
fn ring(before: &[Rgb8Pixel], after: &[Rgb8Pixel], width: usize) -> Option<[usize; 4]> {
    let accent = Rgb8Pixel::new(0x5a, 0xa7, 0xff);
    let new = before.iter().zip(after).enumerate();
    let thick = |at: usize| {
        let block = [at, at + 1, at + width, at + width + 1];
        block.iter().all(|at| after.get(*at) == Some(&accent))
    };
    let new = new.filter(|(at, (old, new))| **new == accent && **old != accent && thick(*at));
    let places: Vec<_> = new.map(|(at, _)| (at % width, at / width)).collect();
    if places.len() < 12 {
        return None;
    }
    let (x, y): (Vec<_>, Vec<_>) = places.into_iter().unzip();
    let ends = |all: &[usize]| (*all.iter().min().unwrap(), *all.iter().max().unwrap());
    let ((left, right), (top, bottom)) = (ends(&x), ends(&y));
    Some([left, top, right - left, bottom - top])
}

/// The list moved below the ring: the next stop is where the last one was, so its ring is not new.
fn scrolled_below(
    before: &[Rgb8Pixel],
    after: &[Rgb8Pixel],
    width: usize,
    last: [usize; 4],
) -> bool {
    let accent = Rgb8Pixel::new(0x5a, 0xa7, 0xff);
    let [left, top, wide, high] = last;
    let inside = |at: usize| {
        (left..=left + wide).contains(&(at % width)) && (top..=top + high).contains(&(at / width))
    };
    let ring: Vec<_> = (0..before.len())
        .filter(|at| before[*at] == accent && inside(*at))
        .collect();
    let kept = ring.iter().filter(|at| after[**at] == accent).count();
    before != after && ring.len() >= 12 && kept * 10 >= ring.len() * 9
}

/// Goes through the page with Tab until it comes round, and tells every stop.
fn walk(look: &Look, name: &str) -> Vec<[usize; 4]> {
    let width = look.ui.window().size().width as usize;
    let mut before = look.settle();
    let mut stops: Vec<[usize; 4]> = Vec::new();
    let mut pictures = Vec::new();
    let mut hidden = 0;
    for _ in 0..60 {
        look.press(Key::Tab);
        // A list scrolls to what has the focus.
        let mut after = look.quiet_for(Duration::from_millis(50));
        let mut stop = ring(&before, &after, width);
        // On a busy machine the scrolling can pause for longer than that.
        for _ in 0..10 {
            if stop.is_some() {
                break;
            }
            after = look.quiet_for(Duration::from_millis(150));
            stop = ring(&before, &after, width);
        }
        match stop {
            // A page that scrolls back to its first stop changes too much for it to be known again.
            Some(stop) if stops.len() > 2 && stops[..2].contains(&stop) => {
                eprintln!("{name}: {} stops, {hidden} unseen", stops.len());
                // On a page that has scrolled another control can be where an earlier one was, so a
                // stop is the same only if the whole picture is.
                let same = |one: usize, other: usize| {
                    stops[one] == stops[other] && pictures[one] == pictures[other]
                };
                let trap = (1..stops.len()).find(|at| (0..*at).any(|earlier| same(earlier, *at)));
                assert_eq!(trap, None, "{name}: {stops:?}");
                assert_eq!(hidden, 0, "{name}: {stops:?}");
                return stops;
            }
            Some(stop) => {
                stops.push(stop);
                pictures.push(after.clone());
            }
            None if stops
                .last()
                .is_some_and(|last| scrolled_below(&before, &after, width, *last)) => {}
            None => {
                hidden += 1;
                eprintln!("{name}: nothing seen after {:?}", stops.last());
            }
        }
        before = after;
    }
    panic!("{name}: Tab does not come round: {stops:?}");
}

fn keyboard(look: &Look) {
    let ui = &look.ui;
    look.size(1000.0, 760.0, 1.0);
    let view = look.library();
    walk(look, "library");
    look.key(Key::Escape);
    for (page, name) in PAGES {
        ui.invoke_navigate(page);
        walk(look, name);
    }

    // The question before a reset keeps the keyboard until it is answered. The sidebar is on here,
    // so the page "General" differs from its defaults.
    ui.invoke_navigate(4);
    look.settle();
    let settings = ui.global::<Settings>();
    assert_eq!(settings.get_resettable().row_data(4), Some(true));
    settings.invoke_ask_reset();
    assert!(settings.get_asking());
    look.save("dialog-reset");
    let width = ui.window().size().width as usize;
    let stops: Vec<_> = (0..4)
        .map(|_| {
            let before = look.settle();
            look.press(Key::Tab);
            ring(&before, &look.settle(), width)
        })
        .collect();
    assert!(stops[0].is_some() && stops[1].is_some() && stops[0] != stops[1]);
    assert_eq!(stops[..2], stops[2..], "Tab stays in the question");
    look.key(Key::Escape);
    assert!(!settings.get_asking(), "Esc closes the question");
    ui.invoke_navigate(0);
    look.settle();

    // The menu, a dialog and the player give the keyboard back to the file.
    look.key(Key::RightArrow);
    look.key(Key::RightArrow);
    look.settle();
    let file = view.get_file_focused();
    assert!(file >= 0);
    look.with(Key::Shift, Key::F10);
    assert_eq!(view.get_file_focused(), -1, "the menu has the keyboard");
    look.save("menu-with-the-keyboard");
    look.key(Key::Escape);
    assert_eq!(view.get_file_focused(), file);
    look.key(Key::F2);
    assert_eq!(view.get_dialog(), 2);
    assert_eq!(walk(look, "rename").len(), 3, "Tab stays in the dialog");
    look.key(Key::Escape);
    look.settle();
    assert_eq!((view.get_dialog(), view.get_file_focused()), (0, file));
    look.key(Key::Delete);
    assert!(ui.get_confirming());
    look.key(Key::Escape);
    look.settle();
    assert_eq!(
        (ui.get_confirming(), view.get_file_focused()),
        (false, file)
    );
    look.key(Key::Return);
    let editor = ui.global::<Editor>();
    look.until("the player opens", |_| editor.get_duration() > 5.0);
    editor.invoke_toggle();
    walk(look, "player");
    look.key(Key::Escape);
    look.key("e");
    assert!(editor.get_editing());
    look.settle();
    walk(look, "editing");
    look.key(Key::Escape);
    // In a wide, low window the side panel changes the width of the row below the picture, not its place.
    look.size(1500.0, 620.0, 1.0);
    let controls = |side: bool| -> Vec<Rgb8Pixel> {
        editor.set_side(side);
        let picture = look.settle();
        look.save(&format!("editing-side-{side}"));
        let row = picture.chunks(1500).skip(620 - 44);
        row.flat_map(|line| &line[..720]).copied().collect()
    };
    let same = controls(true) == controls(false);
    editor.set_side(true);
    look.size(1000.0, 760.0, 1.0);
    look.settle();
    assert!(same, "the side panel moves the controls");
    look.key(Key::Escape);
    look.key(Key::Escape);
    assert!(!editor.get_editing());
    look.key(Key::Escape);
    look.settle();
    assert_eq!((ui.get_page(), view.get_file_focused()), (0, file));

    // A row of the navigation keeps the keyboard, and Esc leaves the page of a game.
    look.key(Key::Escape);
    look.key(Key::Tab);
    look.key(Key::Tab);
    look.key(Key::Tab);
    look.key(Key::Return);
    assert_ne!(ui.get_page(), 0, "the third row opens the settings");
    look.with(Key::Shift, Key::Backtab);
    look.key(Key::Return);
    assert_eq!(ui.get_page(), 0, "the one before it the library");
}

/// What has the keyboard goes away without the user: the keys must go on working.
fn vanishing(look: &Look) {
    let (ui, view) = (&look.ui, look.library());
    let editor = ui.global::<Editor>();
    let alive = |what: &str| {
        look.key(Key::RightArrow);
        look.settle();
        assert!(view.get_file_focused() >= 0, "{what}");
        look.key(Key::Escape);
    };
    ui.invoke_navigate(0);
    look.key(Key::Escape);
    alive("before");

    // The switch goes away while it has the keyboard.
    let asked = std::rc::Rc::new(std::cell::Cell::new(None));
    let heard = asked.clone();
    ui.on_switch_source(move |second| heard.set(Some(second)));
    ui.set_capturing(true);
    ui.set_can_save(false);
    ui.set_switch_action("Show display or window".into());
    ui.set_switch_second(true);
    look.settle();
    // Save replay is off and left out, so the fifth stop is Record and the sixth the switch.
    (0..6).for_each(|_| look.key(Key::Tab));
    look.key(Key::Return);
    assert_eq!(asked.get(), Some(true), "the switch is pressed");
    ui.set_switch_action("".into());
    look.settle();
    alive("the button of the switch");
    ui.set_capturing(false);
    look.settle();

    // The capture ends, in the order of `show_status`.
    let saves = std::rc::Rc::new(std::cell::Cell::new(0));
    let counted = saves.clone();
    ui.on_save_replay(move || counted.set(counted.get() + 1));
    ui.set_capturing(true);
    ui.set_can_save(true);
    look.settle();
    (0..5).for_each(|_| look.key(Key::Tab));
    look.key(Key::Return);
    assert_eq!(saves.get(), 1, "the fifth stop saves the replay");
    ui.set_capturing(false);
    ui.set_can_save(false);
    look.settle();
    alive("the button of the capture");

    // The search hides a selected file and the bar with it.
    view.invoke_click(0, true, false);
    view.invoke_click(1, true, false);
    look.settle();
    assert!(view.get_bar());
    look.with(Key::Control, "f");
    look.key("q");
    look.settle();
    assert!(!view.get_bar());
    look.key("u");
    assert!(view.get_query() == "qu", "the search field keeps it");
    look.key(Key::Escape);
    look.key(Key::Escape);
    view.invoke_end_selection();
    view.invoke_clear_search();
    look.settle();

    // Only a key that opens something brings the user back to the file.
    look.key(Key::RightArrow);
    look.settle();
    look.key("q");
    assert!(!view.get_by_key(), "a key without a meaning");
    look.key(Key::Escape);

    // The controls of the fullscreen are hidden: Tab only shows them.
    look.play(2);
    editor.set_full(true);
    editor.invoke_toggle();
    look.until("the controls hide", |_| !editor.get_awake());
    look.key(Key::Tab);
    assert!(editor.get_awake());
    look.key(Key::Escape);
    assert!(!editor.get_full(), "Esc leaves the fullscreen");
    look.key(Key::Escape);
    assert!(ui.get_page() == 0, "and then the player");
    editor.set_full(false);
    ui.invoke_navigate(0);
    look.settle();

    // The folder is back.
    let out = look.folder.join("out");
    look.configure(&out.join("gone"));
    look.scan();
    look.key(Key::Escape);
    look.with(Key::Shift, Key::Backtab);
    look.with(Key::Shift, Key::Backtab);
    look.configure(&out);
    look.key(Key::Return);
    look.until("the folder is read again", |view| !view.get_unreadable());
    look.settle();
    alive("Try again");
}

fn states(look: &Look, out: &Path) {
    let (ui, view) = (&look.ui, look.library());
    let shows = |title: &str| assert_eq!(view.get_empty_title(), title);
    look.size(1000.0, 600.0, 1.0);
    look.appearance(InterfaceSize::Normal, Colours::BlueGrey);
    ui.invoke_navigate(0);

    view.invoke_select_filter(3);
    shows("Nothing matches this filter");
    look.save("state-filter");
    view.invoke_search("nothing like it".into());
    shows("No match for \"nothing like it\"");
    look.save("state-search");
    view.invoke_clear_search();
    view.invoke_show_all();
    assert!(view.get_files().row_count() > 5);
    for (folder, title) in [
        (2, "No edits yet"),
        (3, "No favourites yet"),
        (4, "No screenshots yet"),
    ] {
        view.invoke_select_folder(folder);
        shows(title);
        look.save(&format!("state-empty-{folder}"));
    }
    view.invoke_select_folder(0);
    look.settle();
    assert!(view.get_files().row_data(0).unwrap().blank, "no picture");
    look.save("state-no-picture");
    view.invoke_click(0, false, false);
    look.until("it cannot be played", |_| ui.get_notice() != "");
    look.save("state-unplayable");
    ui.invoke_navigate(0);

    // The recording of the project goes away.
    view.invoke_select_folder(5);
    let edited = std::fs::read_dir(out.join("a game with quite a long name")).unwrap();
    let edited = edited.flatten().map(|entry| entry.path());
    let project = edited.filter(|path| path.extension().is_some_and(|end| end == "latch"));
    let project = project.last().expect("the project is beside its recording");
    std::fs::remove_file(project.with_extension("")).unwrap();
    look.scan();
    assert_eq!(
        view.get_files().row_data(0).unwrap().second,
        "Recording missing"
    );
    view.invoke_click(0, false, false);
    look.save("state-recording-missing");
    ui.invoke_navigate(0);

    ui.global::<Settings>().set_query("xyz".into());
    ui.invoke_navigate(4);
    ui.global::<Settings>().set_query("xyz".into());
    look.save("state-no-setting");
    ui.global::<Settings>().set_query("".into());
    crate::show_status(ui);
    look.save("state-engine-off");
    // It answers after all.
    ui.set_notice(crate::NOT_STARTED.into());
    crate::STATUS.set(Some(Default::default()));
    crate::show_status(ui);
    assert_eq!(ui.get_notice(), "");
    crate::STATUS.set(None);
    settings::pretend(ui, EngineConfig::default());

    let page = ui.global::<Settings>();
    ui.invoke_navigate(4);
    page.set_installed(true);
    page.set_version("0.1.0-alpha.1".into());
    for (state, text) in [
        (0, "This is the newest version."),
        (2, "Version 0.1.0-alpha.2 is available."),
        (3, "Downloading 42 %"),
        (4, "Version 0.1.0-alpha.2 is ready to install."),
    ] {
        page.set_update_state(state);
        page.set_update_text(text.into());
        look.save(&format!("state-update-{state}"));
    }
    settings::ask_update(ui);
    look.save("state-update-question");
    page.invoke_answer(false);
    page.set_update_state(0);

    ui.invoke_navigate(0);
    view.invoke_select_folder(0);
    look.settle();
    look.play(2);
    let editor = ui.global::<Editor>();
    editor.set_editing(true);
    look.settle();
    editor.set_tab(0);
    editor.set_failure("There is not enough space on the drive.".into());
    look.save("state-export-failed");
    editor.set_editing(false);
    ui.invoke_navigate(0);

    look.configure(&out.join("gone"));
    look.scan();
    shows("The library folder is missing");
    assert!(view.get_unreadable());
    assert_eq!(gallery::folder(), out.join("gone"), "for \"Open folder\"");
    look.save("state-folder-missing");
    // A file instead of a folder cannot be listed.
    let file = look.folder.join("file");
    std::fs::write(&file, "").unwrap();
    look.configure(&file);
    look.scan();
    shows("The library folder cannot be read");
    look.save("state-folder-unreadable");
    let empty = look.folder.join("empty");
    std::fs::create_dir_all(&empty).unwrap();
    look.configure(&empty);
    look.scan();
    assert!(!view.get_unreadable());
    for (folder, title) in [
        (0, "No videos yet"),
        (1, "No captures yet"),
        (5, "No projects yet"),
        (-1, "No games yet"),
    ] {
        view.invoke_select_folder(folder);
        shows(title);
        look.save(&format!("state-empty-{folder}"));
    }
}
