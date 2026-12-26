//! Every page without a window, with real files: the smallest window in all sizes, high-DPI scales,
//! what is shown when something is missing, and the way through the pages with the keyboard. With
//! `LATCH_LOOK` naming a folder it saves pictures of all of them (PPM files).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use latch_shared::{Appearance, EngineConfig, InterfaceSize, Theme as Colours};
use slint::platform::{Key, WindowEvent};
use slint::{ComponentHandle, Model, PhysicalSize, Rgb8Pixel, SharedString};

use crate::library_test::Page;
use crate::{Editor, Library, Settings, gallery, settings, trim};

const SIZES: [(InterfaceSize, &str); 3] = [
    (InterfaceSize::Compact, "compact"),
    (InterfaceSize::Normal, "normal"),
    (InterfaceSize::Roomy, "roomy"),
];

/// Left by 1280 x 720 at 150 %, less a title bar of 31 and a task bar of 48.
const LEAST_SCREEN: (f32, f32) = (853.0, 401.0);

const PAGES: [(i32, &str); 8] = [
    (1, "capture"),
    (5, "games"),
    (2, "audio"),
    (3, "shortcuts"),
    (8, "storage"),
    (7, "appearance"),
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
    // Neither the user's engine nor their settings, as in `library_test`.
    let test = "look_test::every_page_fits_and_can_be_used_with_the_keyboard";
    let page = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture"])
        .env("LATCH_TEST_LOOK", &folder)
        .env("LATCH_PIPE", r"\\.\pipe\latch-test-look")
        .env("APPDATA", &folder)
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&folder);
    let _ = std::fs::remove_dir_all(sample.parent().unwrap());
    let said = String::from_utf8_lossy(&page.stderr);
    assert!(page.status.success(), "{said}");
    eprintln!("{said}");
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

/// Where the focus ring is: the box around what has its colour now and had another one before.
fn ring(before: &[Rgb8Pixel], after: &[Rgb8Pixel], width: usize) -> Option<[usize; 4]> {
    let accent = Rgb8Pixel::new(0x5a, 0xa7, 0xff);
    let new = before.iter().zip(after).enumerate();
    let new = new.filter(|(_, (old, new))| **new == accent && **old != accent);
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
                let trap = (1..stops.len()).find(|at| stops[..*at].contains(&stops[*at]));
                assert_eq!(trap, None, "{name}: {stops:?}");
                assert_eq!(hidden, 0, "{name}: {stops:?}");
                return stops;
            }
            Some(stop) => stops.push(stop),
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
