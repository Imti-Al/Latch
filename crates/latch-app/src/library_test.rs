//! The library and the player without a window, for what scripts cannot do from outside: clicks and the
//! wheel with Ctrl or Shift held, and a pointer that rests on something.

use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{
    EventLoopProxy, Key, Platform, PointerEventButton, WindowAdapter, WindowEvent,
};
use slint::{
    ComponentHandle, EventLoopError, LogicalPosition, Model, PhysicalSize, PlatformError,
    Rgb8Pixel, SharedString,
};

use crate::{App, Editor, Library, drag, editor, gallery, trim};

type Task = Box<dyn FnOnce() + Send>;

#[derive(Clone, Default)]
struct Tasks(Arc<Mutex<Vec<Task>>>);

impl EventLoopProxy for Tasks {
    fn quit_event_loop(&self) -> Result<(), EventLoopError> {
        Ok(())
    }
    fn invoke_from_event_loop(&self, task: Task) -> Result<(), EventLoopError> {
        self.0.lock().unwrap().push(task);
        Ok(())
    }
}

struct Headless(Rc<MinimalSoftwareWindow>, Instant, Tasks);

impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
    fn duration_since_start(&self) -> Duration {
        self.1.elapsed()
    }
    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(self.2.clone()))
    }
}

const SIZE: PhysicalSize = PhysicalSize {
    width: 1200,
    height: 760,
};

pub struct Page {
    pub ui: App,
    window: Rc<MinimalSoftwareWindow>,
    tasks: Tasks,
}

impl Page {
    /// Slint keeps its platform for the thread, so there is one page in a process.
    pub fn open() -> Self {
        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        let tasks = Tasks::default();
        let platform = Headless(window.clone(), Instant::now(), tasks.clone());
        slint::platform::set_platform(Box::new(platform)).unwrap();
        let ui = App::new().unwrap();
        window.set_size(SIZE);
        ui.show().unwrap();
        gallery::connect(&ui);
        editor::connect(&ui);
        Self { ui, window, tasks }
    }

    /// Runs what is due.
    pub fn run(&self) {
        let tasks = std::mem::take(&mut *self.tasks.0.lock().unwrap());
        tasks.into_iter().for_each(|task| task());
        slint::platform::update_timers_and_animations();
    }

    /// Runs what is due and draws the window.
    pub fn turn(&self) -> Vec<Rgb8Pixel> {
        self.window.request_redraw();
        self.turn_if_changed().unwrap()
    }

    /// The same, but only if something looks different now.
    pub fn turn_if_changed(&self) -> Option<Vec<Rgb8Pixel>> {
        self.run();
        let size = self.ui.window().size();
        let mut pixels = Vec::new();
        let drawn = self.window.draw_if_needed(|renderer| {
            pixels.resize((size.width * size.height) as usize, Rgb8Pixel::default());
            renderer.render(&mut pixels, size.width as usize);
        });
        drawn.then_some(pixels)
    }

    pub fn until(&self, what: &str, done: impl Fn(&Library) -> bool) {
        let start = Instant::now();
        while !done(&self.ui.global::<Library>()) {
            assert!(start.elapsed() < Duration::from_secs(20), "{what}");
            self.turn_if_changed();
            std::thread::sleep(Duration::from_millis(5));
        }
        (0..3).for_each(|_| drop(self.turn()));
    }

    pub fn send(&self, event: WindowEvent) {
        self.ui.window().dispatch_event(event);
    }

    /// The middle of a preview in the first row.
    fn place(&self, index: usize) -> LogicalPosition {
        let view = self.ui.global::<Library>();
        let left = 186.0 + 1.0 + 204.0 + 1.0 + 16.0;
        let step = view.get_tile() + view.get_gap();
        LogicalPosition::new(left + step * index as f32 + 60.0, 230.0)
    }

    fn click(&self, position: LogicalPosition, held: Option<Key>) {
        let text = held.map(SharedString::from);
        if let Some(text) = text.clone() {
            self.send(WindowEvent::KeyPressed { text });
        }
        let button = PointerEventButton::Left;
        self.send(WindowEvent::PointerMoved { position });
        self.send(WindowEvent::PointerPressed { position, button });
        self.send(WindowEvent::PointerReleased { position, button });
        if let Some(text) = text {
            self.send(WindowEvent::KeyReleased { text });
        }
        (0..3).for_each(|_| drop(self.turn()));
    }

    /// Presses there, moves by so much and lets go.
    fn drag(&self, position: LogicalPosition, right: f32) {
        let button = PointerEventButton::Left;
        self.send(WindowEvent::PointerMoved { position });
        self.send(WindowEvent::PointerPressed { position, button });
        for part in 1..=4 {
            let x = position.x + right * part as f32 / 4.0;
            let position = LogicalPosition::new(x, position.y);
            self.send(WindowEvent::PointerMoved { position });
        }
        let position = LogicalPosition::new(position.x + right, position.y);
        self.send(WindowEvent::PointerReleased { position, button });
        (0..3).for_each(|_| drop(self.turn()));
    }

