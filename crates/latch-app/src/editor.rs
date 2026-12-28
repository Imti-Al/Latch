//! The player and its editing mode: connects the page (`editor.slint`) with the open recording, its
//! parts and levels, and the files saved from them (ARCHITECTURE s8).

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use latch_shared::{ExportAudio, has_project};
use slint::{ComponentHandle, Weak};

use crate::levels::Levels;
use crate::parts::Parts;
use crate::plan::{self, Choices, LIMITS, Plan, What, lines, megabytes, summary, wrong_names};
use crate::player::{self, Player};
use crate::projects::{self, Edit, Project};
use crate::shrink::{self, Expected, Shrink};
use crate::trim::{self, Mp4, Target};
use crate::waveform::{self, Colours, Waveform};
use crate::{
    App, Editor, PLAYER_PAGE, PartRow, Theme, TrackRow, gallery, library, model, refill, settings,
    share_page, shell,
};

/// How a recording is opened.
#[derive(Clone, Copy, Default, PartialEq)]
pub enum Opening {
    #[default]
    Play,
    Edit,
    Export,
}

/// The open recording. Events of an earlier one carry another id and are ignored.
#[derive(Default)]
struct Playing {
    id: u64,
    player: Option<Player>,
    path: PathBuf,
    opening: Opening,
    /// Space for the picture in physical pixels.
    view: (u32, u32),
    /// Time of the picture shown, in microseconds like the parts.
    picture: i64,
    parts: Parts,
    /// The end (`true`) or start of the selected part was put here and goes to the picture that the
    /// player finds.
    snap: Option<(bool, i64)>,
    waveform: Option<Waveform>,
    /// The seconds from and to which the timeline shows, and the size of its lanes in physical pixels.
    timeline: (f64, f64, (u32, u32)),
    /// Picture sizes for an export, the recording's own first.
    sizes: Vec<(u32, u32)>,
    /// The names of the audio tracks.
    tracks: Vec<String>,
    levels: Levels,
    plan: Plan,
    /// As it was read or saved last.
    project: Project,
    unreadable: bool,
    /// Its file exists.
    stored: bool,
    /// The recording is open and its project, if any, could be read: changes are saved.
    keeps: bool,
    /// Changes with everything that decides what an export gives.
    version: u64,
}

/// All that decides what a file will be like.
#[derive(Clone, PartialEq)]
struct Look {
    source: PathBuf,
    ranges: Vec<(i64, i64)>,
    options: Mp4,
    levels: Vec<f32>,
}

/// What the panel knows about the files to come.
#[derive(Default)]
struct Export {
    /// What earlier looks at the recording found.
    known: Vec<(Look, Result<Expected, String>)>,
    /// Waits until the choices stay the same for a moment.
    delay: slint::Timer,
    /// Storing `true` stops the look at the recording that is running.
    looking: Arc<AtomicBool>,
    saved: Vec<PathBuf>,
}

/// Where the finished files are reported.
#[derive(Clone, Copy)]
struct Report {
    id: u64,
    version: u64,
    seconds: f64,
}

/// What follows when the files are saved.
enum After {
    /// They are reported, in the panel or as a note.
    Report(Option<Report>),
    /// Gets the new files if all of them could be saved.
    Share(Box<dyn FnOnce(&App, Vec<PathBuf>) + Send>),
}

/// A file to save.
struct Job {
    source: PathBuf,
    ranges: Vec<(i64, i64)>,
    levels: Vec<f32>,
    target: Target,
    name: Option<String>,
}

thread_local! {
    static PLAYING: RefCell<Playing> = RefCell::default();
    static EXPORT: RefCell<Export> = RefCell::default();
    /// Waits until an edit stays the same for a moment.
    static STORING: slint::Timer = slint::Timer::default();
    /// Set while files are being saved; storing `true` cancels it.
    static SAVING: RefCell<Option<Arc<AtomicBool>>> = const { RefCell::new(None) };
}

impl Playing {
    fn send(&self, command: player::Command) {
        if let Some(player) = &self.player {
            player.send(command);
        }
    }

    fn edit(&self) -> Edit {
        Edit {
            parts: self.parts.iter().cloned().collect(),
            levels: self.levels.kept(),
            combined: self.levels.combined,
            plan: self.plan.clone(),
        }
    }

    /// Continues the project; what does not fit the recording is changed.
    fn restore(&mut self) {
        let Edit {
            parts,
            levels,
            combined,
            plan,
        } = self.project.edit.clone();
        self.parts.restore(&parts, self.project.selected);
        self.levels.restore(&levels, combined);
        self.plan = plan;
        let choices = self
            .parts
            .iter_mut()
            .filter_map(|part| part.choices.as_mut());
        for choices in choices.chain([&mut self.plan.common]) {
            if choices.picture > self.sizes.len() {
                choices.picture = 0;
            }
        }
    }

    /// While a recording is edited it has a project, even without a change yet: the storage limit must not
    /// delete it meanwhile.
    fn hold(&mut self) -> Result<(), String> {
        match self.keeps && !self.stored {
            true => self.write(true),
            false => Ok(()),
        }
    }

    /// Saves the edit if it has changed. At the `end` of the editing also where the user is in it, and
    /// nothing is left of one without content.
    fn store(&mut self, end: bool) -> Result<(), String> {
        if !self.keeps {
            return Ok(());
        }
        let edit = self.edit();
        let blank = edit.is_blank() && self.project.name.is_none();
        if blank && (end || !self.stored) {
            if self.stored {
                projects::remove(&self.path)?;
            }
            (self.stored, self.project.edit) = (false, edit);
            return Ok(());
        }
        let changed = edit != self.project.edit;
        let here = (self.parts.selected, self.picture);
        let moved = here != (self.project.selected, self.project.position);
        if changed || end && moved && self.stored && has_project(&self.path) {
            self.write(changed)?;
        }
        Ok(())
    }

