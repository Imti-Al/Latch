//! Sharing in the window: the dialog that asks where to, the bar with the uploads and the page Integrations. What is
//! behind them is in `sharing`, which knows nothing of this app (ARCHITECTURE s8).

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use slint::ComponentHandle;

use crate::folders::ago;
use crate::library::local_stamp;
use crate::sharing::queue::{Event, Outcome, Queue, Task};
use crate::sharing::store::{Destination, Store};
use crate::sharing::{PROVIDERS, Provider, Refusal, provider};
use crate::{
    App, DestinationRow, Editor, Share, bring_to_front, clipboard, drag, editor, plan, refill,
};

/// `App.page` of Integrations.
pub const PAGE: i32 = 10;

const WAIT: &str = "Wait until the export is finished.";

/// Length and time of the last change.
type Stamp = Option<(u64, SystemTime)>;

/// A recording as it was made into an MP4, to use that again.
#[derive(Clone, PartialEq)]
struct Source {
    path: PathBuf,
    stamp: Stamp,
    limit: Option<u64>,
}

#[derive(Default)]
struct State {
    store: Option<Store>,
    /// What the dialog is about.
    files: Vec<PathBuf>,
    /// The destinations in the order shown, by id.
    shown: Vec<String>,
    ticked: HashSet<String>,
    /// With what the MP4 was like, as its name may belong to another file by now.
    made: Vec<(Source, PathBuf, Stamp)>,
    queue: Option<Queue>,
    /// Of the uploads since nothing was being sent.
    outcomes: Vec<Outcome>,
    /// Set while the user chooses in the browser; storing `true` ends it.
    connecting: Option<Arc<AtomicBool>>,
    /// The destination in question.
    removing: Option<String>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::default();
}

fn with<T>(act: impl FnOnce(&mut State, &mut Store) -> T) -> T {
    STATE.with_borrow_mut(|state| {
        let mut store = state.store.take().unwrap_or_else(Store::load);
        let result = act(state, &mut store);
        state.store = Some(store);
        result
    })
}

fn now() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.unwrap_or_default().as_secs()
}

fn stamp(path: &Path) -> Stamp {
    let file = path.metadata().ok()?;
    Some((file.len(), file.modified().ok()?))
}

/// Only recordings: an MP4 was exported the way the user wants it, and a screenshot is small.
fn needs_mp4(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mkv"))
}

