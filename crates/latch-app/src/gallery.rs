//! The library page: shows a folder in one of the views, and loads pictures and lengths of the files
//! in view on one background thread.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, SystemTime};

use latch_shared::{latch_name, project_file, set_favourite};
use slint::{ComponentHandle, Image, Model, ModelRc, Rgb8Pixel, SharedPixelBuffer, VecModel, Weak};

use crate::details;
use crate::folders::{
    FOLDERS, Filter, Folder, Grid, Row, Shown, Sort, Step, VIEWS, View, arrange, count_label,
    counted, day_label, exact, found, games, length_label, origin, recording_of, rows, step, top,
    when,
};
use crate::library::{self, Kind, Recording, local_stamp, size_label};
use crate::memory::Memory;
use crate::preview::Preview;
use crate::programs::program_file;
use crate::projects::{self, Listed};
use crate::selection::Selection;
use crate::trim::clip_source;
use crate::{
    App, DetailRow, Editor, FileRow, FolderEntry, InfoRow, Library, LibraryRow, Opening, Theme,
    app_window, editor, refill, settings, share_page, shell,
};

/// A changed file gets a new picture and length.
type Key = (PathBuf, SystemTime);
type Size = (u32, u32);
type Picture = SharedPixelBuffer<Rgb8Pixel>;

/// Width of the previews in the list, and of the pictures of the games in the sidebar.
const LIST_PICTURE: f32 = 112.0;
const GAME_PICTURE: f32 = 17.0;
/// The pointer must rest this long on a file before its preview plays.
const HOVER_DELAY: Duration = Duration::from_millis(350);

/// UI-thread state behind the library page.
#[derive(Default)]
struct Shelf {
    root: PathBuf,
    all: Vec<Recording>,
    /// Why there are none.
    problem: Option<library::Problem>,
    projects: Vec<Listed>,
    games: Vec<String>,
    folder: Folder,
    filter: Filter,
    /// Only files of this game, in a folder with several.
    game: Option<String>,
    search: String,
    sort: Sort,
    ascending: bool,
    memory: Memory,
    selection: Selection,
    /// "2 h ago" instead of the date.
    relative: bool,
    previews: bool,
    /// The files shown, in order.
    shown: Vec<Key>,
    places: HashMap<Key, usize>,
    rows: Vec<Row>,
    /// The games on the page with all games, in order.
    shown_games: Vec<String>,
    /// The files whose menu was opened, and the game.
    menu: Vec<PathBuf>,
    menu_game: Option<String>,
    pending_delete: Vec<PathBuf>,
    pending_export: Vec<PathBuf>,
    /// The file that gets another name, or the recording of the project that does.
    renaming: Option<PathBuf>,
    renaming_project: bool,
    /// The file that was clicked or reached with an arrow key last.
    here: Option<PathBuf>,
    /// The file under the pointer, and its preview.
    hovered: Option<Key>,
    preview: Option<Preview>,
    hover_delay: slint::Timer,
    summoning: slint::Timer,
    /// Programs whose file was looked for.
    looked_for: HashSet<String>,
    /// Number of the latest scan.
    scan: u64,
    /// Bytes; 0 for no limit.
    storage_limit: u64,
    /// Free space and size of the drive.
    drive: Option<(u64, u64)>,
    /// Space for the files in logical pixels.
    area: (f32, f32),
    /// The part of its width that the main sidebar takes when it is opened.
    spare: f32,
    /// Physical pixels in a logical one, for which the previews were made.
    scale: f32,
    resizing: slint::Timer,
    looking_again: slint::Timer,
    grid: Grid,
    lengths: HashMap<Key, Option<Duration>>,
    pictures: Pictures,
    /// The picture of each game in the sidebar and what it was made from.
    game_pictures: HashMap<String, (GameSource, Image)>,
    loader: Option<Arc<Loader>>,
}

/// What a game's picture can be made from: its program, the picture the user picked, its newest file.
#[derive(Clone, PartialEq)]
struct GameSource {
    program: Option<PathBuf>,
    picked: Option<PathBuf>,
    newest: Key,
}

/// Asked for in a view without pictures, for the length.
const NO_PICTURE: Size = (1, 1);

/// The pictures of the files that were in view last.
#[derive(Default)]
struct Pictures {
    /// The one that came into view last is at the end.
    recent: VecDeque<Key>,
    /// Without a picture while it is being loaded or not wanted; an empty one if there is none.
    have: HashMap<Key, (Size, Option<Image>)>,
}

impl Pictures {
    /// Notes that a file is in view. Answers with the files whose pictures are let go: everything in
    /// view came there within the last two screens, so `keep` must be more than that.
    fn seen(&mut self, key: &Key, keep: usize) -> Vec<Key> {
        if let Some(at) = self.recent.iter().rposition(|other| other == key) {
            self.recent.remove(at);
        }
        self.recent.push_back(key.clone());
        let extra = self.recent.len().saturating_sub(keep.max(1));
        let gone: Vec<Key> = self.recent.drain(..extra).collect();
        for key in &gone {
            self.have.remove(key);
        }
        gone
    }

    fn of(&self, key: &Key) -> Option<&Image> {
        self.have.get(key)?.1.as_ref()
    }

    /// Windows has no picture of it, noted as an empty one.
    fn failed(&self, key: &Key) -> bool {
        self.of(key).is_some_and(|image| image.size().width == 0)
    }
}

#[derive(PartialEq)]
enum Job {
    /// Length and picture of a file in view.
    File(Key, Size),
    /// The picture of a game in the sidebar.
    Game(String, GameSource, u32),
    /// The lengths of all files, to sort by them: those to read and those known. Shown together at
    /// the end, but read a few at a time, so that the files in view come first.
    Lengths(Vec<Key>, Vec<(Key, Option<Duration>)>),
}

/// The newest wish is met first, as the user looks at it.
#[derive(Default)]
struct Loader {
    jobs: Mutex<Vec<Job>>,
    wake: Condvar,
}

impl Loader {
    fn start(weak: Weak<App>) -> Arc<Self> {
        let loader = Arc::new(Self::default());
        let shared = loader.clone();
        std::thread::spawn(move || {
            loop {
                let job = {
                    let jobs = shared.jobs.lock().unwrap();
                    let mut jobs = shared
                        .wake
                        .wait_while(jobs, |jobs| jobs.is_empty())
                        .unwrap();
                    jobs.pop()
                };
                let Some(job) = job else { continue };
                if !shared.load(&weak, job) {
                    return;
                }
            }
        });
        loader
    }

    fn add(&self, job: Job) {
        self.jobs.lock().unwrap().push(job);
        self.wake.notify_one();
    }

    /// False when the window is gone.
    fn load(&self, weak: &Weak<App>, job: Job) -> bool {
        let shown = match job {
            Job::File(key, size) => {
                let length = library::duration(&key.0);
                let picture = library::picture(&key.0, size.0, size.1);
                weak.upgrade_in_event_loop(move |ui| show_details(&ui, key, size, length, picture))
            }
            Job::Game(game, source, side) => {
                let icon = source.program.as_deref();
                let icon = icon.and_then(|program| library::program_icon(program, side));
                let picture = |path: &PathBuf| library::picture(path, side * 16 / 9, side);
                let picture = match &icon {
                    Some(_) => None,
                    None => source
                        .picked
                        .as_ref()
                        .and_then(picture)
                        .or_else(|| picture(&source.newest.0)),
                };
                weak.upgrade_in_event_loop(move |ui| {
                    let image = icon.map(Image::from_rgba8);
                    let Some(image) = image.or_else(|| picture.map(Image::from_rgb8)) else {
                        return;
                    };
                    SHELF.with_borrow_mut(|shelf| {
                        if let Some(entry) = shelf.game_pictures.get_mut(&game)
                            && entry.0 == source
                        {
                            entry.1 = image;
                        }
                    });
                    show_folders(&ui);
                })
            }
            Job::Lengths(mut left, mut lengths) => {
                let few = left.split_off(left.len().saturating_sub(16));
                lengths.extend(few.into_iter().map(|key| {
                    let length = library::duration(&key.0);
                    (key, length)
                }));
                if !left.is_empty() {
                    let mut jobs = self.jobs.lock().unwrap();
                    jobs.insert(0, Job::Lengths(left, lengths));
                    return true;
                }
                weak.upgrade_in_event_loop(move |ui| {
                    SHELF.with_borrow_mut(|shelf| {
                        shelf.lengths.extend(lengths);
                    });
                    show(&ui);
                })
            }
        };
        shown.is_ok()
    }

    fn forget(&self, keys: &[Key]) {
        let mut jobs = self.jobs.lock().unwrap();
        jobs.retain(|job| !matches!(job, Job::File(key, _) if keys.contains(key)));
    }
}