    fn write(&mut self, changed: bool) -> Result<(), String> {
        let mut project = Project {
            selected: self.parts.selected,
            position: self.picture,
            edit: self.edit(),
            ..self.project.clone()
        };
        if changed {
            project.changed = library::local_stamp(None);
        }
        projects::write(&self.path, &project)?;
        (self.project, self.stored) = (project, true);
        Ok(())
    }

    /// Of all files together.
    fn seconds(&self) -> f64 {
        match self.plan.what(&self.parts) {
            What::Whole => self.parts.duration as f64 / 1e6,
            _ => self.parts.seconds(),
        }
    }

    fn files(&self) -> Result<Vec<plan::File>, String> {
        self.plan.files(&self.path, &self.parts, &self.sizes)
    }

    fn look(&self, file: &plan::File) -> Look {
        Look {
            source: self.path.clone(),
            ranges: file.ranges.clone(),
            options: match file.target {
                Target::Mp4(options) => options,
                Target::Mkv => Mp4::default(),
            },
            levels: self.levels.saved(),
        }
    }
}

fn micros(seconds: f32) -> i64 {
    (f64::from(seconds) * 1e6) as i64
}

pub fn open(ui: &App, path: PathBuf, opening: Opening) {
    gallery::leave(ui);
    let view = ui.global::<Editor>();
    let (title, subtitle) = gallery::heading(&path);
    view.set_title(title.into());
    view.set_subtitle(subtitle.into());
    view.set_favourite(gallery::is_favourite(&path));
    view.set_details(Default::default());
    view.set_picture(Default::default());
    view.set_position(0.0);
    view.set_duration(0.0);
    view.set_playing(true);
    view.set_editing(false);
    view.set_tab(1);
    view.set_saved(false);
    view.set_failure("".into());
    ui.set_notice("".into());
    ui.set_note("".into());
    let (project, unreadable) = match projects::read(&path) {
        Ok(project) => (project, false),
        Err(error) => {
            ui.set_notice(format!("{error} Changes to this recording are not kept.").into());
            (None, true)
        }
    };
    let weak = ui.as_weak();
    let separate =
        settings::EXPORT_AUDIO.get(ui.get_export_audio() as usize) == Some(&ExportAudio::Separate);
    PLAYING.with_borrow_mut(|playing| {
        let id = playing.id + 1;
        let player = Player::open(path.clone(), move |event| {
            let _ = weak.upgrade_in_event_loop(move |ui| show_event(&ui, id, event));
        });
        player.send(player::Command::Volume(view.get_volume()));
        player.send(player::Command::Size(playing.view.0, playing.view.1));
        *playing = Playing {
            id,
            player: Some(player),
            path: path.clone(),
            opening,
            stored: project.is_some(),
            unreadable,
            project: project.unwrap_or_default(),
            view: playing.view,
            timeline: playing.timeline,
            plan: Plan {
                common: Choices {
                    picture: 0,
                    separate,
                    ..playing.plan.common.clone()
                },
                ..Plan::default()
            },
            ..Playing::default()
        };
        show_parts(ui, playing);
        show_levels(ui, playing);
    });
    stop_looking();
    EXPORT.with_borrow_mut(|export| export.known.clear());
    draw_waveform(ui);
    gallery::describe(ui, &path);
    ui.set_page(PLAYER_PAGE);
}

pub fn close(ui: &App) {
    let view = ui.global::<Editor>();
    store(ui, view.get_editing());
    PLAYING.with_borrow_mut(|playing| {
        (playing.player, playing.waveform) = (None, None);
        playing.keeps = false;
    });
    stop_looking();
    view.set_playing(false);
    view.set_picture(Default::default());
    view.set_editing(false);
    view.set_full(false);
}

/// Latch is being closed.
pub fn finish(ui: &App) {
    store(ui, ui.global::<Editor>().get_editing());
}

fn store(ui: &App, end: bool) {
    STORING.with(slint::Timer::stop);
    if let Err(error) = PLAYING.with_borrow_mut(|playing| playing.store(end)) {
        ui.set_notice(error.into());
    }
}

/// Something about the edit may have changed.
fn store_soon(ui: &App) {
    let weak = ui.as_weak();
    let delay = Duration::from_millis(500);
    STORING.with(|storing| {
        storing.start(slint::TimerMode::SingleShot, delay, move || {
            if let Some(ui) = weak.upgrade() {
                store(&ui, false);
            }
        });
    });
}

/// The recording has another name; it stays open.
pub fn renamed(ui: &App, from: &Path, to: &Path) {
    let open = PLAYING.with_borrow_mut(|playing| {
        let open = playing.path == from;
        if open {
            playing.path = to.to_owned();
        }
        open
    });
    if open && ui.get_page() == PLAYER_PAGE {
        let view = ui.global::<Editor>();
        let (title, subtitle) = gallery::heading(to);
        view.set_title(title.into());
        view.set_subtitle(subtitle.into());
        gallery::describe(ui, to);
        plan_changed(ui);
    }
}

/// Leaves the player if one of these files is open.
pub fn deleting(ui: &App, paths: &[PathBuf]) {
    let open = PLAYING.with_borrow(|playing| paths.contains(&playing.path));
    if open && ui.get_page() == PLAYER_PAGE {
        ui.invoke_navigate(0);
    }
}

/// Whether this is the recording that the player shows.
pub fn shows(ui: &App, path: &Path) -> bool {
    ui.get_page() == PLAYER_PAGE && PLAYING.with_borrow(|playing| playing.path == path)
}