fn name_of(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

fn files_label(files: &[PathBuf]) -> String {
    match files {
        [file] => name_of(file),
        files => format!("{} files", files.len()),
    }
}

/// Whether something would be lost if the app closed now.
pub fn sending() -> bool {
    STATE.with_borrow(|state| state.queue.as_ref().is_some_and(Queue::sending))
}

fn detail(destination: &Destination, now: &str) -> String {
    let service = provider(&destination.provider).map_or("Unknown", Provider::name);
    if destination.gone {
        return format!("{service} · no longer works");
    }
    let used = match destination.used {
        0 => "not used yet".into(),
        // Seconds since 1970 to a file time, which counts 100 ns since 1601.
        used => ago(
            &local_stamp(Some((used + 11_644_473_600) * 10_000_000)),
            now,
        ),
    };
    format!("{service} · {used}")
}

/// Shows the destinations as they are now, in the dialog and on the page.
fn show(ui: &App) {
    let view = ui.global::<Share>();
    let now = local_stamp(None);
    let rows = with(|state, store| {
        let edited = |state: &State| {
            let index = usize::try_from(view.get_editing()).ok()?;
            state.shown.get(index).cloned()
        };
        let before = edited(state);
        let listed = store.listed();
        state.shown = listed.iter().map(|one| one.id.clone()).collect();
        state.ticked.retain(|id| state.shown.contains(id));
        if edited(state) != before {
            view.set_editing(-1);
        }
        let rows = listed.iter().map(|one| DestinationRow {
            name: one.name.as_str().into(),
            service: provider(&one.provider).map_or("", Provider::name).into(),
            detail: detail(one, &now).into(),
            favourite: one.favourite,
            ticked: state.ticked.contains(&one.id),
            gone: one.gone,
        });
        view.set_ticked(state.ticked.len() as i32);
        rows.collect::<Vec<_>>()
    });
    // Keeps the keyboard focus and a name being typed.
    view.set_rows(refill(view.get_rows(), rows));
}

fn id_at(index: i32) -> Option<String> {
    let index = usize::try_from(index).ok()?;
    STATE.with_borrow(|state| state.shown.get(index).cloned())
}

fn say(ui: &App, message: &str, warn: bool) {
    let view = ui.global::<Share>();
    view.set_message(message.into());
    view.set_message_warn(warn);
}

/// Changes the destinations, saves and shows them.
fn change<T>(ui: &App, change: impl FnOnce(&mut Store) -> Result<T, String>) -> Option<T> {
    let done = with(|_, store| {
        let made = change(store)?;
        store.save().map(|()| made)
    });
    show(ui);
    match done {
        Ok(made) => {
            say(ui, "", false);
            Some(made)
        }
        Err(error) => {
            say(ui, &error, true);
            None
        }
    }
}

/// Names the limit if a file that goes as it is has more.
fn too_large(files: &[PathBuf], limit: u64) -> String {
    let size = |file: &PathBuf| file.metadata().map_or(0, |file| file.len());
    let sizes = files.iter().filter(|file| !needs_mp4(file)).map(size);
    let sizes: Vec<u64> = sizes.filter(|size| *size > limit).collect();
    let most = limit >> 20;
    let what = match (&sizes[..], files.len()) {
        ([], _) => return String::new(),
        ([size], 1) => format!("This file has {}.", plan::megabytes(*size)),
        ([_], _) => format!("One file has more than {most} MB."),
        (sizes, _) => format!("{} files have more than {most} MB.", sizes.len()),
    };
    format!("{what} Discord usually takes at most {most} MB per file. You can still try.")
}

/// Opens the dialog for these files.
pub fn ask(ui: &App, files: Vec<PathBuf>) {
    if files.is_empty() {
        return;
    }
    let view = ui.global::<Share>();
    view.set_title(format!("Share {}", files_label(&files)).into());
    view.set_converts(files.iter().any(|file| needs_mp4(file)));
    view.set_problem("".into());
    let warning = with(|state, store| {
        state.ticked.clear();
        view.set_limit(store.limit.as_str().into());
        let least = store.destinations.iter().map(Destination::largest).min();
        let warning = too_large(&files, least.unwrap_or(PROVIDERS[0].limit()));
        state.files = files;
        warning
    });
    view.set_warning(warning.into());
    show(ui);
    view.set_open(true);
}

/// Copies files for pasting into any chat, from the menu without the dialog.
pub fn copy(ui: &App, files: Vec<PathBuf>) {
    let limit = with(|_, store| store.limit.clone());
    if let Err(error) = prepare(ui, files, &limit, copy_now) {
        ui.set_notice(error.into());
    }
}

/// Drags files into another program. A recording goes as the MP4 made of it before, as there is no time to make one.
pub fn drag(ui: &App, mut files: Vec<PathBuf>) {
    let ready = STATE.with_borrow(|state| {
        let mut recordings = files.iter_mut().filter(|file| needs_mp4(file));
        recordings.all(|file| {
            let now = stamp(file);
            let made = state.made.iter().rev().find(|(source, made, before)| {
                source.path == *file
                    && source.stamp == now
                    && before.is_some()
                    && stamp(made) == *before
            });
            made.map(|(_, made, _)| *file = made.clone()).is_some()
        })
    });
    ui.set_note("".into());
    ui.set_notice("".into());
    match ready {
        true => drag::start(ui, files),
        false => ui.set_notice(
            "Chats cannot play recordings (MKV). Use Copy, which makes an MP4, or export it first."
                .into(),
        ),
    }
}

fn copy_now(ui: &App, files: Vec<PathBuf>) {
    ui.set_note("".into());
    ui.set_notice("".into());
    match clipboard::copy_files(&files) {
        Ok(()) => {
            let what = files_label(&files);
            let mut note = format!("Copied {what}. Press Ctrl+V in a chat to paste.");
            if files.len() > 1 {
                note += " Discord in a browser pastes only the first; drag them there instead.";
            }
            ui.set_note(note.into());
        }
        Err(error) => ui.set_notice(error.into()),
    }
}

/// Makes MP4s of the recordings among the files, which `then` gets in the same order.
fn prepare(
    ui: &App,
    mut files: Vec<PathBuf>,
    limit: &str,
    then: impl FnOnce(&App, Vec<PathBuf>) + Send + 'static,
) -> Result<(), String> {
    if files.iter().any(|file| !file.exists()) {
        return Err("The file no longer exists.".into());
    }
    let size = plan::limit(limit)?;
    let mut missing = Vec::new();
    STATE.with_borrow(|state| {
        for (index, file) in files.iter_mut().enumerate() {
            if !needs_mp4(file) {
                continue;
            }
            let source = Source {
                path: file.clone(),
                stamp: stamp(file),
                limit: size,
            };
            let made = state.made.iter().find(|(other, made, before)| {
                *other == source && before.is_some() && stamp(made) == *before
            });
            match made {
                Some((_, made, _)) => *file = made.clone(),
                None => missing.push((index, source)),
            }
        }
    });
    if missing.is_empty() {
        then(ui, files);
        return Ok(());
    }
    if ui.global::<Editor>().get_saving() {
        return Err(WAIT.into());
    }
    let recordings = missing.iter().map(|(_, source)| source.path.clone());
    editor::make_mp4s(ui, recordings.collect(), size, move |ui, saved| {
        for ((index, source), saved) in missing.into_iter().zip(saved) {
            files[index] = saved.clone();
            let now = stamp(&saved);
            STATE.with_borrow_mut(|state| state.made.push((source, saved, now)));
        }
        then(ui, files);
    });
    Ok(())
}

/// Sends the files of the dialog to these destinations, or copies them without any.
fn go(ui: &App, destinations: Option<Vec<String>>) {
    let view = ui.global::<Share>();
    let limit = view.get_limit();
    let files = STATE.with_borrow(|state| state.files.clone());
    let done = match destinations {
        Some(ids) => prepare(ui, files, &limit, move |ui, files| {
            let pairs = files
                .iter()
                .flat_map(|file| ids.iter().map(|id| (file.clone(), id.clone())));
            let pairs = pairs.collect();
            // Else the result is about both.
            if !ui.global::<Share>().get_uploading() {
                STATE.with_borrow_mut(|state| state.outcomes.clear());
            }
            send(ui, pairs);
        }),
        None => prepare(ui, files, &limit, copy_now),
    };
    if let Err(error) = done {
        return view.set_problem(error.into());
    }
    with(|_, store| {
        if store.limit != limit.trim() {
            store.limit = limit.trim().into();
            // Only the limit is forgotten if this fails.
            let _ = store.save();
        }
    });
    view.set_open(false);
}

/// The result will be about these and about the outcomes that are kept.
fn send(ui: &App, pairs: Vec<(PathBuf, String)>) {
    let weak = ui.as_weak();
    let any = with(|state, store| {
        let tasks: Vec<Task> = pairs
            .into_iter()
            .filter_map(|(file, id)| {
                // It may have been removed while the MP4 was made.
                let to = store.get(&id)?;
                Some(Task {
                    file,
                    destination: id,
                    name: to.name.clone(),
                    provider: to.provider.clone(),
                    credential: to.credential.clone(),
                })
            })
            .collect();
        if tasks.is_empty() {
            return false;
        }
        let queue = state.queue.get_or_insert_with(|| {
            Queue::start(move |event| {
                let _ = weak.upgrade_in_event_loop(move |ui| follow(&ui, event));
            })
        });
        queue.add(tasks);
        let view = ui.global::<Share>();
        view.set_result("".into());
        view.set_progress(0.0);
        view.set_upload_text("Sending".into());
        view.set_uploading(true);
        true
    });
    if !any {
        ui.set_notice("Nothing was sent: the destination is no longer in the list.".into());
    }
}

fn follow(ui: &App, event: Event) {
    let view = ui.global::<Share>();
    match event {
        Event::Progress {
            file,
            name,
            number,
            count,
            share,
        } => {
            let percent = (share * 100.0) as u32;
            let text = match count {
                1 => format!("Sending {file} to {name}, {percent} %"),
                _ => format!("Sending {file} to {name}, {number} of {count}, {percent} %"),
            };
            view.set_upload_text(text.into());
            view.set_progress(share);
        }
        Event::Done(outcome) => {
            with(|state, store| {
                let id = &outcome.task.destination;
                match &outcome.result {
                    Ok(()) => store.sent(id, outcome.size, now()),
                    Err(Refusal::TooLarge) => store.too_large(id, outcome.size),
                    Err(Refusal::Gone) => {
                        if let Some(to) = store.get_mut(id) {
                            to.gone = true;
                        }
                    }
                    Err(_) => {}
                }
                // The upload itself is not affected if this fails.
                let _ = store.save();
                state.outcomes.push(outcome);
            });
            // The rows must not move under the pointer or a name that is being typed.
            if !view.get_open() && view.get_editing() < 0 {
                show(ui);
            }
        }
        Event::Idle => {
            let more = |state: &State| state.queue.as_ref().is_some_and(Queue::busy);
            let summary =
                STATE.with_borrow(|state| (!more(state)).then(|| summary(&state.outcomes)));
            // More was added meanwhile.
            let Some(summary) = summary else { return };
            view.set_uploading(false);
            view.set_result(summary.text.into());
            view.set_result_warn(summary.warn);
            view.set_can_retry(summary.retry);
            view.set_can_shrink(summary.shrink);
        }
    }
}

#[derive(Debug, Default, PartialEq)]
struct Summary {
    text: String,
    warn: bool,
    retry: bool,
    shrink: bool,
}

fn summary(outcomes: &[Outcome]) -> Summary {
    let sent: Vec<&Outcome> = outcomes.iter().filter(|one| one.result.is_ok()).collect();
    let mut parts = Vec::new();
    match &sent[..] {
        [] => {}
        [one] => parts.push(format!(
            "Sent {} to {}.",
            name_of(&one.task.file),
            one.task.name
        )),
        several => {
            let files: HashSet<&Path> = several.iter().map(|one| &*one.task.file).collect();
            let names: HashSet<&str> = several.iter().map(|one| &*one.task.name).collect();
            let what = match files.len() {
                1 => name_of(&several[0].task.file),
                files => format!("{files} files"),
            };
            let place = match names.len() {
                1 => several[0].task.name.clone(),
                names => format!("{names} destinations"),
            };
            parts.push(format!("Sent {what} to {place}."));
        }
    }
    let mut found = Summary::default();
    let mut cancelled = 0;
    for one in outcomes {
        let name = &one.task.name;
        let text = match &one.result {
            Ok(()) => continue,
            Err(Refusal::Cancelled) => {
                cancelled += 1;
                continue;
            }
            Err(Refusal::TooLarge) => {
                found.shrink = true;
                let size = plan::megabytes(one.size);
                format!("{name}: {size} is too large for this destination.")
            }
            Err(Refusal::Gone) => {
                format!("{name} no longer works. Connect it again under Integrations.")
            }
            Err(Refusal::Failed(error)) => {
                found.retry = true;
                format!("{name}: {error}")
            }
        };
        if !parts.contains(&text) {
            parts.push(text);
        }
    }
    if cancelled > 0 {
        found.retry = true;
        parts.push("Sending was cancelled.".into());
    }
    found.warn = found.shrink || found.retry || sent.len() < outcomes.len();
    found.text = parts.join(" ");
    found
}

/// Takes the uploads that failed in the way asked for out of the outcomes.
fn take_failed(which: fn(&Refusal) -> bool) -> Vec<(PathBuf, String)> {
    STATE.with_borrow_mut(|state| {
        let outcomes = std::mem::take(&mut state.outcomes);
        let (failed, others): (Vec<_>, Vec<_>) = outcomes
            .into_iter()
            .partition(|one| one.result.as_ref().is_err_and(which));
        state.outcomes = others;
        let failed = failed.into_iter();
        failed
            .map(|one| (one.task.file, one.task.destination))
            .collect()
    })
}

fn retry(ui: &App) {
    let failed = take_failed(|refusal| matches!(refusal, Refusal::Failed(_) | Refusal::Cancelled));
    ui.global::<Share>().set_result("".into());
    send(ui, failed);
}

/// Makes a copy that every destination in question takes, and sends it there. The result stays until then.
fn shrink(ui: &App) {
    if ui.global::<Editor>().get_saving() {
        return ui.set_notice(WAIT.into());
    }
    let too_large = |refusal: &Refusal| *refusal == Refusal::TooLarge;
    let (files, least) = with(|state, store| {
        let mut files: Vec<PathBuf> = Vec::new();
        let mut least = None;
        for one in &state.outcomes {
            if !one.result.as_ref().is_err_and(too_large) {
                continue;
            }
            if !files.contains(&one.task.file) {
                files.push(one.task.file.clone());
            }
            let limit = store.get(&one.task.destination).map(Destination::largest);
            least = least.into_iter().chain(limit).min();
        }
        (files, least)
    });
    let Some(least) = least else {
        return ui.set_notice("The destination is no longer in the list.".into());
    };
    // A little less, as the limit may count more than the file itself.
    let limit = least / 100 * 95;
    editor::make_mp4s(ui, files.clone(), Some(limit), move |ui, made| {
        let failed = take_failed(|refusal| *refusal == Refusal::TooLarge);
        let pairs = failed.into_iter().filter_map(|(file, id)| {
            let at = files.iter().position(|other| *other == file)?;
            Some((made.get(at)?.clone(), id))
        });
        send(ui, pairs.collect());
    });
}

/// Lets the user choose a channel in the browser.
fn connect_service(ui: &App) {
    let service = PROVIDERS[0];
    if !service.can_connect() {
        return;
    }
    let cancelled = Arc::new(AtomicBool::new(false));
    let running = STATE.with_borrow_mut(|state| {
        let running = state.connecting.is_some();
        if !running {
            state.connecting = Some(cancelled.clone());
        }
        running
    });
    if running {
        return;
    }
    say(ui, "", false);
    ui.global::<Share>().set_connecting(true);
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let found = service.connect(&cancelled);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            STATE.with_borrow_mut(|state| state.connecting = None);
            ui.global::<Share>().set_connecting(false);
            match found {
                Ok(new) => {
                    add(&ui, service.id(), new);
                    bring_to_front();
                }
                Err(_) if cancelled.load(Ordering::Relaxed) => {}
                Err(error) => say(&ui, &error, true),
            }
        });
    });
}