thread_local! {
    static SHELF: RefCell<Shelf> = RefCell::default();
    /// The files that came into view and were not handled yet, in that order.
    static NEEDED: RefCell<Vec<usize>> = RefCell::default();
}

fn key(file: &Recording) -> Key {
    (file.path.clone(), file.modified)
}

impl Shelf {
    fn view(&self) -> View {
        // Days only make sense in the order of time.
        match self.memory.view {
            View::Date if self.sort != Sort::Date || !self.folder.lists_files() => View::Large,
            view => view,
        }
    }

    /// As in `Library.folder`.
    fn place(&self) -> i32 {
        let place = match &self.folder {
            Folder::Games => return -1,
            Folder::Game(game) => {
                let game = self.games.iter().position(|other| other == game);
                FOLDERS.len() + game.unwrap_or(0)
            }
            folder => FOLDERS
                .iter()
                .position(|other| other == folder)
                .unwrap_or(0),
        };
        place as i32
    }

    /// The picture the user picked for a game, unless it is gone.
    fn picked(&self, game: &str) -> Option<PathBuf> {
        let picture = self.memory.pictures.get(game)?;
        picture.exists().then(|| picture.clone())
    }

    fn shown_paths(&self) -> Vec<&Path> {
        self.shown.iter().map(|key| &*key.0).collect()
    }

    /// The selected files that are shown, in order.
    fn selected(&self) -> Vec<PathBuf> {
        let shown = self.shown.iter().map(|key| &key.0);
        shown
            .filter(|path| self.selection.has(path))
            .cloned()
            .collect()
    }

    /// The files an action is for: `index` as in `Library.act`. One of several selected files stands for all.
    fn targets(&self, index: i32) -> Vec<PathBuf> {
        match index {
            -2 => self.selected(),
            -1 => self.menu.clone(),
            _ => {
                let Some(path) = self.shown.get(index as usize).map(|key| key.0.clone()) else {
                    return Vec::new();
                };
                let selected = self.selected();
                match selected.len() > 1 && selected.contains(&path) {
                    true => selected,
                    false => vec![path],
                }
            }
        }
    }

    fn stop_preview(&mut self) {
        self.hover_delay.stop();
        (self.hovered, self.preview) = (None, None);
    }

    fn file(&self, path: &Path) -> Option<&Recording> {
        self.all.iter().find(|file| file.path == path)
    }

    fn loader(&mut self, weak: &Weak<App>) -> Arc<Loader> {
        let start = || Loader::start(weak.clone());
        self.loader.get_or_insert_with(start).clone()
    }

    /// The size of the pictures in the present view, `None` if it has none.
    fn picture_size(&self) -> Option<Size> {
        (self.memory.view != View::Details && self.grid.columns > 0).then_some(self.grid.picture)
    }

    /// More than three screens full of previews (`Pictures::seen`).
    fn keep(&self, scale: f32) -> usize {
        // Several in a row have at least two lines of text below.
        let text = if self.grid.columns > 1 { 36.0 } else { 0.0 };
        let row = (self.grid.picture.1 as f32 / scale + text).max(20.0);
        let rows = (self.area.1 / row).ceil() as usize + 2;
        4 * rows * self.grid.columns.max(1)
    }
}

/// Shows the folders of the sidebar with their numbers of files.
fn show_folders(ui: &App) {
    SHELF.with_borrow_mut(|shelf| {
        let scale = ui.window().scale_factor();
        let mut games: Vec<String> = shelf.all.iter().map(|file| file.game.clone()).collect();
        games.sort_by_key(|name| (name.to_lowercase(), name.clone()));
        games.dedup();
        shelf.games = games;
        if matches!(&shelf.folder, Folder::Game(game) if !shelf.games.contains(game)) {
            (shelf.folder, shelf.filter) = Default::default();
        }
        if shelf
            .game
            .as_ref()
            .is_some_and(|game| !shelf.games.contains(game))
        {
            shelf.game = None;
        }
        let side = (GAME_PICTURE * scale).round() as u32;
        for game in shelf.games.clone() {
            let files = shelf.all.iter();
            let files = files.filter(|file| file.game == game && !file.busy);
            let Some(newest) = files.max_by(|a, b| a.created.cmp(&b.created)).map(key) else {
                continue;
            };
            let source = GameSource {
                program: shelf.memory.programs.get(&game).cloned(),
                picked: shelf.picked(&game),
                newest,
            };
            let known = shelf.game_pictures.get(&game);
            if known.is_none_or(|(of, _)| *of != source) {
                // The old picture stays until the new one is there.
                let old = shelf.game_pictures.remove(&game).map(|entry| entry.1);
                let entry = (source.clone(), old.unwrap_or_default());
                shelf.game_pictures.insert(game.clone(), entry);
                let loader = shelf.loader(&ui.as_weak());
                loader.add(Job::Game(game, source, side));
            }
        }
        let entry = |folder: &Folder| {
            let files = || shelf.all.iter().filter(|file| folder.has(file));
            FolderEntry {
                name: folder.title().into(),
                count: match folder {
                    Folder::Projects => shelf.projects.len(),
                    _ => files().count(),
                }
                .to_string()
                .into(),
                fresh: files().any(|file| shelf.memory.is_new(file)),
                picture: match folder {
                    Folder::Game(game) => {
                        shelf.game_pictures.get(game).map(|entry| entry.1.clone())
                    }
                    _ => None,
                }
                .unwrap_or_default(),
            }
        };
        let view = ui.global::<Library>();
        view.set_folders(refill(
            view.get_folders(),
            FOLDERS.iter().map(entry).collect(),
        ));
        let games = shelf
            .games
            .iter()
            .map(|game| entry(&Folder::Game(game.clone())));
        view.set_games(refill(view.get_games(), games.collect()));
        view.set_folder(shelf.place());
        view.set_games_open(!shelf.memory.games_closed);
    });
}

fn show_storage(ui: &App) {
    SHELF.with_borrow(|shelf| {
        let used: u64 = shelf.all.iter().map(|file| file.bytes).sum();
        ui.set_storage_used(size_label(used).into());
        let limited = shelf.all.iter().filter(|file| file.limited);
        let limited: u64 = limited.map(|file| file.bytes).sum();
        settings::show_usage(ui, shelf.all.len(), used, limited);
        let share = |part: u64, whole: u64| part as f32 / whole.max(1) as f32;
        ui.set_storage_nearly_full(false);
        ui.set_storage_other(0.0);
        if shelf.problem.is_some() {
            ui.set_storage_used("".into());
            ui.set_storage_left("Folder not available".into());
            ui.set_storage_share(0.0);
        } else if shelf.storage_limit > 0 {
            let left = shelf.storage_limit.saturating_sub(limited);
            let limit = shelf.storage_limit >> 30;
            ui.set_storage_left(format!("{} left of {limit} GB", space_label(left)).into());
            let share = share(limited, shelf.storage_limit);
            ui.set_storage_share(share);
            ui.set_storage_nearly_full(share > 0.9);
        } else if let Some((free, size)) = shelf.drive {
            let text = format!("{} free of {}", space_label(free), space_label(size));
            ui.set_storage_left(text.into());
            ui.set_storage_share(share(used, size));
            ui.set_storage_other(share(size.saturating_sub(free).saturating_sub(used), size));
        } else {
            ui.set_storage_left("".into());
            ui.set_storage_share(0.0);
        }
    });
}

/// Shorter than `size_label`: the card in the sidebar is narrow.
fn space_label(bytes: u64) -> String {
    let gb = bytes as f64 / f64::from(1 << 30);
    if gb >= 1000.0 {
        format!("{:.1} TB", gb / 1024.0)
    } else if gb >= 10.0 {
        format!("{gb:.0} GB")
    } else {
        size_label(bytes)
    }
}