fn show_event(ui: &App, id: u64, event: player::Event) {
    use player::Event;
    if matches!(event, Event::Closed) {
        // The file can be deleted again.
        gallery::refresh(&ui.as_weak());
    }
    let view = ui.global::<Editor>();
    let opened = matches!(event, Event::Opened { .. });
    let mut snapped = false;
    let opening = PLAYING.with_borrow_mut(|open| {
        let player = open.player.as_ref().filter(|_| open.id == id)?;
        match event {
            Event::Opened {
                duration,
                tracks,
                size,
                interval,
                format,
                hdr,
            } => {
                view.set_video_format(match (format, hdr) {
                    ("", _) | (_, false) => format.into(),
                    _ => format!("{format} HDR").into(),
                });
                view.set_hdr(hdr);
                open.parts = Parts::new(duration, interval);
                open.sizes = shrink::sizes(size);
                open.levels = Levels::new(tracks.len());
                open.tracks = track_names(tracks);
                if duration > 0 {
                    if open.stored {
                        open.restore();
                    }
                    open.project.edit = open.edit();
                    open.keeps = !open.unreadable;
                    if open.stored && open.opening != Opening::Play {
                        let position = open.project.position.clamp(0, duration);
                        open.picture = position;
                        open.send(player::Command::Seek(position));
                    }
                }
                let sizes = open.sizes.iter().map(|size| lines(*size).into());
                let pictures = std::iter::once("Automatic".into()).chain(sizes);
                view.set_pictures(model(pictures.collect()));
                view.set_aspect(size.0.max(1) as f32 / size.1.max(1) as f32);
                view.set_duration(duration as f32 / 1e6);
                view.invoke_show(0.0, duration as f32 / 1e6);
                show_parts(ui, open);
                show_levels(ui, open);
            }
            Event::Picture => {
                if let Some(picture) = player.picture() {
                    let old = view.get_picture().to_rgb8();
                    view.set_picture(slint::Image::from_rgb8(picture));
                    if let Some(old) = old {
                        player.recycle(old);
                    }
                }
            }
            Event::State {
                playing,
                position,
                picture,
            } => {
                open.picture = picture;
                view.set_playing(playing);
                view.set_position(position as f32 / 1e6);
                view.set_can_split(open.parts.splits(picture));
                if let Some((end, _)) = open.snap.take_if(|(_, at)| *at == position) {
                    open.parts.drag(end, picture);
                    show_parts(ui, open);
                    snapped = true;
                }
            }
            Event::Failed(error) => {
                view.set_playing(false);
                ui.set_notice(error.into());
            }
            Event::Closed => {}
        }
        Some(open.opening).filter(|_| opened && open.parts.duration > 0)
    });
    if snapped {
        store_soon(ui);
        show_expected(ui);
    }
    let Some(opening) = opening else { return };
    read_waveform(ui);
    plan_changed(ui);
    if opening != Opening::Play {
        view.set_editing(true);
    }
    if opening == Opening::Export {
        view.set_side(true);
    }
}

fn track_names(titles: Vec<String>) -> Vec<String> {
    let alone = titles.len() == 1;
    let names = titles.into_iter().enumerate();
    names
        .map(|(index, title)| match title.is_empty() {
            false => title,
            true if alone => "Sound".into(),
            true => format!("Track {}", index + 1),
        })
        .collect()
}

/// Brings the parts to the timeline and the list.
fn show_parts(ui: &App, playing: &mut Playing) {
    let view = ui.global::<Editor>();
    playing.version += 1;
    let Playing {
        parts,
        plan,
        sizes,
        path,
        ..
    } = &*playing;
    let several = playing.tracks.len() > 1;
    let what = plan.what(parts);
    let names = plan.names(path, parts);
    let files = plan.files(path, parts, sizes);
    let (wrong, name_problem) = match &files {
        Ok(files) => wrong_names(path, files),
        Err(_) => (Vec::new(), None),
    };
    let clock = |time: i64| library::duration_label(Duration::from_micros(time.max(0) as u64));
    // Like the position under the picture.
    let passed = |time: i64| clock(time.max(0) / 1_000_000 * 1_000_000);
    let rows = parts.ranges().into_iter().enumerate();
    let rows = rows.map(|(index, (first, last))| PartRow {
        from: first as f32 / 1e6,
        to: last as f32 / 1e6,
        selected: index == parts.selected,
        times: format!("{} to {}", passed(first), passed(last)).into(),
        length: clock(last - first).into(),
        name: names.get(index).map(Into::into).unwrap_or_default(),
        extension: plan.choices(parts, index).extension().into(),
        wrong: what == What::Each && wrong.get(index) == Some(&true),
        settings: plan.choices(parts, index).label(sizes, several).into(),
    });
    view.set_parts(refill(view.get_parts(), rows.collect()));
    view.set_marked(!parts.is_empty());
    view.set_can_split(parts.splits(playing.picture));
    view.set_parts_length(clock((parts.seconds() * 1e6) as i64).into());
    if let Some((first, last)) = parts.current() {
        view.set_mark_from(first as f32 / 1e6);
        view.set_mark_to(last as f32 / 1e6);
    }
    if view.get_looping() {
        view.set_looping(!parts.is_empty());
        playing.send(player::Command::Loop(parts.current()));
    }

    let choices = plan.choices(parts, parts.selected);
    view.set_what(what as i32);
    view.set_per_part(plan.is_per_part(parts));
    view.set_part_title(format!("Part {}", parts.selected + 1).into());
    view.set_mkv(choices.mkv);
    view.set_limit(choices.limit_choice() as i32);
    view.set_limit_text(choices.limit.as_str().into());
    view.set_picture_size(choices.picture as i32);
    view.set_separate(choices.separate);
    view.set_keep_format(choices.keep_format);
    view.set_to_sdr(choices.sdr());
    view.set_name(names.first().map(Into::into).unwrap_or_default());
    let problem = files.as_ref().err().cloned().or(name_problem);
    view.set_problem(problem.unwrap_or_default().into());
    let count = files.map_or(parts.len(), |files| files.len());
    view.set_export_text(
        match what {
            What::Each => format!("Export {count} files"),
            _ => format!("Export {}", choices.extension().to_uppercase()),
        }
        .into(),
    );
}

