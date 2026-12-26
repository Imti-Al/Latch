//! The shared controls without a window: keyboard, disabled state, and pictures of all of them in both
//! themes and three sizes when `LATCH_CONTROLS` names a folder (PPM files).

use std::rc::Rc;
use std::time::{Duration, Instant};

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Key, Platform, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{Color, ComponentHandle, LogicalPosition, PhysicalSize, Rgb8Pixel, SharedString};

slint::slint! {
    import { Button, Card, Chips, Dropdown, Heading, IconButton, ListRow, MenuEntry, Note, PopupMenu, Separator, SettingRow, Slider, TextField, Tile, Toggle } from "../../latch-shared/ui/controls.slint";
    import { Icon, Icons } from "../../latch-shared/ui/icons.slint";
    import { Theme } from "../../latch-shared/ui/theme.slint";
    export { Theme }

    export component Gallery inherits Window {
        background: Theme.background;
        default-font-family: "Segoe UI";
        in property <bool> enabled: true;
        in-out property <int> presses;
        in-out property <bool> on;
        in-out property <int> chip;
        in-out property <int> choice: 1;
        in-out property <float> level: 0.5;
        in-out property <string> name;
        in-out property <int> menu-choice: -1;
        in property <bool> picking;
        in-out property <int> picked: 0;
        in-out property <int> unhandled;
        in-out property <string> held;
        in property <int> summon;
        public function open-menu() { menu.show-at(20px, 60px); }
        keys := FocusScope {
            focus-on-tab-navigation: false;
            init => { self.focus(); }
            key-pressed(event) => { if (event.text == Key.Tab) { return reject; } root.unhandled += 1; return accept; }
            VerticalLayout {
                padding: Theme.pad;
                spacing: Theme.gap;
                alignment: start;
                Card {
                    Heading { text: "Controls"; }
                    HorizontalLayout {
                        spacing: 8px;
                        alignment: start;
                        Button { text: "Save replay"; icon: Icons.save; primary: true; enabled: root.enabled; summon: root.summon; clicked => { root.presses += 1; root.held = (self.ctrl ? "c" : "") + (self.shift ? "s" : ""); } }
                        Button { text: "Record"; enabled: root.enabled; clicked => { root.presses += 10; } }
                        Button { text: "Loop"; active: true; enabled: root.enabled; }
                        Button { text: "Disabled"; enabled: false; }
                        IconButton { text: "Play"; icon: Icons.play; enabled: root.enabled; }
                        IconButton { text: "Panel"; icon: Icons.panel; active: true; enabled: root.enabled; }
                    }
                    Separator { }
                    Toggle { text: "Show notifications"; checked: root.on; enabled: root.enabled; toggled(value) => { root.on = value; } }
                    Separator { }
                    SettingRow {
                        name: "Size";
                        explanation: "How much fits on the screen.";
                        Chips { label: "Size"; options: ["Compact", "Normal", "Roomy"]; selected: root.chip; enabled: root.enabled; picked(index) => { root.chip = index; } }
                    }
                    Separator { }
                    HorizontalLayout {
                        spacing: 8px;
                        Dropdown { model: ["Windows default (Speakers)", "Speakers", "Rec Mix (input)"]; current-index <=> root.choice; enabled: root.enabled; }
                        TextField { placeholder-text: "photoshop, blender"; text <=> root.name; enabled: root.enabled; }
                        Slider { name: "Volume"; value: root.level; enabled: root.enabled; picked(value) => { root.level = value; } }
                    }
                    Note { text: "Not connected."; warn: true; }
                }
                HorizontalLayout {
                    spacing: Theme.gap;
                    alignment: start;
                    VerticalLayout {
                        width: 190px;
                        spacing: 2px;
                        alignment: start;
                        ListRow { text: "All videos"; icon: Icons.all; detail: "13"; selected: true; }
                        ListRow { text: "Captures"; icon: Icons.capture; detail: "9"; fresh: true; }
                        ListRow { text: "Favourites"; icon: Icons.star; detail: "3"; }
                    }
                    Tile { width: Theme.tile; text: "Lost in the swamp"; info: "Valheim · 21:04 · Replay · 298 MB"; length: "1:00"; fresh: true; }
                    Tile { width: Theme.tile; text: "Troll ambush"; info: "Valheim · 20:58 · Clip · 84 MB"; length: "0:22"; favourite: true; selected: true; selecting: true; }
                }
                GridLayout {
                    spacing: 9px;
                    for row[y] in [
                        [Icons.library, Icons.settings, Icons.all, Icons.capture, Icons.edits, Icons.star, Icons.screenshot, Icons.project, Icons.game, Icons.down, Icons.right, Icons.back, Icons.collapse, Icons.panel, Icons.save, Icons.by-date, Icons.large-grid, Icons.small-grid, Icons.list, Icons.details],
                        [Icons.select, Icons.tick, Icons.play, Icons.pause, Icons.volume, Icons.muted, Icons.fullscreen, Icons.split, Icons.loop, Icons.plus, Icons.minus, Icons.close, Icons.delete, Icons.folder, Icons.microphone, Icons.keyboard, Icons.storage, Icons.appearance, Icons.general, Icons.rename, Icons.info],
                    ]: Row { for icon in row: Icon { path: icon; tint: Theme.text; } }
                }
            }
        }
        if root.picking: Dropdown { x: 20px; y: 60px; width: 200px; model: ["One", "Two", "Three"]; current-index <=> root.picked; }
        menu := PopupMenu {
            entries: [{ text: "Play", icon: Icons.play, keys: "Enter" }, { text: "Edit", icon: Icons.edits, keys: "E" }, { text: "Delete", icon: Icons.delete, keys: "Del", line: true }];
            picked(index) => { root.menu-choice = index; }
        }
    }
}

