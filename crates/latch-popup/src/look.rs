//! The popup without a window: keyboard, and pictures of its states in both themes at two scales when
//! `LATCH_POPUP_LOOK` names a folder (PPM files).

use std::cell::Cell;
use std::rc::Rc;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use latch_shared::{CaptureSources, CaptureTarget, EngineConfig, EngineStatus, GameProfile};
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Key, Platform, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, PhysicalSize, Rgb8Pixel, SharedString};

use super::{Choices, Popup, Theme, explorer_target, mode_target, show};

struct Headless(Rc<MinimalSoftwareWindow>, Instant);
impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
    fn duration_since_start(&self) -> Duration {
        self.1.elapsed()
    }
}

fn draw(window: &MinimalSoftwareWindow) -> (PhysicalSize, Vec<Rgb8Pixel>) {
    slint::platform::update_timers_and_animations();
    let size = window.size();
    let mut pixels = vec![Rgb8Pixel::default(); (size.width * size.height) as usize];
    window.request_redraw();
    window.draw_if_needed(|renderer| {
        renderer.render(&mut pixels, size.width as usize);
    });
    (size, pixels)
}

fn save(window: &MinimalSoftwareWindow, name: &str) {
    // Twice: change handlers run between the pictures.
    draw(window);
    let (size, pixels) = draw(window);
    if let Some(folder) = std::env::var_os("LATCH_POPUP_LOOK") {
        let mut file = format!("P6\n{} {}\n255\n", size.width, size.height).into_bytes();
        file.extend(pixels.iter().flat_map(|p| [p.r, p.g, p.b]));
        std::fs::write(std::path::Path::new(&folder).join(name), file).unwrap();
    }
}

fn status(capturing: bool, recording: bool, target: CaptureTarget) -> EngineStatus {
    EngineStatus {
        capturing,
        recording,
        replay_enabled: true,
        capture_target: target,
        executable: capturing.then(|| "valheim.exe".into()),
        capture_backend: capturing.then(|| "d3d11-hook".into()),
        retained_seconds: if capturing { 120.0 } else { 0.0 },
        recording_seconds: if recording { 42.0 } else { 0.0 },
        ..Default::default()
    }
}