    fn wheel(&self, position: LogicalPosition, up: bool, held: Option<Key>) {
        let text = held.map(SharedString::from);
        if let Some(text) = text.clone() {
            self.send(WindowEvent::KeyPressed { text });
        }
        self.send(WindowEvent::PointerMoved { position });
        self.send(WindowEvent::PointerScrolled {
            position,
            delta_x: 0.0,
            delta_y: if up { 60.0 } else { -60.0 },
        });
        if let Some(text) = text {
            self.send(WindowEvent::KeyReleased { text });
        }
        (0..3).for_each(|_| drop(self.turn()));
    }

    fn selected(&self) -> Vec<bool> {
        let files = self.ui.global::<Library>().get_files();
        files.iter().map(|file| file.selected).collect()
    }
}

#[test]
fn files_are_selected_with_held_keys_and_play_under_the_pointer() {
    if std::env::var_os("LATCH_TEST_PAGE").is_some() {
        return select_and_hover();
    }
    let folder = std::env::temp_dir().join(format!("latch-page-{}", std::process::id()));
    let game = folder.join("out").join("game");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::create_dir_all(folder.join("Latch")).unwrap();
    let config = serde_json::json!({ "output_directory": folder.join("out") });
    std::fs::write(folder.join(r"Latch\config.json"), config.to_string()).unwrap();
    let sample = trim::tests::sample("page", trim::tests::NVENC);
    for day in 1..=3 {
        let name = format!("game_2026-01-0{day}_03-04-05_Replay.mkv");
        std::fs::copy(&sample, game.join(name)).unwrap();
    }
    // Neither the user's engine nor their settings. The environment belongs to the whole process, so
    // the page gets one of its own.
    let test = "library_test::files_are_selected_with_held_keys_and_play_under_the_pointer";
    let page = std::process::Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--nocapture"])
        .env("LATCH_TEST_PAGE", "1")
        .env("LATCH_PIPE", r"\\.\pipe\latch-test-page")
        .env("APPDATA", &folder)
        .output()
        .unwrap();
    std::fs::remove_dir_all(&folder).unwrap();
    std::fs::remove_dir_all(sample.parent().unwrap()).unwrap();
    let said = String::from_utf8_lossy(&page.stderr);
    assert!(page.status.success(), "{said}");
}

fn select_and_hover() {
    let page = Page::open();
    gallery::set_appearance(&page.ui, Default::default());
    gallery::refresh(&page.ui.as_weak());
    page.until("the files appear", |view| view.get_files().row_count() == 3);
    page.ui.global::<Library>().invoke_select_view(2);
    page.until("three in a row", |view| view.get_columns() >= 3);

    page.click(page.place(0), Some(Key::Control));
    assert_eq!(page.selected(), [true, false, false]);
    assert!(
        !page.ui.global::<Library>().get_bar(),
        "one file needs none"
    );
    page.click(page.place(2), Some(Key::Shift));
    assert_eq!(page.selected(), [true; 3]);
    assert!(page.ui.global::<Library>().get_bar());
    page.click(page.place(1), Some(Key::Control));
    assert_eq!(page.selected(), [true, false, true]);
    page.click(page.place(1), None);
    assert_eq!((page.selected(), page.ui.get_page()), (vec![false; 3], 0));

    // Beside the files, under them and in the sidebar.
    for (x, y) in [(700.0, 26.0), (700.0, 600.0), (300.0, 600.0)] {
        page.click(page.place(0), Some(Key::Control));
        page.click(LogicalPosition::new(x, y), None);
        assert_eq!(page.selected(), [false; 3], "{x} {y}");
    }

    page.send(WindowEvent::PointerMoved {
        position: page.place(1),
    });
    page.until("a preview plays", |view| view.get_preview() == 1);
    let first = page.ui.global::<Library>().get_preview_share();
    page.until("it goes on", |view| view.get_preview_share() > first);
    page.send(WindowEvent::PointerMoved {
        position: page.place(2),
    });
    page.until("the next one plays", |view| view.get_preview() == 2);
    page.send(WindowEvent::PointerExited);
    page.until("it ends", |view| view.get_preview() == -1);

    drag_out(&page);
    use_the_wheel_in_the_player(&page);
}