/// Shows the present folder after anything about it has changed.
pub fn show(ui: &App) {
    show_folders(ui);
    show_storage(ui);
    let view = ui.global::<Library>();
    SHELF.with_borrow_mut(|shelf| {
        let today = local_stamp(None);
        let place = shelf.view();
        measure(ui, shelf);
        if shelf.folder == Folder::Games {
            return show_games(ui, shelf, place, &today);
        }
        if shelf.folder == Folder::Projects {
            return show_projects(ui, shelf, place, &today);
        }

        let mut files: Vec<&Recording> = shelf
            .all
            .iter()
            .filter(|file| shelf.folder.has(file) && shelf.filter.has(file))
            .filter(|file| shelf.game.as_ref().is_none_or(|game| file.game == *game))
            .filter(|file| found(file, &shelf.search))
            .collect();
        let length = |file: &Recording| shelf.lengths.get(&key(file)).copied().flatten();
        arrange(&mut files, shelf.sort, !shelf.ascending, length);
        let under_day = place == View::Date;
        let shown = Shown {
            folder: &shelf.folder,
            filter: shelf.filter,
            view: place,
            under_day,
            today: &today,
            relative: shelf.relative,
        };
        let paths: Vec<&Path> = files.iter().map(|file| &*file.path).collect();
        let here: HashSet<&Path> = shelf.all.iter().map(|file| &*file.path).collect();
        shelf.selection.keep(&paths, |path| here.contains(path));
        let edits = shelf.folder == Folder::Edits;
        let items = files.iter().map(|file| {
            let from = match edits {
                true => origin(file, &shelf.all, &today),
                false => String::new(),
            };
            let [info, second, third] = shown.text(file, &from);
            FileRow {
                name: file.name.as_str().into(),
                info: info.into(),
                second: second.into(),
                third: third.into(),
                game: file.game.as_str().into(),
                kind: match file.busy {
                    true => "In use".into(),
                    false => file.kind.label().into(),
                },
                from: capital(from.trim_start_matches("From ")).into(),
                size: size_label(file.bytes).into(),
                created: match place {
                    View::Details => exact(&file.created),
                    _ => shown.time(&file.created),
                }
                .into(),
                length: length_label(length(file)).into(),
                picture: shelf.pictures.of(&key(file)).cloned().unwrap_or_default(),
                fresh: shelf.memory.is_new(file),
                favourite: file.favourite,
                busy: file.busy,
                screenshot: file.kind == Kind::Screenshot,
                selected: shelf.selection.has(&file.path),
                origin: recording_of(file, &shelf.all).is_some(),
                blank: file.busy || shelf.pictures.failed(&key(file)),
                ..Default::default()
            }
        });
        view.set_files(refill(view.get_files(), items.collect()));
        let columns = match place {
            View::List | View::Details => 1,
            _ => shelf.grid.columns,
        };
        let lines = rows(&files, columns, under_day);
        show_rows(&view, &lines, &today);

        let bytes = files.iter().map(|file| file.bytes).sum();
        let summary = format!("{} · {}", count_label(files.len()), size_label(bytes));
        view.set_summary(summary.into());
        let nothing = format!("No match for \"{}\"", shelf.search.trim());
        let (title, text) = match shelf.filter {
            _ if !shelf.search.trim().is_empty() => (&*nothing, ""),
            Filter::All if shelf.game.is_none() => shelf.folder.empty(),
            _ => ("Nothing matches this filter", ""),
        };
        show_empty(&view, shelf, title, text);
        let several = !matches!(shelf.folder, Folder::Game(_));
        view.set_query_hint(
            match several && shelf.game.is_none() {
                true => "Search by name or game",
                false => "Search by name",
            }
            .into(),
        );
        let mut labels = Vec::new();
        if several {
            labels.push("All games".into());
            labels.extend(shelf.games.iter().map(|game| game.as_str().into()));
        }
        view.set_game_filters(refill(view.get_game_filters(), labels));
        let game = shelf.game.as_ref();
        let game = game.and_then(|game| shelf.games.iter().position(|other| other == game));
        view.set_game_filter(game.map_or(0, |game| game as i32 + 1));
        let filters = shelf.folder.filters();
        let labels = filters.iter().map(|filter| filter.label().into());
        view.set_filters(refill(view.get_filters(), labels.collect()));
        let filter = filters.iter().position(|filter| *filter == shelf.filter);
        view.set_filter(filter.unwrap_or(0) as i32);
        view.set_lines(shown.lines() as i32);
        view.set_with_game(shown.names_game());
        view.set_with_kind(shown.names_type());
        view.set_with_from(edits);
        view.set_with_length(shelf.folder != Folder::Screenshots);
        let keys: Vec<Key> = files.iter().map(|file| key(file)).collect();
        shelf.places = keys
            .iter()
            .cloned()
            .enumerate()
            .map(|(at, key)| (key, at))
            .collect();
        shelf.shown = keys;
        shelf.rows = lines;
        shelf.shown_games.clear();
        show_order(&view, shelf, place);
        show_selection(&view, shelf);
        read_lengths(ui, shelf);
    });
    place_preview(ui);
    view.set_version(view.get_version() + 1);
    view.set_loaded(true);
}

/// What stands in the place of the files when there are none.
fn show_empty(view: &Library, shelf: &Shelf, title: &str, text: &str) {
    let (title, text) = match &shelf.problem {
        Some((title, text)) => (*title, &**text),
        None => (title, text),
    };
    view.set_unreadable(shelf.problem.is_some());
    view.set_empty_title(title.into());
    view.set_empty_text(text.into());
}

/// The title and the rows of the page.
fn show_rows(view: &Library, rows: &[Row], today: &str) {
    let mut lines: Vec<LibraryRow> = rows
        .iter()
        .map(|row| match row {
            Row::Day(day, count) => LibraryRow {
                heading: day_label(day, today).into(),
                count: count_label(*count).into(),
                ..Default::default()
            },
            Row::Files(first, files) => LibraryRow {
                first: *first as i32,
                files: *files as i32,
                ..Default::default()
            },
        })
        .collect();
    if !lines.is_empty() {
        lines.push(LibraryRow::default());
    }
    view.set_rows(refill(view.get_rows(), lines));
}

/// Title, view and order, which every page has.
fn show_order(view: &Library, shelf: &Shelf, place: View) {
    view.set_title(shelf.folder.title().into());
    view.set_view(VIEWS.iter().position(|v| *v == place).unwrap_or(0) as i32);
    let sorts = Sort::choices(&shelf.folder, shelf.sort);
    let sort = sorts.iter().position(|sort| *sort == shelf.sort);
    let labels = sorts.iter().map(|sort| sort.label().into()).collect();
    view.set_sorts(refill(view.get_sorts(), labels));
    view.set_sort(sort.unwrap_or(0) as i32);
    view.set_descending(!shelf.ascending);
    view.set_direction(shelf.sort.direction(!shelf.ascending).into());
}

/// The page with all games.
fn show_games(ui: &App, shelf: &mut Shelf, place: View, today: &str) {
    let view = ui.global::<Library>();
    let length = |file: &Recording| shelf.lengths.get(&key(file)).copied().flatten();
    let games = games(
        &shelf.all,
        &shelf.search,
        shelf.sort,
        !shelf.ascending,
        length,
    );
    // A picture the user picked takes the place of the newest file's.
    let source = |game: &crate::folders::Game| match shelf.picked(game.name) {
        Some(picked) => (picked, SystemTime::UNIX_EPOCH),
        None => key(game.newest),
    };
    let keys: Vec<Key> = games.iter().map(source).collect();
    let items = games.iter().zip(&keys).map(|(game, key)| FileRow {
        name: game.name.into(),
        info: format!("{} · {}", count_label(game.files), size_label(game.bytes)).into(),
        files: game.files.to_string().into(),
        size: size_label(game.bytes).into(),
        created: match place {
            View::Details => exact(&game.newest.created),
            _ => String::new(),
        }
        .into(),
        picture: shelf.pictures.of(key).cloned().unwrap_or_default(),
        picked: shelf.memory.pictures.contains_key(game.name),
        blank: shelf.pictures.failed(key),
        ..Default::default()
    });
    view.set_files(refill(view.get_files(), items.collect()));
    let columns = match place {
        View::List | View::Details => 1,
        _ => shelf.grid.columns,
    };
    let lines = plain_rows(games.len(), columns);
    show_rows(&view, &lines, today);
    let files = games.iter().map(|game| game.files).sum();
    let bytes = games.iter().map(|game| game.bytes).sum();
    let count = counted(games.len(), "game");
    let summary = format!("{count} · {} · {}", count_label(files), size_label(bytes));
    view.set_summary(summary.into());
    let (title, text) = match shelf.search.trim() {
        "" => {
            let (title, text) = shelf.folder.empty();
            (title.to_owned(), text)
        }
        search => (format!("No game matches \"{search}\""), ""),
    };
    show_empty(&view, shelf, &title, text);
    view.set_query_hint("Search games".into());
    view.set_lines(1);
    show_no_filters(&view);
    let names = games.iter().map(|game| game.name.to_owned()).collect();
    drop(games);
    shelf.places = keys.iter().cloned().zip(0..).collect();
    (shelf.shown, shelf.shown_games, shelf.rows) = (keys, names, lines);
    show_order(&view, shelf, place);
    show_selection(&view, shelf);
    read_lengths(ui, shelf);
}

/// Without headings.
fn plain_rows(count: usize, columns: usize) -> Vec<Row> {
    let columns = columns.max(1);
    let firsts = (0..count).step_by(columns);
    firsts
        .map(|first| Row::Files(first, columns.min(count - first)))
        .collect()
}

/// Games and projects have neither the filters nor all the columns of files.
fn show_no_filters(view: &Library) {
    view.set_filters(refill(view.get_filters(), Vec::new()));
    view.set_filter(0);
    view.set_game_filters(refill(view.get_game_filters(), Vec::new()));
    view.set_game_filter(0);
    view.set_with_game(false);
    view.set_with_kind(false);
    view.set_with_from(false);
    view.set_with_length(false);
}