/// One test: Slint keeps its platform for the thread that set it.
#[test]
fn every_state_fits_and_the_keyboard_stays() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(window.clone(), Instant::now()))).unwrap();
    let ui = Popup::new().unwrap();
    let resize = |scale: f32, height: f32| {
        ui.window().dispatch_event(WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
        ui.set_room(height);
        window.set_size(PhysicalSize::new(
            (ui.get_full_width() * scale) as u32,
            (ui.get_full_height().min(height) * scale) as u32,
        ));
    };
    resize(1.0, ui.get_full_height());
    ui.show().unwrap();
    let dismissed = Rc::new(Cell::new(0));
    let saved = Rc::new(Cell::new(0));
    ui.on_dismiss({
        let n = dismissed.clone();
        move || n.set(n.get() + 1)
    });
    ui.on_save_replay({
        let n = saved.clone();
        move || n.set(n.get() + 1)
    });
    let key = |code: SharedString| {
        ui.window()
            .dispatch_event(WindowEvent::KeyPressed { text: code.clone() });
        ui.window()
            .dispatch_event(WindowEvent::KeyReleased { text: code });
        draw(&window);
    };
    let special = |code: Key| key(code.into());
    let choices = Mutex::new(Choices::default());
    let sources = CaptureSources::default();
    let long = "The capture hook could not be loaded into the game: access is denied \
                (C:\\Program Files\\A very long folder name\\AnotherVeryLongNameWithoutAnySpaceAtAll\\latch_hook.dll). \
                Windows Graphics Capture is used instead until the game is restarted.";

    let full = ui.get_full_height();
    for (scale, height, suffix) in [(1.0, full, "1x"), (1.5, full, "15x"), (1.5, 418.0, "short")] {
        resize(scale, height);
        for (oled, theme) in [(false, "blue"), (true, "oled")] {
            ui.global::<Theme>().set_oled(oled);
            let picture = |name: &str| save(&window, &format!("{name}-{theme}-{suffix}.ppm"));
            ui.set_notice("".into());
            ui.set_app_available(true);
            ui.set_connecting(true);
            ui.set_online(false);
            ui.set_capturing(false);
            ui.set_recording(false);
            ui.set_headline("Connecting".into());
            ui.set_detail("Looking for the engine".into());
            ui.set_extra("".into());
            picture("connecting");
            show(&ui, None, None, &choices);
            picture("offline");
            ui.set_app_available(false);
            picture("offline-no-app");
            ui.set_app_available(true);
            show(
                &ui,
                Some(status(false, false, CaptureTarget::AnyGame)),
                Some(sources.clone()),
                &choices,
            );
            picture("idle");
            let gone = CaptureTarget::Window {
                exe: "valheim.exe".into(),
            };
            show(&ui, Some(status(true, false, gone)), None, &choices);
            picture("capturing");
            let gone = CaptureTarget::Display { index: 2 };
            show(&ui, Some(status(true, true, gone)), None, &choices);
            picture("recording");
            ui.set_notice(long.into());
            picture("error");
            ui.set_notice("".into());

            // A saved file and a captured program with settings of its own, at their longest.
            choices.lock().unwrap().config = Some(EngineConfig {
                game_profiles: vec![GameProfile {
                    exe: "valheim.exe".into(),
                    bitrate_mbps: Some(50),
                    replay_memory_bytes: Some(2 << 30),
                    system_audio: Some(false),
                    microphone: Some(true),
                    microphone_mode: Some(latch_shared::MicrophoneMode::PushToTalk),
                    audio_tracks: Some(latch_shared::AudioTracks::Separate),
                    replay_seconds: Some(300),
                    ..Default::default()
                }],
                ..Default::default()
            });
            let mut saved = status(true, true, CaptureTarget::AnyGame);
            saved.last_saved = Some(
                "C:/Videos/Latch/Valheim/Valheim replay 2026-12-27 14-05-09 and a long tail.mp4"
                    .into(),
            );
            show(&ui, Some(saved.clone()), None, &choices);
            assert!(ui.get_override_note().starts_with("valheim has its own"));
            assert!(ui.get_last_saved().starts_with("Valheim replay"));
            picture("saved");
            saved.recording = false;
            saved.capture_target = CaptureTarget::Window {
                exe: "valheim.exe".into(),
            };
            show(&ui, Some(saved.clone()), None, &choices);
            picture("saved-window");

            // Switching to the second source, with every other optional row.
            assert_eq!(ui.get_switch_action(), "", "not switchable");
            saved.can_switch_source = true;
            show(&ui, Some(saved.clone()), None, &choices);
            assert_eq!(ui.get_switch_action(), "Show display or window");
            assert_eq!(ui.get_switch_note(), "");
            assert!(ui.get_switch_second());
            picture("switch-game");
            // The longest rows there are.
            saved.second_source = Some("firefox.exe - A guide with a very long title".into());
            saved.switching_source = true;
            saved.capture_target = CaptureTarget::Window {
                exe: "a-program-with-a-long-name.exe".into(),
            };
            show(&ui, Some(saved.clone()), Some(sources.clone()), &choices);
            assert_eq!(ui.get_switch_action(), "Cancel switch");
            assert!(ui.get_switch_note().contains("until the game"));
            assert!(ui.get_switch_second());
            picture("switching");
            if height == full {
                assert_eq!(ui.get_hidden_height(), 0.0, "cut off");
            }
            saved.switching_source = false;
            saved.capture_target = CaptureTarget::AnyGame;
            show(&ui, Some(saved), None, &choices);
            assert_eq!(ui.get_switch_action(), "Back to game");
            assert!(ui.get_switch_note().ends_with("not the game"));
            assert!(!ui.get_switch_second());
            assert!(ui.get_target_note().contains("Now capturing firefox.exe"));
            picture("second-source");
            if height == full {
                assert_eq!(ui.get_hidden_height(), 0.0, "cut off");
            }
            show(
                &ui,
                Some(status(false, false, CaptureTarget::AnyGame)),
                None,
                &choices,
            );
            assert_eq!(ui.get_override_note(), "");
            assert_eq!(ui.get_last_saved(), "");
            assert_eq!(ui.get_switch_action(), "");
            show(&ui, None, None, &choices);
            assert!(choices.lock().unwrap().config.is_none());
        }
    }

    // A problem of the engine goes when the engine clears it; what was said while there was no
    // engine goes when it answers.
    show(&ui, None, None, &choices);
    ui.set_notice("The engine did not answer. See its log.".into());
    let mut failed = status(true, false, CaptureTarget::AnyGame);
    failed.last_error = Some("encoder failed".into());
    show(&ui, Some(failed), None, &choices);
    assert_eq!(ui.get_notice(), "");
    assert_eq!(ui.get_problem(), "encoder failed");
    show(
        &ui,
        Some(status(true, false, CaptureTarget::AnyGame)),
        None,
        &choices,
    );
    assert_eq!(ui.get_problem(), "");

    // Before the sources are listed nothing is called missing.
    let unlisted = Mutex::new(Choices::default());
    let window_target = CaptureTarget::Window {
        exe: "valheim.exe".into(),
    };
    show(
        &ui,
        Some(status(false, false, window_target)),
        None,
        &unlisted,
    );
    assert!(!ui.get_target_warn());

    // The selected chip keeps the pick.
    assert_eq!(mode_target(3, 3, None), Ok(None));
    assert_eq!(mode_target(1, 1, Some("a".into())), Ok(None));
    assert!(mode_target(0, 1, None).is_err());
    assert_eq!(
        mode_target(1, 3, None),
        Ok(Some(CaptureTarget::Display { index: 0 }))
    );

    // A saved file is selected; a folder stands in for a file that is gone.
    let here = std::env::current_exe().unwrap();
    let (program, select) = explorer_target(&here).unwrap();
    assert_eq!(program, "explorer.exe");
    assert!(select.unwrap().starts_with("/select,\""));
    let folder = here.parent().unwrap();
    assert_eq!(
        explorer_target(&folder.join("gone.mp4")),
        Ok((folder.display().to_string(), None))
    );
    assert!(explorer_target(&folder.join("gone").join("gone.mp4")).is_err());

    // Esc closes, also after the focused control went away or was disabled.
    resize(1.0, full);
    ui.set_notice("".into());
    let live = status(true, false, CaptureTarget::AnyGame);
    show(&ui, Some(live.clone()), None, &choices);
    draw(&window);
    special(Key::Tab);
    key(" ".into());
    assert_eq!(saved.get(), 1, "Save replay comes first");
    save(&window, "focus.ppm");
    // While a command is on its way nothing is sent again, and the button keeps the keyboard.
    ui.set_busy(true);
    draw(&window);
    key(" ".into());
    assert_eq!(saved.get(), 1, "no second command");
    save(&window, "busy.ppm");
    ui.set_busy(false);
    draw(&window);
    key(" ".into());
    assert_eq!(saved.get(), 2, "focus kept while busy");
    ui.set_can_save(false);
    draw(&window);
    special(Key::Escape);
    assert_eq!(dismissed.get(), 1, "focused button disabled");
    show(&ui, None, None, &choices);
    draw(&window);
    draw(&window);
    special(Key::Escape);
    assert_eq!(dismissed.get(), 2, "focused button removed");

    // "Show in folder" comes after the state card's buttons.
    let shown = Rc::new(Cell::new(0));
    ui.on_show_saved({
        let n = shown.clone();
        move || n.set(n.get() + 1)
    });
    let mut with_file = status(true, false, CaptureTarget::AnyGame);
    with_file.last_saved = Some("C:\\Videos\\clip.mp4".into());
    show(&ui, Some(with_file.clone()), None, &choices);
    draw(&window);
    draw(&window);
    (0..4).for_each(|_| special(Key::Tab));
    save(&window, "focus-saved.ppm");
    key(" ".into());
    assert_eq!(shown.get(), 1);
    show(&ui, None, None, &choices);
    draw(&window);
    draw(&window);

    // Tab to the picker, then the target changes elsewhere.
    let window_target = CaptureTarget::Window {
        exe: "valheim.exe".into(),
    };
    with_file.capture_target = window_target;
    show(&ui, Some(with_file), None, &choices);
    draw(&window);
    draw(&window);
    // Save, Record, Stop capture, Show in folder, two switches, four chips, the picker.
    (0..11).for_each(|_| special(Key::Tab));
    save(&window, "focus-picker.ppm");
    show(&ui, Some(live), None, &choices);
    draw(&window);
    draw(&window);
    special(Key::Escape);
    assert_eq!(dismissed.get(), 3, "focused picker removed");

    // On a short screen the focused control is scrolled into view.
    resize(1.0, 300.0);
    draw(&window);
    (0..9).for_each(|_| special(Key::Tab));
    save(&window, "scrolled.ppm");
}