/// The parts, levels or choices are others: shows them and what an export gives now.
fn plan_changed(ui: &App) {
    PLAYING.with_borrow_mut(|playing| show_parts(ui, playing));
    let view = ui.global::<Editor>();
    view.set_saved(false);
    view.set_failure("".into());
    store_soon(ui);
    show_expected(ui);
}

fn change_plan(ui: &App, change: impl FnOnce(&mut Plan, &mut Parts)) {
    PLAYING.with_borrow_mut(|playing| change(&mut playing.plan, &mut playing.parts));
    plan_changed(ui);
}

/// Changes the parts, given the time of the picture shown. The answer of `change` is a problem to show.
fn change_parts(ui: &App, change: impl FnOnce(&mut Parts, i64) -> Option<&'static str>) {
    let changed = PLAYING.with_borrow_mut(|playing| {
        if playing.parts.duration == 0 {
            return false;
        }
        playing.snap = None;
        let problem = change(&mut playing.parts, playing.picture);
        ui.set_note("".into());
        ui.set_notice(problem.unwrap_or_default().into());
        true
    });
    if changed {
        plan_changed(ui);
    }
}

/// Moves an end of the selected part. The picture there is shown, and if the end `stays`, it goes
/// exactly to that picture.
fn drag_edge(ui: &App, end: bool, seconds: f32, stays: bool) {
    let moved = PLAYING.with_borrow_mut(|playing| {
        let Some(at) = playing.parts.drag(end, micros(seconds)) else {
            return false;
        };
        if ui.global::<Editor>().get_playing() {
            playing.send(player::Command::Pause);
        }
        playing.snap = stays.then_some((end, at));
        playing.send(player::Command::Seek(at));
        true
    });
    if moved {
        plan_changed(ui);
    }
}

fn select_part(ui: &App, index: i32) {
    change_parts(ui, |parts, _| {
        parts.select(index.max(0) as usize);
        None
    });
    let start = PLAYING.with_borrow(|playing| playing.parts.current());
    if let Some((first, _)) = start {
        ui.global::<Editor>().invoke_seek_to(first as f32 / 1e6);
    }
}

fn set_looping(ui: &App, on: bool) {
    let view = ui.global::<Editor>();
    PLAYING.with_borrow(|playing| {
        let part = playing.parts.current().filter(|_| on);
        view.set_looping(part.is_some());
        playing.send(player::Command::Loop(part));
        if let Some((first, _)) = part {
            playing.send(player::Command::Seek(first));
            if !view.get_playing() {
                playing.send(player::Command::Toggle);
            }
        }
    });
}

/// Brings the levels to the timeline and the player. The plain player plays the recording as it is.
fn show_levels(ui: &App, playing: &mut Playing) {
    let view = ui.global::<Editor>();
    let Playing { levels, tracks, .. } = playing;
    let lanes = levels.lanes().into_iter().enumerate();
    let rows = lanes.map(|(lane, shown)| {
        let percent = levels.percent(lane);
        TrackRow {
            name: match &shown[..] {
                [track] => tracks[*track].as_str().into(),
                _ => "All sound".into(),
            },
            level: levels.label(lane).into(),
            percent: percent.iter().copied().max().unwrap_or(100) as f32,
            changed: percent.iter().any(|percent| *percent != 100),
            muted: levels.is_muted(lane),
        }
    });
    let rows = if tracks.is_empty() {
        Vec::new()
    } else {
        rows.collect()
    };
    view.set_tracks(refill(view.get_tracks(), rows));
    view.set_several_tracks(tracks.len() > 1);
    view.set_combined(levels.combined);
    let heard = match view.get_editing() {
        true => levels.saved(),
        false => Vec::new(),
    };
    playing.send(player::Command::Levels(heard));
}

fn change_levels(ui: &App, change: impl FnOnce(&mut Levels)) {
    let changed = PLAYING.with_borrow_mut(|playing| {
        let before = playing.levels.saved();
        change(&mut playing.levels);
        show_levels(ui, playing);
        before != playing.levels.saved()
    });
    draw_waveform(ui);
    store_soon(ui);
    if changed {
        plan_changed(ui);
    }
}

/// Starts reading the sound for the timeline.
fn read_waveform(ui: &App) {
    let weak = ui.as_weak();
    PLAYING.with_borrow_mut(|playing| {
        let id = playing.id;
        let changed = move |closed| {
            let _ = weak.upgrade_in_event_loop(move |ui| {
                let open = PLAYING.with_borrow(|now| now.id == id && now.waveform.is_some());
                if open {
                    draw_waveform(&ui);
                } else if closed {
                    // The file can be deleted again.
                    gallery::refresh(&ui.as_weak());
                }
            });
        };
        playing.waveform = Some(Waveform::read(playing.path.clone(), changed));
    });
}