fn drag_out(page: &Page) {
    let (ui, view) = (&page.ui, page.ui.global::<Library>());
    let nothing = |what: &str| {
        assert_eq!((drag::asked(), ui.get_page()), (None, 0), "{what}");
    };
    // A chat could not play it.
    page.drag(page.place(0), 20.0);
    nothing("a recording stays");
    assert!(ui.get_notice().contains("MP4"));

    // Only for dragging: they need no content.
    let folder = PathBuf::from(std::env::var_os("APPDATA").unwrap()).join(r"out\game");
    for name in ["a", "b"] {
        let old = format!("game_2025-01-01_03-04-05_{name}.mp4");
        std::fs::write(folder.join(old), "x").unwrap();
    }
    gallery::refresh(&ui.as_weak());
    page.until("they appear", |view| view.get_files().row_count() == 5);
    view.set_query("2025".into());
    view.invoke_search("2025".into());
    page.until("the MP4s are left", |view| {
        view.get_files().row_count() == 2
    });
    page.drag(page.place(0), 20.0);
    let files = drag::asked().expect("a drag begins");
    assert!(files.len() == 1 && files[0].extension().unwrap() == "mp4");
    assert_eq!(
        (ui.get_page(), page.selected()),
        (0, vec![false; 2]),
        "it is no click"
    );
    page.click(page.place(0), Some(Key::Control));
    page.click(page.place(1), Some(Key::Control));
    page.drag(page.place(1), -20.0);
    assert_eq!(
        drag::asked().map(|files| files.len()),
        Some(2),
        "all that is selected"
    );
    assert_eq!(page.selected(), [true; 2]);
    page.drag(page.place(0), 3.0);
    nothing("a click with an unsteady hand is no drag");
    assert_ne!(page.selected(), [true; 2], "but a click");
    let (position, button) = (page.place(0), PointerEventButton::Right);
    page.send(WindowEvent::PointerPressed { position, button });
    let position = LogicalPosition::new(position.x + 30.0, position.y);
    page.send(WindowEvent::PointerMoved { position });
    nothing("only the left button drags");
    page.send(WindowEvent::PointerReleased { position, button });
    page.send(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    page.send(WindowEvent::KeyReleased {
        text: Key::Escape.into(),
    });
    (0..3).for_each(|_| drop(page.turn()));
    view.invoke_clear_search();
    for name in ["a", "b"] {
        std::fs::remove_file(folder.join(format!("game_2025-01-01_03-04-05_{name}.mp4"))).unwrap();
    }
    gallery::refresh(&ui.as_weak());
    page.until("the recordings are left", |view| {
        view.get_files().row_count() == 3
    });
}

fn use_the_wheel_in_the_player(page: &Page) {
    let editor = page.ui.global::<Editor>();
    editor.invoke_set_volume(0.0);
    page.click(page.place(0), None);
    page.until("the player opens", |_| editor.get_duration() > 5.0);
    editor.set_editing(true);
    page.until("both tracks have a lane", |_| {
        editor.get_tracks().row_count() == 2
    });
    let levels = || -> Vec<i32> {
        let tracks = editor.get_tracks();
        tracks.iter().map(|track| track.percent as i32).collect()
    };
    // The picture is as wide as the window leaves room; the timeline is right below it.
    let left = 186.0 + 1.0 + 16.0;
    let picture = (SIZE.width as f32 - left - 16.0 - 287.0) / 16.0 * 9.0;
    let lane = |index: f32| {
        let top = 50.0 + picture + 8.0 + 1.0 + 20.0;
        LogicalPosition::new(left + 400.0, top + 54.0 * index + 27.0)
    };
    page.wheel(lane(1.0), true, Some(Key::Control));
    page.wheel(lane(1.0), true, Some(Key::Control));
    page.wheel(lane(0.0), false, Some(Key::Control));
    assert_eq!(levels(), [95, 110]);
    let whole = editor.get_span();
    assert_eq!(whole, editor.get_duration(), "Ctrl does not zoom");
    page.wheel(lane(0.0), true, None);
    page.wheel(lane(0.0), true, None);
    let (from, span) = (editor.get_from(), editor.get_span());
    assert!(from > 0.0 && span < whole, "{from} {span}");
    page.wheel(lane(0.0), false, Some(Key::Shift));
    assert!(editor.get_from() > from && editor.get_span() == span);
    assert_eq!(levels(), [95, 110], "only Ctrl changes a level");

    // Playback has its own volume, over the picture and at the speaker.
    page.wheel(LogicalPosition::new(left + 300.0, 200.0), true, None);
    assert!((editor.get_volume() - 0.05).abs() < 0.001);
    assert_eq!(levels(), [95, 110]);

    // One waveform for both keeps their difference.
    editor.invoke_combine(true);
    (0..3).for_each(|_| drop(page.turn()));
    page.wheel(lane(0.0), true, Some(Key::Control));
    editor.invoke_combine(false);
    let [game, microphone] = levels()[..] else {
        panic!("{:?}", levels());
    };
    assert!(game > 95 && microphone > 110 && (100 * microphone / game - 115).abs() <= 1);

    // Letters go into the name of the file until another control is used.
    let type_letter = || {
        let text = SharedString::from("i");
        page.send(WindowEvent::KeyPressed { text: text.clone() });
        page.send(WindowEvent::KeyReleased { text });
        (0..3).for_each(|_| drop(page.turn()));
    };
    // Between the tabs and the export button, where the choices have no buttons.
    let field = (150..640).step_by(8).find(|y| {
        page.click(LogicalPosition::new(1180.0, *y as f32), None);
        editor.get_typing()
    });
    assert!(field.is_some(), "the field of the name can be clicked");
    let name = editor.get_name();
    type_letter();
    assert_eq!(editor.get_name().len(), name.len() + 1);
    assert!(!editor.get_marked());
    page.click(lane(0.0), None);
    type_letter();
    assert!(editor.get_marked() && editor.get_name().len() != name.len() + 2);
    editor.set_editing(false);
    page.ui.invoke_navigate(0);
}