/// Adds a destination and lets the user name it.
fn add(ui: &App, service: &str, new: crate::sharing::Connected) {
    let added = change(ui, |store| {
        let same = |one: &&Destination| !new.place.is_empty() && one.place == new.place;
        let twin = store.destinations.iter().find(same);
        let twin = twin.map(|one| one.name.clone());
        Ok((store.add(service, new), twin))
    });
    let Some((id, twin)) = added else { return };
    if ui.get_page() == PAGE {
        name_it(ui, &id);
    } else {
        ui.invoke_navigate(PAGE);
        // A change of the page ends naming, so it begins after that.
        let weak = ui.as_weak();
        slint::Timer::single_shot(Duration::from_millis(100), move || {
            if let Some(ui) = weak.upgrade() {
                name_it(&ui, &id);
            }
        });
    }
    let message = match twin {
        Some(name) => format!("Connected. This is the same channel as {name}."),
        None => "Connected. Give it a name that you will recognise.".into(),
    };
    say(ui, &message, false);
}

fn name_it(ui: &App, id: &str) {
    let row = STATE.with_borrow(|state| state.shown.iter().position(|other| other == id));
    ui.global::<Share>()
        .set_editing(row.map_or(-1, |row| row as i32));
}

fn add_link(ui: &App, link: &str) {
    let found = PROVIDERS.iter().find_map(|service| {
        let new = service.from_link(link)?;
        Some((service.id(), new))
    });
    match found {
        Some((service, new)) => add(ui, service, new),
        None => say(ui, "This is not a link to a Discord webhook.", true),
    }
}