fn draw_waveform(ui: &App) {
    let view = ui.global::<Editor>();
    let theme = ui.global::<Theme>();
    let pixel =
        |colour: slint::Color| slint::Rgb8Pixel::new(colour.red(), colour.green(), colour.blue());
    let surface = theme.get_surface();
    let scale = ui.window().scale_factor();
    PLAYING.with_borrow(|playing| {
        let (from, span, size) = playing.timeline;
        let Some(waveform) = &playing.waveform else {
            view.set_wave(Default::default());
            view.set_wave_rest(Default::default());
            return;
        };
        let shown = waveform::View {
            from,
            span,
            size,
            bar: ((2.0 * scale).round() as u32, (3.0 * scale).round() as u32),
        };
        let levels = playing.levels.saved();
        let lanes: Vec<waveform::Lane> = match view.get_editing() && !view.get_full() {
            true => {
                let lanes = playing.levels.lanes().into_iter();
                let level = |track: usize| (track, levels[track]);
                lanes
                    .map(|lane| lane.into_iter().map(level).collect())
                    .collect()
            }
            false => vec![(0..levels.len()).map(|track| (track, 1.0)).collect()],
        };
        let draw = |sound: slint::Color| {
            let colours = Colours {
                background: pixel(surface),
                sound: pixel(sound),
            };
            slint::Image::from_rgb8(waveform.draw(shown, &lanes, colours))
        };
        view.set_wave(draw(theme.get_accent()));
        view.set_wave_rest(draw(theme.get_faint().mix(&surface, 0.55)));
    });
}

/// Stops looking for the expected result.
fn stop_looking() {
    EXPORT.with_borrow(|export| {
        export.delay.stop();
        export.looking.store(true, Ordering::Relaxed);
    });
}

fn panel_open(ui: &App) -> bool {
    let view = ui.global::<Editor>();
    ui.get_page() == PLAYER_PAGE
        && view.get_editing()
        && view.get_side()
        && view.get_tab() == 0
        && !view.get_full()
}

/// Shows what the current choices will give. What is not known yet is looked for a moment after the last
/// change, while the panel is open.
fn show_expected(ui: &App) {
    stop_looking();
    let view = ui.global::<Editor>();
    let missing = PLAYING.with_borrow(|playing| {
        let Ok(files) = playing.files() else {
            return true;
        };
        EXPORT.with_borrow(|export| {
            let known = |file| {
                let look = playing.look(file);
                let known = export.known.iter().find(|(other, _)| *other == look);
                known.map(|(_, expected)| (file, expected))
            };
            let known: Option<Vec<_>> = files.iter().map(known).collect();
            let (heading, more, warn) = match &known {
                Some(known) => {
                    let rate = 1e6 / playing.parts.interval.max(1) as f64;
                    let selected = playing.plan.is_per_part(&playing.parts);
                    let selected = selected.then_some(playing.parts.selected);
                    summary(known, playing.seconds(), rate, selected)
                }
                None => ("Working out the result...".into(), String::new(), false),
            };
            view.set_expected(heading.into());
            view.set_expected_more(more.into());
            view.set_expected_warn(warn);
            known.is_none()
        })
    });
    if !missing || !panel_open(ui) || view.get_saving() || !view.get_problem().is_empty() {
        return;
    }
    let weak = ui.as_weak();
    EXPORT.with_borrow(|export| {
        let delay = Duration::from_millis(400);
        export
            .delay
            .start(slint::TimerMode::SingleShot, delay, move || {
                if let Some(ui) = weak.upgrade() {
                    look(&ui);
                }
            });
    });
}

fn look(ui: &App) {
    let looks: Vec<Look> = PLAYING.with_borrow(|playing| {
        let files = playing.files().unwrap_or_default();
        files.iter().map(|file| playing.look(file)).collect()
    });
    let cancelled = Arc::new(AtomicBool::new(false));
    let looks: Vec<Look> = EXPORT.with_borrow_mut(|export| {
        export.looking = cancelled.clone();
        let known = |look: &Look| export.known.iter().any(|(other, _)| other == look);
        looks.into_iter().filter(|look| !known(look)).collect()
    });
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        for look in looks {
            let shrink = Shrink {
                source: &look.source,
                part: Path::new(""),
                ranges: &look.ranges,
                levels: &look.levels,
                options: look.options,
                cancelled: &cancelled,
            };
            let found = shrink.expect();
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            let _ = weak.upgrade_in_event_loop({
                let cancelled = cancelled.clone();
                move |ui| {
                    EXPORT.with_borrow_mut(|export| {
                        // Dragging makes many that are never asked for again.
                        if export.known.len() >= 100 {
                            let _ = export.known.swap_remove(0);
                        }
                        export.known.push((look, found));
                    });
                    if !cancelled.load(Ordering::Relaxed) {
                        show_found(&ui);
                    }
                }
            });
        }
    });
}

/// Another file is known; the look at the rest goes on.
fn show_found(ui: &App) {
    let complete = PLAYING.with_borrow(|playing| {
        let files = playing.files().unwrap_or_default();
        EXPORT.with_borrow(|export| {
            files.iter().all(|file| {
                let look = playing.look(file);
                export.known.iter().any(|(other, _)| *other == look)
            })
        })
    });
    if complete {
        show_expected(ui);
    }
}

fn export(ui: &App) {
    let view = ui.global::<Editor>();
    // Files may have come since the names were checked.
    PLAYING.with_borrow_mut(|playing| show_parts(ui, playing));
    if !view.get_problem().is_empty() || view.get_saving() {
        return;
    }
    // The export needs the graphics card itself now.
    stop_looking();
    let (jobs, report) = PLAYING.with_borrow(|playing| {
        let files = playing.files().unwrap_or_default().into_iter();
        let jobs = files.map(|file| {
            let look = playing.look(&file);
            let expected = EXPORT.with_borrow(|export| {
                let known = export.known.iter().find(|(other, _)| *other == look);
                known.and_then(|(_, expected)| expected.clone().ok())
            });
            let expected = expected.filter(|expected| !expected.copied);
            Job {
                source: look.source,
                levels: look.levels,
                ranges: file.ranges,
                target: match file.target {
                    Target::Mkv => Target::Mkv,
                    Target::Mp4(options) => Target::Mp4(Mp4 {
                        expected: expected.map(|expected| expected.picture),
                        ..options
                    }),
                },
                name: Some(file.name),
            }
        });
        let report = Report {
            id: playing.id,
            version: playing.version,
            seconds: playing.seconds(),
        };
        (jobs.collect(), report)
    });
    save(ui, jobs, After::Report(Some(report)));
}