/// The page with the unfinished edits. Each is shown with its recording's picture and length.
fn show_projects(ui: &App, shelf: &mut Shelf, place: View, today: &str) {
    let view = ui.global::<Library>();
    let projects = projects::arrange(&shelf.projects, &shelf.search, shelf.sort, !shelf.ascending);
    let recordings: Vec<Option<&Recording>> = projects
        .iter()
        .map(|project| shelf.file(&project.recording))
        .collect();
    let picture = |(project, file): (&&Listed, &Option<&Recording>)| match file {
        Some(file) => key(file),
        None => (project.recording.clone(), SystemTime::UNIX_EPOCH),
    };
    let keys: Vec<Key> = projects.iter().zip(&recordings).map(picture).collect();
    let items = projects.iter().zip(&recordings).zip(&keys);
    let items = items.map(|((project, file), key)| {
        let state = project.state(file.is_none(), today, shelf.relative);
        let (info, second) = match place {
            View::List => (format!("{} · {state}", project.source()), String::new()),
            _ => (project.source(), state),
        };
        FileRow {
            name: project.name.as_str().into(),
            info: info.into(),
            second: second.into(),
            from: match file {
                Some(_) => project.source(),
                None => "Recording missing".into(),
            }
            .into(),
            files: project.parts_label().into(),
            created: match place {
                View::Details => exact(&project.changed),
                _ => String::new(),
            }
            .into(),
            length: length_label(shelf.lengths.get(key).copied().flatten()).into(),
            picture: shelf.pictures.of(key).cloned().unwrap_or_default(),
            blank: file.is_none() || shelf.pictures.failed(key),
            ..Default::default()
        }
    });
    view.set_files(refill(view.get_files(), items.collect()));
    let columns = match place {
        View::List | View::Details => 1,
        _ => shelf.grid.columns,
    };
    let lines = plain_rows(projects.len(), columns);
    show_rows(&view, &lines, today);
    let bytes = recordings.iter().flatten().map(|file| file.bytes).sum();
    let count = counted(projects.len(), "project");
    view.set_summary(format!("{count} · {}", size_label(bytes)).into());
    let (title, text) = match shelf.search.trim() {
        "" => {
            let (title, text) = shelf.folder.empty();
            (title.to_owned(), text)
        }
        search => (format!("No project matches \"{search}\""), ""),
    };
    show_empty(&view, shelf, &title, text);
    view.set_query_hint("Search projects".into());
    view.set_lines(2);
    show_no_filters(&view);
    shelf.places = keys.iter().cloned().zip(0..).collect();
    (shelf.shown, shelf.rows) = (keys, lines);
    shelf.shown_games.clear();
    show_order(&view, shelf, place);
    show_selection(&view, shelf);
}

/// The ticks and marks, and the bar with what can be done with the files.
fn show_selection(view: &Library, shelf: &Shelf) {
    let files = view.get_files();
    for (index, key) in shelf.shown.iter().enumerate() {
        let selected = shelf.selection.has(&key.0);
        if let Some(mut row) = files.row_data(index)
            && row.selected != selected
        {
            row.selected = selected;
            files.set_row_data(index, row);
        }
    }
    let selected = shelf.selected();
    let ticking = shelf.selection.ticking;
    let chosen = || selected.iter().filter_map(|path| shelf.file(path));
    let bytes = chosen().map(|file| file.bytes).sum();
    let videos = chosen().filter(|file| exportable(file)).count();
    view.set_ticking(ticking);
    view.set_selecting(ticking || !selected.is_empty());
    view.set_bar(ticking || selected.len() > 1);
    let text = format!("{} selected · {}", selected.len(), size_label(bytes));
    view.set_selected_text(text.into());
    view.set_selected_count(selected.len() as i32);
    view.set_selected_videos(videos as i32);
}

fn exportable(file: &Recording) -> bool {
    file.kind != Kind::Screenshot && !file.busy
}

/// All lengths are only needed to sort by them.
fn read_lengths(ui: &App, shelf: &mut Shelf) {
    if shelf.sort == Sort::Length {
        let unknown = shelf.all.iter().filter(|file| !file.busy).map(key);
        let unknown: Vec<Key> = unknown
            .filter(|key| !shelf.lengths.contains_key(key))
            .collect();
        if !unknown.is_empty() {
            // Only once, even if there is none.
            shelf
                .lengths
                .extend(unknown.iter().map(|key| (key.clone(), None)));
            shelf
                .loader(&ui.as_weak())
                .add(Job::Lengths(unknown, Vec::new()));
        }
    }
}

/// Fits the previews into the space there is.
fn measure(ui: &App, shelf: &mut Shelf) {
    let scale = ui.window().scale_factor();
    let theme = ui.global::<Theme>();
    let (tile, gap, width) = (
        theme.get_tile(),
        theme.get_gap(),
        shelf.area.0 - shelf.spare,
    );
    // A narrow window gets smaller previews instead of a single column.
    let narrow = width <= 600.0;
    let smallest = match shelf.view() {
        View::Small if narrow => 150.0,
        View::Small => (tile * 0.64).max(165.0),
        _ if narrow => (tile * 0.82).min((width - gap) / 2.0),
        _ => tile,
    };
    shelf.grid = Grid::new(width, smallest, gap, scale).widened(shelf.area.0, scale);
    if shelf.memory.view == View::List {
        shelf.grid.picture = Grid::wide((LIST_PICTURE * scale).round() as u32);
        shelf.grid.columns = 1;
    }
    let grid = shelf.grid;
    let view = ui.global::<Library>();
    view.set_columns(grid.columns as i32);
    view.set_tile(grid.tile as f32 / scale);
    view.set_gap(grid.gap as f32 / scale);
    view.set_picture_width(grid.picture.0 as f32 / scale);
    view.set_picture_height(grid.picture.1 as f32 / scale);
}

#[cfg(test)]
pub fn folder() -> PathBuf {
    SHELF.with_borrow(|shelf| shelf.root.clone())
}

/// A file came into view.
fn need(ui: &App, index: usize) {
    SHELF.with_borrow_mut(|shelf| {
        let Some(key) = shelf.shown.get(index).cloned() else {
            return;
        };
        // A picked picture is no file of the library.
        if shelf.file(&key.0).is_some_and(|file| file.busy) {
            return;
        }
        // Without pictures only the length counts.
        let size = shelf.picture_size().unwrap_or(NO_PICTURE);
        let keep = shelf.keep(ui.window().scale_factor());
        let gone = shelf.pictures.seen(&key, keep);
        let rows = ui.global::<Library>().get_files();
        for key in &gone {
            if let Some(&at) = shelf.places.get(key)
                && let Some(mut row) = rows.row_data(at)
            {
                row.picture = Image::default();
                rows.set_row_data(at, row);
            }
        }
        let loader = shelf.loader(&ui.as_weak());
        if !gone.is_empty() {
            loader.forget(&gone);
            // In a fast scroll a row can stay in view while many others come and go. Once it is
            // quiet, the rows in view ask again; with nothing let go, that is the end of it.
            let weak = ui.as_weak();
            let delay = Duration::from_millis(200);
            shelf
                .looking_again
                .start(slint::TimerMode::SingleShot, delay, move || {
                    if let Some(ui) = weak.upgrade() {
                        let view = ui.global::<Library>();
                        view.set_version(view.get_version().wrapping_add(1));
                    }
                });
        }
        let known = shelf.pictures.have.get(&key);
        let enough = match shelf.picture_size() {
            Some(size) => known.is_some_and(|(of, _)| *of == size),
            None => known.is_some() || shelf.lengths.contains_key(&key),
        };
        if enough {
            return;
        }
        // The picture of another size stays until the new one is there.
        let old = shelf
            .pictures
            .have
            .remove(&key)
            .and_then(|(_, image)| image);
        shelf.pictures.have.insert(key.clone(), (size, old));
        loader.add(Job::File(key, size));
    });
}

fn show_details(
    ui: &App,
    key: Key,
    size: Size,
    length: Option<Duration>,
    picture: Option<Picture>,
) {
    SHELF.with_borrow_mut(|shelf| {
        shelf.lengths.insert(key.clone(), length);
        // It may have left the view or been asked for in another size since.
        let entry = shelf.pictures.have.get_mut(&key);
        let entry = entry.filter(|entry| entry.0 == size && size != NO_PICTURE);
        let image = entry.map(|entry| {
            let image = picture.map(Image::from_rgb8).unwrap_or_default();
            entry.1.insert(image).clone()
        });
        let rows = ui.global::<Library>().get_files();
        let is_file = shelf.folder != Folder::Games;
        // Two games can have the same picture.
        let shown = shelf.shown.iter().enumerate();
        for (at, _) in shown.filter(|(_, other)| other.1 == key.1 && other.0 == key.0) {
            let Some(mut row) = rows.row_data(at) else {
                continue;
            };
            if is_file {
                row.length = length_label(length).into();
            }
            if let Some(image) = &image {
                row.picture = image.clone();
                row.blank = image.size().width == 0;
            }
            rows.set_row_data(at, row);
        }
    });
}