struct Headless(Rc<MinimalSoftwareWindow>, Instant);
impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
    fn duration_since_start(&self) -> Duration {
        self.1.elapsed()
    }
}

const SIZE: PhysicalSize = PhysicalSize {
    width: 900,
    height: 640,
};

fn draw(window: &MinimalSoftwareWindow) -> Vec<Rgb8Pixel> {
    slint::platform::update_timers_and_animations();
    let mut pixels = vec![Rgb8Pixel::default(); (SIZE.width * SIZE.height) as usize];
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        renderer.render(&mut pixels, SIZE.width as usize);
    });
    pixels
}

fn save(window: &MinimalSoftwareWindow, name: &str) {
    if let Some(folder) = std::env::var_os("LATCH_CONTROLS") {
        let mut file = format!("P6\n{} {}\n255\n", SIZE.width, SIZE.height).into_bytes();
        file.extend(draw(window).iter().flat_map(|p| [p.r, p.g, p.b]));
        std::fs::write(std::path::Path::new(&folder).join(name), file).unwrap();
    }
}

/// The WCAG contrast of two colours, 1 to 21.
fn contrast(one: Color, other: Color) -> f64 {
    let light = |colour: Color| {
        let part = |value: u8| match f64::from(value) / 255.0 {
            value if value <= 0.04045 => value / 12.92,
            value => ((value + 0.055) / 1.055).powf(2.4),
        };
        0.2126 * part(colour.red()) + 0.7152 * part(colour.green()) + 0.0722 * part(colour.blue())
    };
    let (one, other) = (light(one), light(other));
    (one.max(other) + 0.05) / (one.min(other) + 0.05)
}

/// 4.5 for text; 3 for marks, the focus ring and borders that alone show a control.
fn colours_can_be_told_apart(theme: &Theme, name: &str) {
    let page = [
        ("background", theme.get_background()),
        ("side", theme.get_side()),
        ("surface", theme.get_surface()),
    ];
    let mut all = page.to_vec();
    all.extend([
        ("raised", theme.get_raised()),
        ("pressed", theme.get_pressed()),
        ("soft", theme.get_soft()),
    ]);
    let fills = [
        ("fill", theme.get_fill()),
        ("fill-hover", theme.get_fill_hover()),
        ("fill-pressed", theme.get_fill_pressed()),
    ];
    let pairs = [
        ("text", theme.get_text(), 4.5, &all[..]),
        ("dim", theme.get_dim(), 4.5, &all),
        ("faint", theme.get_faint(), 4.5, &all),
        ("accent", theme.get_accent(), 4.5, &all),
        ("warning", theme.get_warning(), 4.5, &all),
        ("ok", theme.get_ok(), 4.5, &all),
        ("on-fill", theme.get_on_fill(), 4.5, &fills),
        // Only marks, no text.
        ("recording", theme.get_recording(), 3.0, &all),
        ("favourite", theme.get_favourite(), 3.0, &all),
        ("outline", theme.get_outline(), 3.0, &all[..3]),
        ("fill", theme.get_fill(), 3.0, &page),
    ];
    for (front, colour, least, behind) in pairs {
        for (back, behind) in behind {
            let ratio = contrast(colour, *behind);
            assert!(ratio >= least, "{name}: {front} on {back} {ratio:.2}");
        }
    }
}