/// Exports whole recordings chosen in the library, each to an MP4 of its own.
pub fn export_files(ui: &App, files: Vec<PathBuf>, limit: &str) -> Result<(), String> {
    let jobs = whole_files(files, ui.get_export_merged(), plan::limit(limit)?);
    save(ui, jobs, After::Report(None));
    Ok(())
}

/// Makes MP4s that any chat can play of whole recordings; `then` gets them in the same order.
pub fn make_mp4s(
    ui: &App,
    files: Vec<PathBuf>,
    limit: Option<u64>,
    then: impl FnOnce(&App, Vec<PathBuf>) + Send + 'static,
) {
    // Chats play only the first track.
    save(
        ui,
        whole_files(files, true, limit),
        After::Share(Box::new(then)),
    );
}

fn whole_files(files: Vec<PathBuf>, merge_audio: bool, limit: Option<u64>) -> Vec<Job> {
    let target = Target::Mp4(Mp4 {
        merge_audio,
        limit,
        h264: true,
        ..Default::default()
    });
    let jobs = files.into_iter().map(|source| Job {
        source,
        ranges: Vec::new(),
        levels: Vec::new(),
        target,
        name: None,
    });
    jobs.collect()
}

/// Shows that files are being saved, unless that is going on already. Storing `true` in the result cancels it.
fn begin(ui: &App) -> Option<Arc<AtomicBool>> {
    if SAVING.with_borrow(Option::is_some) {
        return None;
    }
    let cancelled = Arc::new(AtomicBool::new(false));
    SAVING.set(Some(cancelled.clone()));
    show_progress(ui, 0.0, "Exporting 0 %");
    ui.global::<Editor>().set_saving(true);
    ui.set_notice("".into());
    ui.set_note("".into());
    Some(cancelled)
}

fn show_progress(ui: &App, share: f32, text: &str) {
    let view = ui.global::<Editor>();
    view.set_progress(share);
    view.set_saving_text(text.into());
}

/// Saves the files one after the other on their own thread. It goes on when the player is left.
fn save(ui: &App, jobs: Vec<Job>, after: After) {
    if jobs.is_empty() {
        return;
    }
    let Some(cancelled) = begin(ui) else {
        return;
    };
    if matches!(after, After::Report(_)) {
        let view = ui.global::<Editor>();
        view.set_saved(false);
        view.set_failure("".into());
    }
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        // One bad recording must not keep the others from being saved.
        let several = jobs.iter().any(|job| job.source != jobs[0].source);
        let count = jobs.len();
        let mut saved = Vec::new();
        let mut failure = None;
        for (number, job) in jobs.iter().enumerate() {
            let progress = |share: f32| {
                let share = (number as f32 + share) / count as f32;
                let percent = (share * 100.0).round();
                let text = match count {
                    1 => format!("Exporting {percent} %"),
                    _ => format!("File {} of {count}, {percent} %", number + 1),
                };
                let _ = weak.upgrade_in_event_loop(move |ui| show_progress(&ui, share, &text));
            };
            let name = job.name.as_deref();
            match trim::save(
                &job.source,
                &job.ranges,
                &job.levels,
                job.target,
                name,
                progress,
                &cancelled,
            ) {
                Ok(file) => saved.push(file),
                Err(error) => {
                    failure = Some(error);
                    if !several || cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                }
            }
        }
        let _ = weak.upgrade_in_event_loop(move |ui| {
            SAVING.set(None);
            ui.global::<Editor>().set_saving(false);
            let failure = failure.map(|error| match saved.len() {
                0 => error,
                done => format!("{done} of {count} files were saved. {error}"),
            });
            match (after, failure) {
                (After::Report(report), failure) => show_saved(&ui, &saved, failure, report),
                (After::Share(_), Some(error)) => ui.set_notice(error.into()),
                // Cancelled when the last file was as good as finished.
                (After::Share(_), None) if cancelled.load(Ordering::Relaxed) => {
                    ui.set_notice("Sharing was cancelled.".into());
                }
                (After::Share(then), None) => {
                    then(&ui, saved.into_iter().map(|file| file.path).collect());
                }
            }
            gallery::refresh(&ui.as_weak());
        });
    });
}

/// In the panel, if it still shows what was saved; else as a note.
fn show_saved(ui: &App, saved: &[trim::Saved], failure: Option<String>, report: Option<Report>) {
    let view = ui.global::<Editor>();
    if !saved.is_empty() {
        let paths = saved.iter().map(|file| file.path.clone()).collect();
        EXPORT.with_borrow_mut(|export| export.saved = paths);
    }
    let same = report.filter(|report| {
        let now = PLAYING.with_borrow(|playing| (playing.id, playing.version));
        panel_open(ui) && now == (report.id, report.version)
    });
    let Some(report) = same else {
        match failure {
            Some(error) => ui.set_notice(error.into()),
            None => ui.set_note(saved_label(saved).into()),
        }
        if panel_open(ui) {
            plan_changed(ui);
        }
        return;
    };
    if let Some(error) = failure {
        plan_changed(ui);
        view.set_failure(error.into());
        return;
    }
    let names = saved.iter().map(|file| file_name(file).into());
    view.set_saved_names(model(names.collect()));
    let long = library::duration_label(Duration::from_secs_f64(report.seconds));
    let mut more = format!("{}, {long} long", megabytes(bytes(saved)));
    if let [file] = saved
        && let Some(size) = file.shrunk
    {
        more += &format!(", {}", lines(size));
    }
    more += &early_label(saved);
    view.set_saved_more(more.into());
    view.set_saved(true);
}