pub fn refresh(weak: &Weak<App>) {
    let weak = weak.clone();
    let scan = SHELF.with_borrow_mut(|shelf| {
        shelf.scan += 1;
        shelf.scan
    });
    std::thread::spawn(move || {
        let settings = library::settings();
        let root = settings.as_ref().ok().map(|settings| settings.root.clone());
        let settings = settings.map_err(|error| ("The settings cannot be read", error));
        let outcome = settings.and_then(|settings| {
            let all = library::read(&settings)?;
            let drive = library::drive(&settings.root);
            let projects = projects::scan(&settings.root);
            Ok((settings, all, projects, drive))
        });
        let _ = weak.upgrade_in_event_loop(move |ui| match outcome {
            // An earlier scan can take longer and would show an old state.
            _ if SHELF.with_borrow(|shelf| shelf.scan != scan) => {}
            Ok((stored, all, projects, drive)) => {
                ui.set_export_audio(settings::export_choice(stored.export_audio));
                SHELF.with_borrow_mut(|shelf| {
                    shelf.memory.tidy(&stored.root, &all);
                    let keys: HashSet<Key> = all.iter().map(key).collect();
                    shelf.lengths.retain(|key, _| keys.contains(key));
                    shelf.all = all;
                    shelf.problem = None;
                    shelf.projects = projects;
                    shelf.root = stored.root;
                    shelf.storage_limit = stored.storage_limit;
                    shelf.drive = drive;
                });
                show(&ui);
            }
            Err(problem) => {
                SHELF.with_borrow_mut(|shelf| {
                    shelf.problem = Some(problem);
                    // "Open folder" is about the folder that is named.
                    shelf.root = root.unwrap_or_default();
                    shelf.all.clear();
                    shelf.projects.clear();
                });
                show(&ui);
                ui.global::<Library>().set_loaded(true);
            }
        });
    });
}

/// For the player: the name the user gave the file, else the game, and what else is known.
pub fn heading(path: &Path) -> (String, String) {
    SHELF.with_borrow(|shelf| {
        let Some(file) = shelf.file(path) else {
            return Default::default();
        };
        let stem = clip_source(&file.name).unwrap_or(&file.name);
        let named = latch_name(&file.game, stem).is_none();
        let when = when(&file.created, &local_stamp(None));
        let rest = format!("{when} · {}", file.kind.label());
        match named {
            true => (file.name.clone(), format!("{} · {rest}", file.game)),
            false => (file.game.clone(), rest),
        }
    })
}

pub fn is_favourite(path: &Path) -> bool {
    SHELF.with_borrow(|shelf| shelf.file(path).is_some_and(|file| file.favourite))
}

pub fn panel_closed() -> bool {
    SHELF.with_borrow(|shelf| shelf.memory.panel_closed)
}

pub fn set_panel_closed(closed: bool) {
    SHELF.with_borrow_mut(|shelf| {
        shelf.memory.panel_closed = closed;
        shelf.memory.save();
    });
}

/// Does something with a file that the player shows.
pub fn act_on(ui: &App, path: &Path, action: &str) {
    let file = SHELF.with_borrow(|shelf| shelf.file(path).cloned());
    match (file, action) {
        (None, _) => ui.set_notice("The file is no longer in the library.".into()),
        (Some(file), "favourite") => favour(ui, &[file]),
        (Some(file), "delete") => ask_delete(ui, &[file]),
        (Some(file), "share" | "copy" | "drag") => share(ui, &[file], action),
        (Some(file), action) => act_on_file(ui, file, action),
    }
}

/// Shows the details of a file in the player, once they are read.
pub fn describe(ui: &App, path: &Path) {
    let Some(file) = SHELF.with_borrow(|shelf| shelf.file(path).cloned()) else {
        return;
    };
    let from = origin_of(&file);
    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let rows = details::describe(&file, &details::details(&file.path), from);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if !editor::shows(&ui, &file.path) {
                return;
            }
            let rows = rows.into_iter().map(|(name, value)| DetailRow {
                name: name.into(),
                value: value.into(),
            });
            let rows = ModelRc::new(VecModel::from_iter(rows));
            ui.global::<Editor>().set_details(rows);
        });
    });
}

/// Where an edit comes from, for its details.
fn origin_of(file: &Recording) -> Option<String> {
    let today = local_stamp(None);
    let from = SHELF.with_borrow(|shelf| origin(file, &shelf.all, &today));
    let from = from.strip_prefix("From ").unwrap_or(&from);
    (!from.is_empty()).then(|| capital(from))
}

/// Changes what is shown, from its beginning.
fn change(weak: &Weak<App>, change: impl FnOnce(&mut Shelf)) {
    let Some(ui) = weak.upgrade() else { return };
    SHELF.with_borrow_mut(change);
    let search = SHELF.with_borrow(|shelf| shelf.search.clone());
    let view = ui.global::<Library>();
    view.set_query(search.into());
    view.set_scroll(0.0);
    show(&ui);
}

fn set_sort(shelf: &mut Shelf, sort: Sort) {
    if shelf.sort == sort {
        shelf.ascending = !shelf.ascending;
    } else {
        (shelf.sort, shelf.ascending) = (sort, !sort.starts_descending());
    }
}

fn capital(text: &str) -> String {
    let mut letters = text.chars();
    let first = letters.next().map(|first| first.to_ascii_uppercase());
    first.into_iter().chain(letters).collect()
}

fn act(ui: &App, index: i32, action: &str) {
    SHELF.with_borrow_mut(|shelf| {
        let file = usize::try_from(index)
            .ok()
            .and_then(|at| shelf.shown.get(at));
        if let Some(path) = file.map(|key| key.0.clone()) {
            shelf.here = Some(path);
        }
    });
    if SHELF.with_borrow(|shelf| shelf.folder == Folder::Games) {
        return act_on_game(ui, action);
    }
    // Asked by the info of a recording that was opened from its project, too.
    let project = SHELF.with_borrow(|shelf| {
        let projects = shelf.folder == Folder::Projects && ui.get_page() == 0;
        projects.then(|| shelf.targets(index).into_iter().next())
    });
    if let Some(recording) = project {
        if let Some(recording) = recording {
            act_on_project(ui, recording, action);
        }
        return;
    }
    let files: Vec<Recording> = SHELF.with_borrow(|shelf| {
        let targets = shelf.targets(index);
        let files = targets.iter().filter_map(|path| shelf.file(path));
        files.cloned().collect()
    });
    match (action, &files[..]) {
        (_, []) => {}
        ("favourite", files) => favour(ui, files),
        ("delete", files) => ask_delete(ui, files),
        ("share" | "copy" | "drag", files) => share(ui, files, action),
        ("export", files) if files.len() > 1 || index == -2 => ask_export(ui, files),
        (action, [file, ..]) => act_on_file(ui, file.clone(), action),
    }
}

/// Opens the share dialog, or copies or drags the files at once.
fn share(ui: &App, files: &[Recording], action: &str) {
    let ready = files.iter().filter(|file| !file.busy);
    let ready: Vec<PathBuf> = ready.map(|file| file.path.clone()).collect();
    match action {
        _ if ready.is_empty() => {}
        "copy" => share_page::copy(ui, ready),
        "drag" => share_page::drag(ui, ready),
        _ => share_page::ask(ui, ready),
    }
}

fn act_on_game(ui: &App, action: &str) {
    let Some(game) = SHELF.with_borrow(|shelf| shelf.menu_game.clone()) else {
        return;
    };
    match action {
        "open" => open_game(ui, game),
        "settings" => settings::open_game(ui, &game),
        "newest" => {
            SHELF.with_borrow_mut(|shelf| {
                shelf.memory.pictures.remove(&game);
                shelf.memory.save();
            });
            show(ui);
        }
        "picture" => {
            let weak = ui.as_weak();
            let owner = app_window().map(|window| window.0 as isize);
            std::thread::spawn(move || {
                let picked = library::pick_picture(owner);
                let _ = weak.upgrade_in_event_loop(move |ui| match picked {
                    Ok(Some(picture)) => {
                        SHELF.with_borrow_mut(|shelf| {
                            shelf.memory.pictures.insert(game, picture);
                            shelf.memory.save();
                        });
                        show(&ui);
                    }
                    Ok(None) => {}
                    Err(error) => ui.set_notice(error.into()),
                });
            });
        }
        _ => {}
    }
}

