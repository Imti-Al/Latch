//! Updates on the General page: looks for a newer release, downloads it and installs it when the user says so.

use std::cell::RefCell;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use latch_shared::stored_config;
use slint::{ComponentHandle, Weak};

use crate::update::{self, Installer, Release};
use crate::{App, Editor, Settings, library, settings, share_page};

/// `Settings.update-state`
const IDLE: i32 = 0;
const CHECKING: i32 = 1;
const AVAILABLE: i32 = 2;
const DOWNLOADING: i32 = 3;
const READY: i32 = 4;
const INSTALLING: i32 = 5;

const SAVING: &str = "A file is still being saved. Wait for it, then update.";

#[derive(Default)]
struct State {
    release: Option<Release>,
    installer: Option<Installer>,
    cancelled: Arc<AtomicBool>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

fn show(ui: &App, state: i32, text: &str) {
    let page = ui.global::<Settings>();
    page.set_update_state(state);
    page.set_update_text(text.into());
}

/// Offers the release that was found.
fn available(ui: &App) {
    let version = STATE.with_borrow(|state| state.release.as_ref().map(|r| r.version.clone()));
    if let Some(version) = version {
        show(ui, AVAILABLE, &format!("Version {version} is available."));
    }
}

pub fn connect(ui: &App) {
    let page = ui.global::<Settings>();
    page.set_version(update::VERSION.into());
    page.set_installed(update::installed());
    let weak = ui.as_weak();
    page.on_update_pressed(move || {
        let Some(ui) = weak.upgrade() else { return };
        match ui.global::<Settings>().get_update_state() {
            IDLE => check(&ui, false),
            AVAILABLE if update::installed() => download(&ui),
            AVAILABLE => open_page(&ui),
            DOWNLOADING => STATE.with_borrow(|s| s.cancelled.store(true, Ordering::Relaxed)),
            READY => settings::ask_update(&ui),
            _ => {}
        }
    });
    let weak = ui.as_weak();
    page.on_open_release(move || {
        if let Some(ui) = weak.upgrade() {
            open_page(&ui);
        }
    });
}

/// When the app opens. Copies that were not installed only look when they are told to.
pub fn check_if_wanted(ui: &App) {
    std::thread::spawn(update::clean_up);
    if update::installed() && stored_config().check_for_updates {
        check(ui, true);
    }
}

/// `quiet`: nobody asked, so a problem is not shown.
fn check(ui: &App, quiet: bool) {
    show(ui, CHECKING, "Looking for a newer version...");
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let found = update::check();
        let _ = weak.upgrade_in_event_loop(move |ui| match found {
            Ok(Some(release)) => {
                STATE.with_borrow_mut(|state| state.release = Some(release));
                available(&ui);
            }
            Ok(None) => show(&ui, IDLE, "This is the newest version."),
            Err(_) if quiet => show(&ui, IDLE, ""),
            Err(error) => show(&ui, IDLE, &error),
        });
    });
}

fn open_page(ui: &App) {
    let page = STATE.with_borrow(|state| state.release.as_ref().map(|r| r.page.clone()));
    if let Some(Err(error)) = page.map(|page| library::open(page.as_ref())) {
        ui.set_notice(error.into());
    }
}

fn download(ui: &App) {
    let cancelled = Arc::new(AtomicBool::new(false));
    let release = STATE.with_borrow_mut(|state| {
        state.cancelled = cancelled.clone();
        state.release.clone()
    });
    let Some(release) = release else { return };
    show(ui, DOWNLOADING, "Downloading 0 %");
    let weak: Weak<App> = ui.as_weak();
    std::thread::spawn(move || {
        let mut shown = 0;
        let result = update::download(&release, |bytes| {
            let percent = bytes * 100 / release.size.max(1);
            if percent != shown {
                shown = percent;
                let _ = weak.upgrade_in_event_loop(move |ui| {
                    show(&ui, DOWNLOADING, &format!("Downloading {percent} %"));
                });
            }
            !cancelled.load(Ordering::Relaxed)
        });
        let _ = weak.upgrade_in_event_loop(move |ui| match result {
            Ok(installer) => {
                STATE.with_borrow_mut(|state| state.installer = Some(installer));
                let text = format!("Version {} is ready to install.", release.version);
                show(&ui, READY, &text);
            }
            Err(_) if cancelled.load(Ordering::Relaxed) => available(&ui),
            Err(error) => show(&ui, AVAILABLE, &error),
        });
    });
}

/// What the user loses or has to know before Latch closes.
pub fn warning(recording: bool, capturing: bool) -> &'static str {
    match (recording, capturing) {
        (true, _) => {
            "Latch closes for a few seconds and opens again. The recording is stopped and saved. What instant replay holds is lost unless you save it first."
        }
        (_, true) => {
            "Latch closes for a few seconds and opens again. What instant replay holds is lost unless you save it first."
        }
        _ => "Latch closes for a few seconds and opens again.",
    }
}

pub fn install(ui: &App) {
    if ui.global::<Editor>().get_saving() {
        return ui.set_notice(SAVING.into());
    }
    if share_page::sending() {
        return ui.set_notice("Wait until the upload is finished.".into());
    }
    let Some(installer) = STATE.with_borrow_mut(|state| state.installer.take()) else {
        return;
    };
    match update::install(installer) {
        Ok(mut installer) => {
            show(ui, INSTALLING, "Installing. Latch closes and opens again.");
            // The installer closes this app before it changes anything.
            let weak = ui.as_weak();
            std::thread::spawn(move || {
                let _ = installer.wait();
                let _ = weak.upgrade_in_event_loop(|ui| {
                    show(&ui, AVAILABLE, "Latch was not updated.");
                });
            });
        }
        Err(error) => show(ui, AVAILABLE, &error),
    }
}