fn file_name(saved: &trim::Saved) -> String {
    let name = saved.path.file_name().unwrap_or_default();
    name.to_string_lossy().into_owned()
}

fn bytes(saved: &[trim::Saved]) -> u64 {
    let size = |saved: &trim::Saved| std::fs::metadata(&saved.path).map_or(0, |file| file.len());
    saved.iter().map(size).sum()
}

fn saved_label(saved: &[trim::Saved]) -> String {
    let size = megabytes(bytes(saved));
    let mut note = match saved {
        [one] => match one.shrunk {
            Some((width, height)) => format!(
                "Saved {}. It has {size} at {width} x {height}.",
                file_name(one)
            ),
            None => format!(
                "Saved {}. It has {size} with unchanged pictures.",
                file_name(one)
            ),
        },
        several => format!("Saved {} files. Together they have {size}.", several.len()),
    };
    note += &early_label(saved);
    note
}

/// Says so if a start could not be exact.
fn early_label(saved: &[trim::Saved]) -> String {
    let early = saved.iter().filter_map(|saved| saved.early.as_ref());
    let Some((early, reason)) = early.max_by_key(|early| early.0) else {
        return String::new();
    };
    let early = *early as f64 / 1e6;
    match saved {
        [_] => format!(" It starts {early:.1} s before the mark because {reason}."),
        _ => format!(" Some start up to {early:.1} s before the mark because {reason}."),
    }
}

fn cancel() {
    SAVING.with_borrow(|saving| {
        if let Some(cancelled) = saving {
            cancelled.store(true, Ordering::Relaxed);
        }
    });
}

fn physical(ui: &App, width: f32, height: f32) -> (u32, u32) {
    let scale = ui.window().scale_factor();
    let pixels = |length: f32| (length * scale).round().max(0.0) as u32;
    (pixels(width), pixels(height))
}