fn act_on_project(ui: &App, recording: PathBuf, action: &str) {
    let found = SHELF.with_borrow(|shelf| {
        let mut projects = shelf.projects.iter();
        let project = projects.find(|project| project.recording == recording)?;
        Some((project.clone(), shelf.file(&recording).cloned()))
    });
    let Some((project, file)) = found else { return };
    match (action, file) {
        ("open" | "edit", Some(file)) if file.busy => {
            ui.set_notice("The recording is in use (still being written or playing).".into());
        }
        ("open" | "edit", Some(file)) => act_on_file(ui, file, "edit"),
        ("open" | "edit", None) => {
            let name = recording.file_name().unwrap_or_default().to_string_lossy();
            let folder = recording.parent().unwrap_or(Path::new("")).display();
            let text = format!(
                "The recording {name} is missing. Put it back into {folder} to go on with this project."
            );
            ui.set_notice(text.into());
        }
        ("rename", _) => {
            let view = ui.global::<Library>();
            view.set_rename_note(
                "Only the project gets this name. The recording keeps its own.".into(),
            );
            view.set_rename_old(project.name.as_str().into());
            view.set_problem("".into());
            view.set_dialog(2);
            SHELF.with_borrow_mut(|shelf| {
                (shelf.renaming, shelf.renaming_project) = (Some(recording), true);
            });
        }
        ("delete", file) => {
            ui.set_confirm_title("Delete the project?".into());
            let rest = match file {
                Some(_) => "The recording stays.",
                None => "Its recording is already missing.",
            };
            ui.set_confirm_name(format!("{}\n{rest}", project.name).into());
            ui.set_confirming(true);
            let file = project_file(&recording);
            SHELF.with_borrow_mut(|shelf| shelf.pending_delete = vec![file]);
        }
        _ => {}
    }
}

fn open_game(ui: &App, game: String) {
    change(&ui.as_weak(), |shelf| go_to(shelf, Folder::Game(game)));
}

/// Another folder starts without search, filter and selection.
fn go_to(shelf: &mut Shelf, folder: Folder) {
    match shelf.sort {
        // Screenshots have no length.
        Sort::Length if folder == Folder::Screenshots => {
            (shelf.sort, shelf.ascending) = Default::default();
        }
        Sort::Game | Sort::Type if folder == Folder::Games => {
            (shelf.sort, shelf.ascending) = (Sort::Name, true);
        }
        Sort::Size | Sort::Length | Sort::Game | Sort::Type if folder == Folder::Projects => {
            (shelf.sort, shelf.ascending) = Default::default();
        }
        _ => {}
    }
    shelf.folder = folder;
    (shelf.filter, shelf.game) = Default::default();
    shelf.search.clear();
    shelf.selection.clear();
    shelf.here = None;
}

/// Names one file or counts several.
fn name_of(files: &[Recording]) -> String {
    match files {
        [file] => {
            let name = file.path.file_name().unwrap_or_default();
            name.to_string_lossy().into_owned()
        }
        files => {
            let bytes = files.iter().map(|file| file.bytes).sum();
            format!("{}, {}", count_label(files.len()), size_label(bytes))
        }
    }
}

fn ask_delete(ui: &App, files: &[Recording]) {
    let files: Vec<Recording> = files.iter().filter(|file| !file.busy).cloned().collect();
    if files.is_empty() {
        return;
    }
    let title = match files.len() {
        1 => "Move to the Recycle Bin?".into(),
        count => format!("Move {} to the Recycle Bin?", count_label(count)),
    };
    ui.set_confirm_title(title.into());
    let edited = files
        .iter()
        .filter(|file| projects::has_edit(&file.path))
        .count();
    let warning = match (edited, files.len()) {
        (0, _) => String::new(),
        (_, 1) => {
            "\nIt has a project with an unfinished edit, which cannot be opened without it.".into()
        }
        (1, _) => {
            "\nOne has a project with an unfinished edit, which cannot be opened without it.".into()
        }
        (count, _) => format!(
            "\n{count} have a project with an unfinished edit, which cannot be opened without them."
        ),
    };
    ui.set_confirm_name((name_of(&files) + &warning).into());
    ui.set_confirming(true);
    let paths = files.into_iter().map(|file| file.path).collect();
    SHELF.with_borrow_mut(|shelf| shelf.pending_delete = paths);
}

fn ask_export(ui: &App, files: &[Recording]) {
    let videos: Vec<PathBuf> = files
        .iter()
        .filter(|file| exportable(file))
        .map(|file| file.path.clone())
        .collect();
    if videos.is_empty() || ui.global::<Editor>().get_saving() {
        return;
    }
    let view = ui.global::<Library>();
    view.set_export_title(format!("Export {} as MP4", counted(videos.len(), "video")).into());
    view.set_problem("".into());
    view.set_dialog(3);
    SHELF.with_borrow_mut(|shelf| shelf.pending_export = videos);
}

/// Reads the file on another thread, then opens the dialog.
fn show_info(ui: &App, file: Recording) {
    let weak = ui.as_weak();
    let from = origin_of(&file);
    std::thread::spawn(move || {
        let details = details::details(&file.path);
        let rows = details::describe(&file, &details, from);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            let rows = rows.into_iter().map(|(name, value)| InfoRow {
                name: name.into(),
                value: value.into(),
            });
            let view = ui.global::<Library>();
            view.set_info_rows(ModelRc::new(VecModel::from_iter(rows)));
            view.set_info_path(file.path.to_string_lossy().as_ref().into());
            // "Show in folder" there is for this file.
            SHELF.with_borrow_mut(|shelf| shelf.menu = vec![file.path]);
            view.set_dialog(1);
        });
    });
}

fn ask_name(ui: &App, file: Recording) {
    let view = ui.global::<Library>();
    let note = match file.limited {
        true => {
            "The storage limit does not count a file with a name of your own and never deletes it."
        }
        false => "",
    };
    view.set_rename_note(note.into());
    view.set_rename_old(file.name.as_str().into());
    view.set_problem("".into());
    view.set_dialog(2);
    SHELF.with_borrow_mut(|shelf| {
        (shelf.renaming, shelf.renaming_project) = (Some(file.path), false);
    });
}

fn rename(ui: &App, name: &str) {
    let project = SHELF.with_borrow(|shelf| {
        let recording = shelf.renaming.clone();
        recording.filter(|_| shelf.renaming_project)
    });
    if let Some(recording) = project {
        match projects::rename(&recording, name) {
            Ok(()) => ui.invoke_close_dialog(),
            Err(error) => ui.global::<Library>().set_problem(error.into()),
        }
        return refresh(&ui.as_weak());
    }
    let file = SHELF.with_borrow(|shelf| shelf.file(shelf.renaming.as_ref()?).cloned());
    let view = ui.global::<Library>();
    let Some(file) = file else {
        return view.set_problem("The file no longer exists.".into());
    };
    let path = match library::rename(&file.path, &file.game, name) {
        Ok(path) => path,
        Err(error) => return view.set_problem(error.into()),
    };
    SHELF.with_borrow_mut(|shelf| {
        shelf.stop_preview();
        shelf.memory.renamed(&file.path, &path);
        shelf.selection.renamed(&file.path, &path);
        shelf.here = Some(path.clone());
        if let Some(shown) = shelf.all.iter_mut().find(|other| other.path == file.path) {
            shown.name = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            shown.path = path.clone();
        }
    });
    ui.invoke_close_dialog();
    ui.set_notice("".into());
    editor::renamed(ui, &file.path, &path);
    show(ui);
    // The new scan corrects what the storage limit counts.
    refresh(&ui.as_weak());
}

/// The pointer came to a file or left it.
fn hover(ui: &App, index: usize, on: bool) {
    SHELF.with_borrow_mut(|shelf| {
        let key = shelf.shown.get(index).cloned();
        if !on {
            // It may have come to the next one already.
            if key == shelf.hovered {
                shelf.stop_preview();
                ui.global::<Library>().set_preview(-1);
            }
            return;
        }
        shelf.stop_preview();
        ui.global::<Library>().set_preview(-1);
        let Some(key) = key.filter(|_| shelf.previews && shelf.folder != Folder::Games) else {
            return;
        };
        let file = shelf.file(&key.0);
        if !file.is_some_and(exportable) || shelf.picture_size().is_none() {
            return;
        }
        shelf.hovered = Some(key);
        let weak = ui.as_weak();
        shelf
            .hover_delay
            .start(slint::TimerMode::SingleShot, HOVER_DELAY, move || {
                if let Some(ui) = weak.upgrade() {
                    start_preview(&ui);
                }
            });
    });
}