/// Asks the service whether the destination still works.
fn test(ui: &App, index: i32) {
    let Some(id) = id_at(index) else { return };
    let to = with(|_, store| store.get(&id).cloned());
    let Some(to) = to else { return };
    let Some(service) = provider(&to.provider) else {
        return;
    };
    say(ui, &format!("Testing {}...", to.name), false);
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let result = service.check(&to.credential);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let gone = match result {
                Ok(()) => false,
                Err(Refusal::Gone) => true,
                Err(Refusal::Failed(error)) => return say(&ui, &error, true),
                Err(_) => return,
            };
            let saved = change(&ui, |store| {
                if let Some(to) = store.get_mut(&id) {
                    to.gone = gone;
                }
                Ok(())
            });
            if saved.is_some() {
                let text = match gone {
                    true => format!("{} no longer works. Remove it and connect again.", to.name),
                    false => format!("{} works.", to.name),
                };
                say(&ui, &text, gone);
            }
        });
    });
}

fn ask_remove(ui: &App, index: i32) {
    let Some(id) = id_at(index) else { return };
    let name = with(|state, store| {
        let name = store.get(&id)?.name.clone();
        state.removing = Some(id);
        Some(name)
    });
    ui.global::<Share>()
        .set_removing(name.unwrap_or_default().into());
}