/// One test: Slint keeps its platform for the thread that set it.
#[test]
fn controls_work_with_the_keyboard_and_not_while_disabled() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(window.clone(), Instant::now()))).unwrap();
    let ui = Gallery::new().unwrap();
    window.set_size(SIZE);
    ui.show().unwrap();
    let key = |text: SharedString| {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text });
        draw(&window);
    };
    let special = |code: Key| key(code.into());
    let tab = |times| (0..times).for_each(|_| special(Key::Tab));
    let click = |x: f32, y: f32| {
        let position = LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        ui.window()
            .dispatch_event(WindowEvent::PointerMoved { position });
        ui.window()
            .dispatch_event(WindowEvent::PointerPressed { position, button });
        ui.window()
            .dispatch_event(WindowEvent::PointerReleased { position, button });
        draw(&window);
    };
    draw(&window);

    // The window's own keys work until a control has the focus, also after a click on one.
    key(" ".into());
    assert_eq!((ui.get_unhandled(), ui.get_presses()), (1, 0));
    click(70.0, 70.0);
    assert_eq!(ui.get_presses(), 1);
    key(" ".into());
    assert_eq!((ui.get_unhandled(), ui.get_presses()), (2, 1));

    // It knows the keys held during a click, and forgets them.
    for (code, held) in [(Key::Control, "c"), (Key::Shift, "s")] {
        let text = SharedString::from(code);
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        click(70.0, 70.0);
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text });
        assert_eq!(ui.get_held(), held);
    }
    click(70.0, 70.0);
    assert_eq!(ui.get_held(), "");
    (ui.set_presses(1), ui.set_unhandled(2));

    ui.set_summon(1);
    draw(&window);
    key(" ".into());
    special(Key::Return);
    assert_eq!((ui.get_unhandled(), ui.get_presses()), (2, 3));
    key("s".into());
    assert_eq!(ui.get_unhandled(), 3, "other keys reach the window");
    tab(1);
    key(" ".into());
    assert_eq!(ui.get_presses(), 13);
    save(&window, "focus.ppm");
    // Loop, not the disabled button, two icons, the switch.
    tab(4);
    key(" ".into());
    assert!(ui.get_on());
    tab(3);
    key(" ".into());
    assert_eq!(ui.get_chip(), 2);

    // The list applies a choice only with Enter; Esc keeps the old one and stays in it.
    tab(1);
    special(Key::Return);
    special(Key::DownArrow);
    save(&window, "dropdown.ppm");
    special(Key::Escape);
    assert_eq!((ui.get_choice(), ui.get_unhandled()), (1, 3));
    special(Key::Return);
    special(Key::DownArrow);
    special(Key::Return);
    assert_eq!(ui.get_choice(), 2);

    tab(1);
    key("a".into());
    key(" ".into());
    key("b".into());
    assert_eq!(ui.get_name(), "a b");
    tab(1);
    special(Key::RightArrow);
    assert!((ui.get_level() - 0.55).abs() < 0.001);
    special(Key::End);
    assert_eq!(ui.get_level(), 1.0);

    ui.invoke_open_menu();
    special(Key::UpArrow);
    save(&window, "menu.ppm");
    special(Key::Return);
    assert_eq!(ui.get_menu_choice(), 2);
    ui.invoke_open_menu();
    draw(&window);
    click(100.0, 80.0);
    draw(&window);
    assert_eq!(ui.get_menu_choice(), 0, "with the mouse");

    ui.set_picking(true);
    draw(&window);
    click(100.0, 70.0);
    // The second row of the open list.
    click(100.0, 144.0);
    draw(&window);
    assert_eq!(ui.get_picked(), 1);
    ui.set_picking(false);

    // Switched off with the focus, a control lets the window have its keys.
    ui.set_summon(2);
    draw(&window);
    ui.set_enabled(false);
    let (presses, unhandled) = (ui.get_presses(), ui.get_unhandled());
    key(" ".into());
    special(Key::Return);
    assert_eq!(
        (ui.get_presses(), ui.get_unhandled()),
        (presses, unhandled + 2)
    );
    ui.set_enabled(true);
    key(" ".into());
    assert_eq!(ui.get_presses(), presses + 1);

    ui.set_enabled(false);
    draw(&window);
    let before = (ui.get_presses(), ui.get_on(), ui.get_level());
    click(70.0, 70.0);
    special(Key::Home);
    assert_eq!(before, (ui.get_presses(), ui.get_on(), ui.get_level()));
    save(&window, "disabled.ppm");
    ui.set_enabled(true);

    for (oled, theme) in [(false, "blue-grey"), (true, "oled")] {
        ui.global::<Theme>().set_oled(oled);
        colours_can_be_told_apart(&ui.global::<Theme>(), theme);
        for (size, name) in ["compact", "normal", "roomy"].into_iter().enumerate() {
            ui.global::<Theme>().set_size(size as i32);
            let background = draw(&window)[(SIZE.width * SIZE.height - 1) as usize];
            assert_eq!(background.b, if oled { 0 } else { 0x1c });
            save(&window, &format!("{theme}-{name}.ppm"));
        }
    }
}