fn start_preview(ui: &App) {
    SHELF.with_borrow_mut(|shelf| {
        let (Some(key), Some(size)) = (shelf.hovered.clone(), shelf.picture_size()) else {
            return;
        };
        let weak = ui.as_weak();
        let of = key.clone();
        let show = move |picture: Option<Picture>, share: f32| {
            let of = of.clone();
            let shown = weak.upgrade_in_event_loop(move |ui| {
                SHELF.with_borrow_mut(|shelf| {
                    if shelf.preview.is_none() || shelf.hovered.as_ref() != Some(&of) {
                        return;
                    }
                    let view = ui.global::<Library>();
                    let place = shelf.places.get(&of).copied();
                    match (picture, place) {
                        (Some(picture), Some(place)) => {
                            view.set_preview_picture(Image::from_rgb8(picture));
                            view.set_preview_share(share.max(0.01));
                            view.set_preview(place as i32);
                        }
                        _ => {
                            shelf.preview = None;
                            view.set_preview(-1);
                        }
                    }
                });
            });
            shown.is_ok()
        };
        shelf.preview = Some(Preview::start(key.0, size, show));
    });
}

/// The file under the pointer can have moved, or be another one.
fn place_preview(ui: &App) {
    SHELF.with_borrow_mut(|shelf| {
        let view = ui.global::<Library>();
        let shown = usize::try_from(view.get_preview()).ok();
        if let Some(shown) = shown
            && shelf.hovered.as_ref() != shelf.shown.get(shown)
        {
            shelf.stop_preview();
            view.set_preview(-1);
        }
    });
}

/// Another page is shown: nothing plays there.
pub fn leave(ui: &App) {
    SHELF.with_borrow_mut(Shelf::stop_preview);
    ui.global::<Library>().set_preview(-1);
}

fn click(ui: &App, index: usize, ctrl: bool, shift: bool) {
    let game = SHELF.with_borrow(|shelf| shelf.shown_games.get(index).cloned());
    if let Some(game) = game {
        return open_game(ui, game);
    }
    if SHELF.with_borrow(|shelf| shelf.folder == Folder::Projects) {
        return act(ui, index as i32, "open");
    }
    let open = SHELF.with_borrow_mut(|shelf| {
        let Some(path) = shelf.shown.get(index).map(|key| key.0.clone()) else {
            return false;
        };
        let mut selection = std::mem::take(&mut shelf.selection);
        let open = selection.click(&shelf.shown_paths(), &path, ctrl, shift);
        shelf.selection = selection;
        shelf.here = Some(path);
        show_selection(&ui.global::<Library>(), shelf);
        open
    });
    if open {
        act(ui, index as i32, "open");
    }
}

/// Changes what is selected.
fn select(weak: &Weak<App>, change: impl FnOnce(&mut Shelf)) {
    let Some(ui) = weak.upgrade() else { return };
    SHELF.with_borrow_mut(|shelf| {
        change(shelf);
        show_selection(&ui.global::<Library>(), shelf);
    });
}

/// Gives the focus to the file that an arrow key leads to.
fn go(ui: &App, from: i32, direction: i32, heading: f32, line: f32) {
    let direction = [
        Step::Left,
        Step::Right,
        Step::Up,
        Step::Down,
        Step::First,
        Step::Last,
    ][direction as usize];
    let view = ui.global::<Library>();
    let (to, near) = SHELF.with_borrow(|shelf| {
        let near = from >= 0 && !matches!(direction, Step::First | Step::Last);
        if shelf.shown.is_empty() {
            return (None, near);
        }
        let here = || {
            let here = shelf.here.as_ref()?;
            shelf.shown.iter().position(|key| key.0 == *here)
        };
        let to = match usize::try_from(from) {
            Ok(from) => step(&shelf.rows, from, direction),
            Err(_) if matches!(direction, Step::First | Step::Last) => {
                step(&shelf.rows, 0, direction)
            }
            // Begins where the user was last.
            Err(_) => here().unwrap_or(0),
        };
        (Some(to), near)
    });
    let Some(to) = to else { return };
    SHELF.with_borrow_mut(|shelf| {
        shelf.here = shelf.shown.get(to).map(|key| key.0.clone());
    });
    view.set_wanted(to as i32);
    view.set_wanting(true);
    view.set_summons(view.get_summons().wrapping_add(1));
    // Only rows in view exist: scroll towards the file until it answers.
    let weak = ui.as_weak();
    let mut left = 12;
    SHELF.with_borrow(|shelf| {
        let top = top(&shelf.rows, to, heading, line);
        shelf.summoning.start(
            slint::TimerMode::Repeated,
            Duration::from_millis(20),
            move || {
                let Some(ui) = weak.upgrade() else { return };
                let view = ui.global::<Library>();
                left -= 1;
                if !view.get_wanting() || left == 0 {
                    view.set_wanting(false);
                    SHELF.with_borrow(|shelf| shelf.summoning.stop());
                    return;
                }
                // Every other time, as new rows need a moment.
                if left % 2 == 0 {
                    view.set_scroll(match near {
                        true if (to as i32) < from => (view.get_scroll() + line).min(0.0),
                        true => view.get_scroll() - line,
                        false => -top,
                    });
                }
                view.set_summons(view.get_summons().wrapping_add(1));
            },
        );
    });
}

/// How the library looks, from the settings.
pub fn set_appearance(ui: &App, appearance: latch_shared::Appearance) {
    let changed = SHELF.with_borrow_mut(|shelf| {
        let before = (shelf.relative, shelf.previews);
        shelf.relative = appearance.relative_times;
        shelf.previews = appearance.hover_preview;
        before != (shelf.relative, shelf.previews)
    });
    if changed && ui.global::<Library>().get_loaded() {
        show(ui);
    }
}

/// A program is captured: remembers where it is, for its icon.
pub fn captured(ui: &App, program: &str) {
    let new = SHELF.with_borrow_mut(|shelf| {
        !shelf.memory.programs.contains_key(program) && shelf.looked_for.insert(program.into())
    });
    if !new {
        return;
    }
    let (weak, program) = (ui.as_weak(), program.to_owned());
    std::thread::spawn(move || {
        let Some(file) = program_file(&program) else {
            return;
        };
        let _ = weak.upgrade_in_event_loop(move |ui| {
            SHELF.with_borrow_mut(|shelf| {
                shelf.memory.programs.insert(program, file);
                shelf.memory.save();
            });
            show_folders(&ui);
        });
    });
}

fn act_on_file(ui: &App, file: Recording, action: &str) {
    let weak = ui.as_weak();
    let still = file.kind == Kind::Screenshot;
    match action {
        "open" => {
            SHELF.with_borrow_mut(|shelf| shelf.memory.open(&file));
            show(ui);
            if still {
                shell(&weak, Some(file.path), library::open);
            } else {
                editor::open(ui, file.path, Opening::Play);
            }
        }
        "edit" | "export" if !still && !file.busy => {
            SHELF.with_borrow_mut(|shelf| shelf.memory.open(&file));
            let opening = match action {
                "edit" => Opening::Edit,
                _ => Opening::Export,
            };
            editor::open(ui, file.path, opening);
        }
        "reveal" => shell(&weak, Some(file.path), library::reveal),
        "rename" if !file.busy => ask_name(ui, file),
        "info" => show_info(ui, file),
        "origin" => {
            let recording = SHELF.with_borrow(|shelf| recording_of(&file, &shelf.all).cloned());
            if let Some(recording) = recording {
                act_on_file(ui, recording, "open");
            }
        }
        _ => {}
    }
}

/// Marks the files, or takes the mark away if all have it.
fn favour(ui: &App, files: &[Recording]) {
    let files: Vec<&Recording> = files.iter().filter(|file| !file.busy).collect();
    if files.is_empty() {
        return;
    }
    let on = !files.iter().all(|file| file.favourite);
    ui.set_notice("".into());
    for file in files {
        if let Err(error) = set_favourite(&file.path, on) {
            let text = format!("The favourite could not be saved with the file: {error}");
            ui.set_notice(text.into());
            continue;
        }
        SHELF.with_borrow_mut(|shelf| {
            if let Some(shown) = shelf.all.iter_mut().find(|other| other.path == file.path) {
                shown.favourite = on;
            }
        });
    }
    // The new scan corrects what the storage limit counts.
    show(ui);
    refresh(&ui.as_weak());
}