pub fn connect(ui: &App) {
    let view = ui.global::<Editor>();
    let weak = ui.as_weak();
    let limits = LIMITS.iter().map(|limit| format!("{limit} MB").into());
    let limits = std::iter::once("No limit".into()).chain(limits);
    view.set_limits(model(limits.chain(["Other".into()]).collect()));
    view.set_side(!gallery::panel_closed());

    fn send(command: player::Command) {
        PLAYING.with_borrow(|playing| playing.send(command));
    }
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
    view.on_toggle(|| send(player::Command::Toggle));
    view.on_step(|forward| send(player::Command::Step(forward)));
    view.on_seek(|seconds| send(player::Command::Seek(micros(seconds))));
    view.on_volume_changed(|volume| send(player::Command::Volume(volume)));
    on!(on_resized, |ui, width, height| {
        let size = physical(&ui, width, height);
        PLAYING.with_borrow_mut(|playing| playing.view = size);
        send(player::Command::Size(size.0, size.1));
    });
    // Nothing is decoded or drawn for a window nobody sees.
    on!(on_check_visible, |ui| if ui.window().is_minimized() {
        send(player::Command::Pause);
    });
    on!(on_full_changed, |ui, full| {
        ui.window().set_fullscreen(full);
        draw_waveform(&ui);
    });
    on!(on_side_changed, |ui, open| {
        gallery::set_panel_closed(!open);
        // Only looked for while it can be seen.
        show_expected(&ui);
    });
    on!(on_act, |ui, action| act(&ui, &action));
    on!(on_editing_changed, |ui, editing| {
        if editing {
            ui.global::<Editor>().set_tab(0);
            if let Err(error) = PLAYING.with_borrow_mut(Playing::hold) {
                ui.set_notice(error.into());
            }
        } else {
            store(&ui, true);
            set_looping(&ui, false);
            stop_looking();
        }
        PLAYING.with_borrow_mut(|playing| show_levels(&ui, playing));
        draw_waveform(&ui);
    });

    on!(on_mark, |ui, end| change_parts(&ui, |parts, at| {
        parts.mark(end, at);
        None
    }));
    on!(on_new_part, |ui| change_parts(&ui, |parts, at| {
        let inside = "There is a part here already. Split it, or go to another place first.";
        (!parts.add(at)).then_some(inside)
    }));
    on!(on_split_part, |ui| change_parts(&ui, |parts, at| {
        let outside = "There is nothing to split here. Go to a place inside a part first.";
        (!parts.split(at)).then_some(outside)
    }));
    on!(on_remove_part, |ui, index| change_parts(&ui, |parts, _| {
        match usize::try_from(index) {
            Ok(index) => parts.remove(index),
            Err(_) => parts.remove(parts.selected),
        }
        None
    }));
    on!(on_select_part, |ui, index| select_part(&ui, index));
    on!(on_select_at, |ui, seconds| {
        let other = PLAYING.with_borrow_mut(|playing| {
            let before = playing.parts.selected;
            playing.parts.select_at(micros(seconds));
            let other = before != playing.parts.selected;
            if other {
                playing.snap = None;
            }
            other
        });
        if other {
            plan_changed(&ui);
        }
    });
    on!(on_grab_edge, |ui, edge| change_parts(&ui, |parts, _| {
        parts.select(edge.max(0) as usize / 2);
        None
    }));
    view.on_edge_at(|seconds, within| {
        let edge = PLAYING.with_borrow(|playing| {
            let (at, within) = (micros(seconds), micros(within));
            playing.parts.edge(at, within)
        });
        edge.map_or(-1, |edge| edge as i32)
    });
    on!(on_drag_edge, |ui, end, seconds, stays| drag_edge(
        &ui, end, seconds, stays
    ));
    on!(on_set_looping, |ui, on| set_looping(&ui, on));

    on!(on_draw_wave, |ui, from, span, width, height| {
        let size = physical(&ui, width, height);
        PLAYING.with_borrow_mut(|playing| playing.timeline = (from.into(), span.into(), size));
        draw_waveform(&ui);
    });
    on!(on_combine, |ui, combined| change_levels(&ui, |levels| {
        levels.combined = combined;
    }));
    on!(on_change_level, |ui, lane, by| change_levels(
        &ui,
        |levels| levels.change(lane as usize, by)
    ));
    on!(on_grab_level, |ui, _lane| change_levels(&ui, Levels::grab));
    on!(on_drag_level, |ui, lane, by| change_levels(&ui, |levels| {
        levels.drag(lane as usize, by);
    }));
    on!(on_reset_level, |ui, lane| change_levels(&ui, |levels| {
        levels.reset(lane as usize);
    }));
    on!(on_mute_track, |ui, lane| change_levels(&ui, |levels| {
        levels.mute(lane as usize);
    }));

    on!(on_pick_what, |ui, what| change_plan(&ui, |plan, _| {
        plan.what = match what {
            1 => What::Each,
            2 => What::Whole,
            _ => What::Joined,
        };
    }));
    on!(on_pick_per_part, |ui, on| change_plan(&ui, |plan, _| {
        plan.per_part = on;
    }));
    /// Changes the choices of the selected part or of all files.
    fn choose(ui: &App, change: impl FnOnce(&mut Choices)) {
        change_plan(ui, |plan, parts| plan.change(parts, change));
    }
    on!(on_pick_format, |ui, format| choose(&ui, |choices| {
        choices.mkv = format == 1;
    }));
    on!(on_pick_limit, |ui, limit| choose(&ui, |choices| {
        choices.pick_limit(limit as usize);
    }));
    on!(on_type_limit, |ui, text| choose(&ui, |choices| {
        choices.limit = text.into();
    }));
    on!(on_pick_picture, |ui, size| choose(&ui, |choices| {
        choices.picture = size as usize;
    }));
    on!(on_pick_separate, |ui, on| choose(&ui, |choices| {
        choices.separate = on;
    }));
    on!(on_pick_keep_format, |ui, on| choose(&ui, |choices| {
        choices.keep_format = on;
    }));
    on!(on_use_for_all, |ui| change_plan(&ui, |plan, parts| {
        let choices = plan.choices(parts, parts.selected).clone();
        for part in parts.iter_mut() {
            part.choices = Some(choices.clone());
        }
    }));
    on!(on_type_name, |ui, text| change_plan(&ui, |plan, _| {
        plan.name = Some(text.into());
    }));
    on!(on_type_part_name, |ui, index, text| {
        change_plan(&ui, |_, parts| {
            if let Some(part) = parts.iter_mut().nth(index as usize) {
                part.name = Some(text.into());
            }
        });
    });
    on!(on_panel_shown, |ui| show_expected(&ui));
    on!(on_export, |ui| export(&ui));
    view.on_cancel(cancel);
    on!(on_again, |ui| {
        // The name is taken now.
        change_plan(&ui, |plan, parts| {
            plan.name = None;
            parts.iter_mut().for_each(|part| part.name = None);
        });
    });
    on!(on_reveal_saved, |ui| {
        let saved = EXPORT.with_borrow(|export| export.saved.first().cloned());
        shell(&ui.as_weak(), saved, library::reveal);
    });
    on!(on_share_saved, |ui| {
        let saved = EXPORT.with_borrow(|export| export.saved.clone());
        share_page::ask(&ui, saved);
    });
    on!(on_copy_saved, |ui| {
        let saved = EXPORT.with_borrow(|export| export.saved.clone());
        share_page::copy(&ui, saved);
    });
    on!(on_drag_saved, |ui| {
        let saved = EXPORT.with_borrow(|export| export.saved.clone());
        share_page::drag(&ui, saved);
    });
    view.on_clock(|seconds| {
        // Whole seconds that have passed, like the players people know.
        library::duration_label(Duration::from_secs(seconds.max(0.0) as u64)).into()
    });

    ui.window().on_close_requested(move || {
        let saving = SAVING.with_borrow(|saving| {
            let running = saving.as_ref();
            running.is_some_and(|cancelled| !cancelled.load(Ordering::Relaxed))
        });
        let running = match (saving, share_page::sending()) {
            (true, _) => "saved",
            (_, true) => "sent",
            _ => return slint::CloseRequestResponse::HideWindow,
        };
        if let Some(ui) = weak.upgrade() {
            let text =
                format!("A file is still being {running}. Cancel it or wait to close Latch.");
            ui.set_notice(text.into());
            return slint::CloseRequestResponse::KeepWindowShown;
        }
        slint::CloseRequestResponse::HideWindow
    });
}

/// Does something with the recording itself.
fn act(ui: &App, action: &str) {
    let weak: Weak<App> = ui.as_weak();
    let path = PLAYING.with_borrow(|playing| playing.path.clone());
    match action {
        "open" => {
            PLAYING.with_borrow(|playing| playing.send(player::Command::Pause));
            shell(&weak, Some(path), library::open);
        }
        "reveal" => shell(&weak, Some(path), library::reveal),
        _ => {
            gallery::act_on(ui, &path, action);
            let favourite = gallery::is_favourite(&path);
            ui.global::<Editor>().set_favourite(favourite);
        }
    }
}