/// Forgets the destination in question, after deleting it at the service if the user chose that.
fn remove(ui: &App, delete: bool) {
    ui.global::<Share>().set_removing("".into());
    let to = with(|state, store| store.get(&state.removing.take()?).cloned());
    let Some(to) = to else { return };
    let service = provider(&to.provider).filter(|_| delete);
    let Some(service) = service else {
        change(ui, |store| {
            store.remove(&to.id);
            Ok(())
        });
        return;
    };
    say(
        ui,
        &format!("Deleting the webhook of {}...", to.name),
        false,
    );
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let done = service.delete(&to.credential);
        let _ = weak.upgrade_in_event_loop(move |ui| match done {
            Ok(()) => {
                let removed = change(&ui, |store| {
                    store.remove(&to.id);
                    Ok(())
                });
                if removed.is_some() {
                    say(&ui, &format!("Removed {} and its webhook.", to.name), false);
                }
            }
            Err(error) => say(&ui, &format!("{} was not removed. {error}", to.name), true),
        });
    });
}

pub fn connect(ui: &App) {
    let view = ui.global::<Share>();
    let weak = ui.as_weak();
    // Each callback gets its own handle of the window.
    macro_rules! on {
        ($on:ident, |$ui:ident $(, $argument:ident)*| $body:expr) => {
            view.$on({
                let weak = weak.clone();
                move |$($argument),*| {
                    if let Some($ui) = weak.upgrade() {
                        $body;
                    }
                }
            })
        };
    }
    view.set_can_connect(PROVIDERS[0].can_connect());
    show(ui);
    on!(on_send, |ui, index| if let Some(id) = id_at(index) {
        go(&ui, Some(vec![id]));
    });
    on!(on_tick, |ui, index| if let Some(id) = id_at(index) {
        STATE.with_borrow_mut(|state| {
            if !state.ticked.remove(&id) {
                state.ticked.insert(id);
            }
        });
        show(&ui);
    });
    on!(on_send_ticked, |ui| {
        let ticked: Vec<String> = STATE.with_borrow(|state| {
            let ids = state.shown.iter();
            ids.filter(|id| state.ticked.contains(*id))
                .cloned()
                .collect()
        });
        if !ticked.is_empty() {
            go(&ui, Some(ticked));
        }
    });
    on!(on_copy, |ui| go(&ui, None));
    on!(on_manage, |ui| {
        ui.global::<Share>().set_open(false);
        ui.invoke_navigate(PAGE);
    });
    on!(on_cancel_upload, |_ui| STATE.with_borrow(|state| {
        if let Some(queue) = &state.queue {
            queue.cancel();
        }
    }));
    on!(on_retry, |ui| retry(&ui));
    on!(on_shrink, |ui| shrink(&ui));
    on!(on_dismiss, |ui| ui.global::<Share>().set_result("".into()));
    on!(on_connect, |ui| connect_service(&ui));
    on!(on_cancel_connect, |_ui| STATE.with_borrow(|state| {
        if let Some(cancelled) = &state.connecting {
            cancelled.store(true, Ordering::Relaxed);
        }
    }));
    on!(on_add_link, |ui, link| add_link(&ui, &link));
    on!(
        on_rename,
        |ui, index, name| if let Some(id) = id_at(index) {
            if change(&ui, |store| store.rename(&id, &name)).is_some() {
                ui.global::<Share>().set_editing(-1);
            }
        }
    );
    on!(on_favourite, |ui, index| if let Some(id) = id_at(index) {
        change(&ui, |store| {
            if let Some(to) = store.get_mut(&id) {
                to.favourite = !to.favourite;
            }
            Ok(())
        });
        // Its row may be another one now.
        ui.global::<Share>().set_editing(-1);
    });
    on!(on_test, |ui, index| test(&ui, index));
    on!(on_ask_remove, |ui, index| ask_remove(&ui, index));
    on!(on_remove, |ui, delete| remove(&ui, delete));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(file: &str, name: &str, result: Result<(), Refusal>) -> Outcome {
        Outcome {
            task: Task {
                file: file.into(),
                destination: name.into(),
                name: name.into(),
                provider: "discord".into(),
                credential: String::new(),
            },
            size: 22 << 20,
            result,
        }
    }

    #[test]
    fn the_result_says_what_was_sent_and_what_can_be_done() {
        let good = |name: &str| outcome(r"C:\a.mp4", name, Ok(()));
        let one = summary(&[good("Clips")]);
        assert_eq!(one.text, "Sent a.mp4 to Clips.");
        assert!(!one.warn && !one.retry && !one.shrink);
        assert_eq!(
            summary(&[good("Clips"), good("Raid")]).text,
            "Sent a.mp4 to 2 destinations."
        );
        let two = [good("Clips"), outcome(r"C:\b.mp4", "Clips", Ok(()))];
        assert_eq!(summary(&two).text, "Sent 2 files to Clips.");

        let large = summary(&[good("Clips"), outcome("a", "Raid", Err(Refusal::TooLarge))]);
        assert!(large.warn && large.shrink && !large.retry);
        assert!(
            large
                .text
                .starts_with("Sent a.mp4 to Clips. Raid: 23 MB is too large")
        );
        let failed = summary(&[outcome("a", "Raid", Err(Refusal::Failed("No.".into())))]);
        assert_eq!(failed.text, "Raid: No.");
        assert!(failed.warn && failed.retry && !failed.shrink);
        let gone = summary(&[outcome("a", "Raid", Err(Refusal::Gone))]);
        assert!(gone.warn && !gone.retry && gone.text.contains("Integrations"));
        let stopped = [
            outcome("a", "Raid", Err(Refusal::Cancelled)),
            outcome("a", "Clips", Err(Refusal::Cancelled)),
        ];
        let stopped = summary(&stopped);
        assert_eq!(stopped.text, "Sending was cancelled.");
        assert!(stopped.retry);
    }

    #[test]
    fn a_warning_names_the_limit() {
        let folder = std::env::temp_dir().join(format!("latch-share-size-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let make = |name: &str, size: u64| {
            let path = folder.join(name);
            std::fs::File::create(&path).unwrap().set_len(size).unwrap();
            path
        };
        let limit = 20 << 20;
        let small = make("a.mp4", limit);
        let large = make("b.mp4", limit + 1);
        let recording = make("c.mkv", limit * 2);
        assert_eq!(too_large(&[small.clone(), recording], limit), "");
        let alone = too_large(std::slice::from_ref(&large), limit);
        assert!(alone.starts_with("This file has 2") && alone.contains("at most 20 MB"));
        assert!(too_large(&[small, large], limit).starts_with("One file has more"));
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