pub fn connect(ui: &App) {
    SHELF.with_borrow_mut(|shelf| shelf.memory = Memory::load());
    ui.set_sidebar_collapsed(SHELF.with_borrow(|shelf| shelf.memory.collapsed));
    let view = ui.global::<Library>();
    let weak = ui.as_weak();
    // Each callback gets its own handle of the window.
    macro_rules! on {
        ($on:ident, |$weak:ident $(, $argument:ident)*| $body:expr) => {
            view.$on({
                let $weak = weak.clone();
                move |$($argument),*| $body
            })
        };
    }
    on!(on_select_folder, |weak, index| change(&weak, |shelf| {
        let folder = match usize::try_from(index) {
            Err(_) => Some(Folder::Games),
            Ok(index) => FOLDERS.get(index).cloned().or_else(|| {
                let game = shelf.games.get(index.checked_sub(FOLDERS.len())?);
                game.cloned().map(Folder::Game)
            }),
        };
        if let Some(folder) = folder {
            go_to(shelf, folder);
        }
    }));
    on!(on_select_game, |weak, index| change(&weak, |shelf| {
        let game = usize::try_from(index - 1).ok();
        shelf.game = game.and_then(|game| shelf.games.get(game).cloned());
    }));
    on!(on_search, |weak, text| change(&weak, |shelf| {
        shelf.search = text.into();
    }));
    on!(on_clear_search, |weak| change(&weak, |shelf| {
        shelf.search.clear();
    }));
    on!(on_show_all, |weak| change(&weak, |shelf| {
        (shelf.filter, shelf.game) = Default::default();
    }));
    on!(on_click, |weak, index, ctrl, shift| {
        if let Some(ui) = weak.upgrade() {
            click(&ui, index as usize, ctrl, shift);
        }
    });
    on!(on_tick, |weak, on| select(&weak, |shelf| shelf
        .selection
        .tick(on)));
    on!(on_end_selection, |weak| select(&weak, |shelf| shelf
        .selection
        .clear()));
    on!(on_select_all, |weak| select(&weak, |shelf| {
        if shelf.folder.lists_files() {
            let mut selection = std::mem::take(&mut shelf.selection);
            selection.all(&shelf.shown_paths());
            shelf.selection = selection;
        }
    }));
    on!(on_hover, |weak, index, on| {
        if let Some(ui) = weak.upgrade() {
            hover(&ui, index as usize, on);
        }
    });
    on!(on_move, |weak, from, direction, heading, line| {
        if let Some(ui) = weak.upgrade() {
            go(&ui, from, direction, heading, line);
        }
    });
    on!(on_rename, |weak, name| {
        if let Some(ui) = weak.upgrade() {
            rename(&ui, &name);
        }
    });
    on!(on_export_files, |weak, limit| {
        let Some(ui) = weak.upgrade() else { return };
        let files = SHELF.with_borrow(|shelf| shelf.pending_export.clone());
        match editor::export_files(&ui, files, &limit) {
            Ok(()) => {
                ui.invoke_close_dialog();
                select(&weak, |shelf| shelf.selection.clear());
            }
            Err(error) => ui.global::<Library>().set_problem(error.into()),
        }
    });
    on!(on_toggle_games, |weak| {
        let Some(ui) = weak.upgrade() else { return };
        SHELF.with_borrow_mut(|shelf| {
            shelf.memory.games_closed = !shelf.memory.games_closed;
            shelf.memory.save();
        });
        show_folders(&ui);
    });
    on!(on_select_filter, |weak, index| change(&weak, |shelf| {
        let filter = shelf.folder.filters().get(index as usize);
        shelf.filter = filter.copied().unwrap_or_default();
    }));
    on!(on_select_view, |weak, index| change(&weak, |shelf| {
        shelf.memory.view = VIEWS[index as usize];
        shelf.memory.save();
        if shelf.memory.view == View::Date {
            (shelf.sort, shelf.ascending) = Default::default();
        }
    }));
    on!(on_select_sort, |weak, index| change(&weak, |shelf| {
        let choices = Sort::choices(&shelf.folder, shelf.sort);
        if let Some(&sort) = choices
            .get(index as usize)
            .filter(|sort| **sort != shelf.sort)
        {
            set_sort(shelf, sort);
        }
    }));
    on!(on_turn, |weak| change(&weak, |shelf| {
        shelf.ascending = !shelf.ascending;
    }));
    on!(on_sort_column, |weak, column| change(&weak, |shelf| {
        let sorts = [
            Sort::Name,
            Sort::Game,
            Sort::Type,
            Sort::Length,
            Sort::Size,
            Sort::Date,
        ];
        set_sort(shelf, sorts[column as usize]);
    }));
    on!(on_resized, |weak, width, height, spare| {
        SHELF.with_borrow_mut(|shelf| {
            let scale = weak.upgrade().map_or(1.0, |ui| ui.window().scale_factor());
            if (shelf.area, shelf.spare, shelf.scale) == ((width, height), spare, scale) {
                return;
            }
            // The first size at once; then not for every step while the window is dragged.
            let first = shelf.area == (0.0, 0.0);
            (shelf.area, shelf.spare, shelf.scale) = ((width, height), spare, scale);
            let delay = Duration::from_millis(if first { 0 } else { 60 });
            let weak = weak.clone();
            shelf
                .resizing
                .start(slint::TimerMode::SingleShot, delay, move || {
                    if let Some(ui) = weak.upgrade()
                        && ui.global::<Library>().get_loaded()
                    {
                        show(&ui);
                    }
                });
        });
    });
    on!(on_need, |weak, index| {
        // Rows are made while the library is being shown, so answer after that. One timer for all, as
        // the order counts: the files in view are the last ones.
        let waiting = NEEDED.with_borrow_mut(|needed| {
            needed.push(index as usize);
            needed.len() > 1
        });
        if !waiting {
            let weak = weak.clone();
            slint::Timer::single_shot(Duration::ZERO, move || {
                let needed = NEEDED.take();
                if let Some(ui) = weak.upgrade() {
                    let scale = ui.window().scale_factor();
                    let keep = SHELF.with_borrow(|shelf| shelf.keep(scale));
                    // More have been scrolled past already.
                    for &index in &needed[needed.len().saturating_sub(keep)..] {
                        need(&ui, index);
                    }
                }
            });
        }
    });
    on!(on_menu_for, |weak, index| select(&weak, |shelf| {
        shelf.stop_preview();
        shelf.menu_game = shelf.shown_games.get(index as usize).cloned();
        shelf.menu = shelf.targets(index);
        shelf.here = shelf.shown.get(index as usize).map(|key| key.0.clone());
        // The menu of a file beside a plain selection ends it.
        if let [file] = &shelf.menu[..]
            && !shelf.selection.ticking
            && !shelf.selection.has(file)
        {
            shelf.selection.clear();
        }
        if let Some(ui) = weak.upgrade() {
            let view = ui.global::<Library>();
            view.set_preview(-1);
            view.set_menu_count(shelf.menu.len() as i32);
        }
    }));
    on!(on_act, |weak, index, action| {
        if let Some(ui) = weak.upgrade() {
            act(&ui, index, &action);
        }
    });

    ui.on_set_sidebar_collapsed({
        let weak = weak.clone();
        move |collapsed| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_sidebar_collapsed(collapsed);
            SHELF.with_borrow_mut(|shelf| {
                shelf.memory.collapsed = collapsed;
                shelf.memory.save();
            });
        }
    });
    ui.on_refresh_library({
        let weak = weak.clone();
        move || refresh(&weak)
    });
    ui.on_open_library_folder({
        let weak = weak.clone();
        move || {
            let root = SHELF.with_borrow(|shelf| shelf.root.clone());
            // Not known while the settings cannot be read.
            let root = Some(root).filter(|root| !root.as_os_str().is_empty());
            shell(&weak, root, |root| {
                std::fs::create_dir_all(root).map_err(|error| error.to_string())?;
                library::open(root)
            });
        }
    });
    ui.on_answer_delete(move |confirmed| {
        let Some(ui) = weak.upgrade() else { return };
        ui.set_confirming(false);
        let paths = SHELF.with_borrow_mut(|shelf| {
            shelf.stop_preview();
            std::mem::take(&mut shelf.pending_delete)
        });
        ui.global::<Library>().set_preview(-1);
        if !confirmed || paths.is_empty() {
            return;
        }
        editor::deleting(&ui, &paths);
        let weak = weak.clone();
        std::thread::spawn(move || {
            let outcomes = paths.iter().map(|path| library::recycle(path));
            let errors: Vec<String> = outcomes.filter_map(Result::err).collect();
            let error = match &errors[..] {
                [] => String::new(),
                [error] if paths.len() == 1 => error.clone(),
                [error, ..] => format!(
                    "{} of {} files were not deleted. {error}",
                    errors.len(),
                    paths.len()
                ),
            };
            let _ = weak.upgrade_in_event_loop(move |ui| {
                ui.set_notice(error.into());
                refresh(&ui.as_weak());
            });
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_in_view_are_kept_while_scrolling() {
        let key = |index: usize| (PathBuf::from(index.to_string()), SystemTime::UNIX_EPOCH);
        let (view, keep) = (10, 40);
        let mut pictures = Pictures::default();
        // Down, up and down again, one file at a time.
        let tops = (0..200).chain((50..200).rev()).chain(50..90);
        let mut before = 0..0;
        for top in tops {
            for index in (top..top + view).filter(|index| !before.contains(index)) {
                pictures.seen(&key(index), keep);
                pictures.have.insert(key(index), ((1, 1), None));
            }
            before = top..top + view;
            assert!(
                before
                    .clone()
                    .all(|index| pictures.have.contains_key(&key(index)))
            );
            assert!(pictures.have.len() <= keep);
        }
    }
}
