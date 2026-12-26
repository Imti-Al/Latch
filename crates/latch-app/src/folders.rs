//! What the library shows: which files a folder has, their order, the headings and the texts about
//! them, and how many previews fit. Knows neither the window nor the disk.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::library::{Kind, Recording, duration_label, size_label};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Folder {
    #[default]
    All,
    Captures,
    Edits,
    Favourites,
    Screenshots,
    /// The page with the unfinished edits.
    Projects,
    /// The page with all games.
    Games,
    Game(String),
}

/// In the order of the sidebar; the page with all games and each game follow.
pub const FOLDERS: [Folder; 6] = [
    Folder::All,
    Folder::Captures,
    Folder::Edits,
    Folder::Favourites,
    Folder::Screenshots,
    Folder::Projects,
];

impl Folder {
    /// The other pages show games or projects.
    pub fn lists_files(&self) -> bool {
        !matches!(self, Self::Games | Self::Projects)
    }

    pub fn has(&self, file: &Recording) -> bool {
        match self {
            Self::All => file.kind != Kind::Screenshot,
            Self::Captures => matches!(file.kind, Kind::Recording | Kind::Replay),
            Self::Edits => file.kind.edit(),
            Self::Favourites => file.favourite,
            Self::Screenshots => file.kind == Kind::Screenshot,
            Self::Projects => false,
            Self::Games => true,
            Self::Game(game) => file.game == *game,
        }
    }

    pub fn title(&self) -> &str {
        match self {
            Self::All => "All videos",
            Self::Captures => "Captures",
            Self::Edits => "Edits",
            Self::Favourites => "Favourites",
            Self::Screenshots => "Screenshots",
            Self::Projects => "Projects",
            Self::Games => "Games",
            Self::Game(game) => game,
        }
    }

    /// The choices above the files.
    pub fn filters(&self) -> &'static [Filter] {
        use Filter::*;
        match self {
            Self::Captures => &[All, Replays, Recordings],
            Self::All | Self::Favourites | Self::Game(_) => &[All, Replays, Recordings, Clips],
            Self::Edits | Self::Screenshots | Self::Projects | Self::Games => &[],
        }
    }

    /// What to say when it has no files.
    pub fn empty(&self) -> (&'static str, &'static str) {
        match self {
            Self::Captures => (
                "No captures yet",
                "Saved replays and recordings appear here.",
            ),
            Self::Edits => ("No edits yet", "Saved clips and exports appear here."),
            Self::Favourites => (
                "No favourites yet",
                "Right-click a file or press F to add it.",
            ),
            Self::Screenshots => (
                "No screenshots yet",
                "Press the shortcut for a screenshot while you play. It is in the settings under Shortcuts.",
            ),
            Self::Projects => (
                "No projects yet",
                "What you mark in the editor is saved here by itself.",
            ),
            Self::Games => (
                "No games yet",
                "A game appears here with its first recording.",
            ),
            _ => ("No videos yet", "Saved replays and recordings appear here."),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Filter {
    #[default]
    All,
    Replays,
    Recordings,
    /// Clips and exports.
    Clips,
}

impl Filter {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Replays => "Replays",
            Self::Recordings => "Recordings",
            Self::Clips => "Clips",
        }
    }

    pub fn has(self, file: &Recording) -> bool {
        match self {
            Self::All => true,
            Self::Replays => file.kind == Kind::Replay,
            Self::Recordings => file.kind == Kind::Recording,
            Self::Clips => file.kind.edit(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum View {
    /// Large previews under a heading for each day.
    #[default]
    Date,
    Large,
    Small,
    List,
    Details,
}

/// In the order of their buttons.
pub const VIEWS: [View; 5] = [
    View::Date,
    View::Large,
    View::Small,
    View::List,
    View::Details,
];

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Sort {
    #[default]
    Date,
    Name,
    Size,
    Length,
    Game,
    Type,
}

impl Sort {
    /// The choices of a folder; `now` is one of them even if only a column offers it.
    pub fn choices(folder: &Folder, now: Self) -> Vec<Self> {
        let mut choices = vec![Self::Date, Self::Name];
        if *folder != Folder::Projects {
            choices.push(Self::Size);
        }
        if !matches!(folder, Folder::Screenshots | Folder::Projects) {
            choices.push(Self::Length);
        }
        if !choices.contains(&now) {
            choices.push(now);
        }
        choices
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Date => "Sort: date",
            Self::Name => "Sort: name",
            Self::Size => "Sort: size",
            Self::Length => "Sort: length",
            Self::Game => "Sort: game",
            Self::Type => "Sort: type",
        }
    }

    /// Names start at A, everything else with the newest or largest.
    pub fn starts_descending(self) -> bool {
        matches!(self, Self::Date | Self::Size | Self::Length)
    }

    pub fn direction(self, descending: bool) -> &'static str {
        match (self, descending) {
            (Self::Date, true) => "Newest first",
            (Self::Date, false) => "Oldest first",
            (Self::Size, true) => "Largest first",
            (Self::Size, false) => "Smallest first",
            (Self::Length, true) => "Longest first",
            (Self::Length, false) => "Shortest first",
            (_, true) => "Z to A",
            (_, false) => "A to Z",
        }
    }
}

/// Whether the name and the game have every word of the search.
pub fn found(file: &Recording, search: &str) -> bool {
    has_words(&format!("{} {}", file.name, file.game), search)
}

pub fn has_words(text: &str, search: &str) -> bool {
    let text = text.to_lowercase();
    let mut words = search.split_whitespace();
    words.all(|word| text.contains(&word.to_lowercase()))
}

/// A game on the page with all games.
pub struct Game<'a> {
    pub name: &'a str,
    pub files: usize,
    pub bytes: u64,
    pub length: Duration,
    pub newest: &'a Recording,
}

pub fn games<'a>(
    all: &'a [Recording],
    search: &str,
    sort: Sort,
    descending: bool,
    length: impl Fn(&Recording) -> Option<Duration>,
) -> Vec<Game<'a>> {
    let mut found: HashMap<&str, Game> = HashMap::new();
    for file in all.iter().filter(|file| has_words(&file.game, search)) {
        let game = found.entry(&file.game).or_insert(Game {
            name: &file.game,
            files: 0,
            bytes: 0,
            length: Duration::ZERO,
            newest: file,
        });
        game.files += 1;
        game.bytes += file.bytes;
        game.length += length(file).unwrap_or_default();
        if file.created > game.newest.created {
            game.newest = file;
        }
    }
    let mut games: Vec<Game> = found.into_values().collect();
    let name = |game: &Game| (game.name.to_lowercase(), game.name.to_owned());
    games.sort_by(|a, b| {
        let order = match sort {
            Sort::Date => a.newest.created.cmp(&b.newest.created),
            Sort::Size => a.bytes.cmp(&b.bytes),
            Sort::Length => a.length.cmp(&b.length),
            Sort::Name | Sort::Game | Sort::Type => name(a).cmp(&name(b)),
        };
        let order = if descending { order.reverse() } else { order };
        order.then_with(|| name(a).cmp(&name(b)))
    });
    games
}

/// Files that are equal in `sort` stay with the newest first.
pub fn arrange(
    files: &mut [&Recording],
    sort: Sort,
    descending: bool,
    length: impl Fn(&Recording) -> Option<Duration>,
) {
    let newest = |a: &Recording, b: &Recording| {
        let time = b.created.cmp(&a.created);
        time.then(b.modified.cmp(&a.modified))
            .then_with(|| a.path.cmp(&b.path))
    };
    files.sort_by(|a, b| {
        let order = match sort {
            Sort::Date => newest(b, a),
            Sort::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            Sort::Size => a.bytes.cmp(&b.bytes),
            Sort::Length => length(a).cmp(&length(b)),
            Sort::Game => a.game.to_lowercase().cmp(&b.game.to_lowercase()),
            Sort::Type => a.kind.label().cmp(b.kind.label()),
        };
        let order = if descending { order.reverse() } else { order };
        match order {
            Ordering::Equal => newest(a, b),
            order => order,
        }
    });
}

/// A heading or a row of files.
#[derive(Debug, PartialEq, Eq)]
pub enum Row {
    /// The day (`yyyy-MM-dd`) and its number of files.
    Day(String, usize),
    /// The first file and how many.
    Files(usize, usize),
}

pub fn rows(files: &[&Recording], columns: usize, days: bool) -> Vec<Row> {
    let day = |file: &&Recording| days.then(|| file.created[..10].to_owned());
    let mut rows = Vec::new();
    let mut first = 0;
    for group in files.chunk_by(|a, b| day(a) == day(b)) {
        if let Some(day) = day(&group[0]) {
            rows.push(Row::Day(day, group.len()));
        }
        for row in group.chunks(columns.max(1)) {
            rows.push(Row::Files(first, row.len()));
            first += row.len();
        }
    }
    rows
}

/// Where an arrow key leads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Left,
    Right,
    Up,
    Down,
    First,
    Last,
}

/// The file next to `from`; at the edge it stays.
pub fn step(rows: &[Row], from: usize, step: Step) -> usize {
    let lines = || {
        rows.iter().filter_map(|row| match row {
            Row::Files(first, files) => Some((*first, *files)),
            Row::Day(..) => None,
        })
    };
    let last = lines().last().map_or(0, |(first, files)| first + files - 1);
    let Some(line) = lines().position(|(first, files)| (first..first + files).contains(&from))
    else {
        return 0;
    };
    let column = from - lines().nth(line).map_or(0, |(first, _)| first);
    let below = |line: usize| {
        let (first, files) = lines().nth(line)?;
        Some(first + column.min(files - 1))
    };
    match step {
        Step::Left => from.saturating_sub(1),
        Step::Right => (from + 1).min(last),
        Step::Up => line.checked_sub(1).and_then(below).unwrap_or(from),
        Step::Down => below(line + 1).unwrap_or(from),
        Step::First => 0,
        Step::Last => last,
    }
}

/// How far down the row of a file begins, given the heights of a heading and a row of files.
pub fn top(rows: &[Row], file: usize, heading: f32, line: f32) -> f32 {
    let before = rows.iter().take_while(|row| match row {
        Row::Files(first, files) => first + files <= file,
        Row::Day(..) => true,
    });
    let height = |row: &Row| match row {
        Row::Day(..) => heading,
        Row::Files(..) => line,
    };
    before.map(height).sum()
}

const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

/// Day, month and year of a stamp.
fn parts(stamp: &str) -> (i64, i64, i64) {
    let number = |range| stamp.get(range).and_then(|text: &str| text.parse().ok());
    let [day, month, year] = [8..10, 5..7, 0..4].map(|range| number(range).unwrap_or(1));
    (day, month, year)
}

fn month(stamp: &str) -> &'static str {
    MONTHS[(parts(stamp).1.clamp(1, 12) - 1) as usize]
}

/// Days since 0000-03-01, which was a Wednesday.
fn day_number(stamp: &str) -> i64 {
    let (day, month, year) = parts(stamp);
    let (year, month) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    year * 365 + year / 4 - year / 100 + year / 400 + (month * 153 + 2) / 5 + day - 1
}

/// The heading of a day, given a stamp of today.
pub fn day_label(day: &str, today: &str) -> String {
    match day_number(today) - day_number(day) {
        0 => return "Today".into(),
        1 => return "Yesterday".into(),
        _ => {}
    }
    const WEEKDAYS: [&str; 7] = [
        "Wednesday",
        "Thursday",
        "Friday",
        "Saturday",
        "Sunday",
        "Monday",
        "Tuesday",
    ];
    let weekday = WEEKDAYS[day_number(day).rem_euclid(7) as usize];
    let label = format!("{weekday}, {} {}", parts(day).0, month(day));
    if day[..4] == today[..4] {
        label
    } else {
        format!("{label} {}", &day[..4])
    }
}

pub fn clock(stamp: &str) -> String {
    stamp[11..16].replace('-', ":")
}

/// "24 Dec, 21:04", with the year if it is another one.
pub fn when(stamp: &str, today: &str) -> String {
    let year = match stamp[..4] == today[..4] {
        true => String::new(),
        false => format!(" {}", &stamp[..4]),
    };
    let (day, month) = (parts(stamp).0, &month(stamp)[..3]);
    format!("{day} {month}{year}, {}", clock(stamp))
}

/// "2 h ago"; the date once that is easier to grasp.
pub fn ago(stamp: &str, now: &str) -> String {
    let minutes = |stamp: &str| {
        let number = |range| stamp.get(range).and_then(|text: &str| text.parse().ok());
        let (hours, minutes) = (number(11..13).unwrap_or(0), number(14..16).unwrap_or(0));
        (day_number(stamp) * 24 + hours) * 60 + minutes
    };
    match minutes(now) - minutes(stamp) {
        ..1 => "Just now".into(),
        gone @ 1..60 => format!("{gone} min ago"),
        gone @ 60..1440 => format!("{} h ago", gone / 60),
        1440..2880 => "1 day ago".into(),
        gone @ 2880..43_200 => format!("{} days ago", gone / 1440),
        _ => when(stamp, now),
    }
}

/// "2026-12-24 21:04", for a column.
pub fn exact(stamp: &str) -> String {
    format!("{} {}", &stamp[..10], clock(stamp))
}

/// What the text about a file depends on.
pub struct Shown<'a> {
    pub folder: &'a Folder,
    pub filter: Filter,
    pub view: View,
    /// Under a heading with the day.
    pub under_day: bool,
    pub today: &'a str,
    /// "2 h ago" where the exact time is not needed.
    pub relative: bool,
}

impl Shown<'_> {
    pub fn names_game(&self) -> bool {
        !matches!(self.folder, Folder::Game(_))
    }

    /// When a file was made, where no heading says the day.
    pub fn time(&self, stamp: &str) -> String {
        match self.relative {
            true => ago(stamp, self.today),
            false => when(stamp, self.today),
        }
    }

    /// Not where every file has the same type; edits say where they come from instead.
    pub fn names_type(&self) -> bool {
        self.filter == Filter::All && !matches!(self.folder, Folder::Edits | Folder::Screenshots)
    }

    /// Lines of text under the name on a preview.
    pub fn lines(&self) -> usize {
        if *self.folder == Folder::Games {
            return 1;
        }
        1 + usize::from(self.two_lines()) + usize::from(*self.folder == Folder::Edits)
    }

    /// Small previews have no room for everything in one line.
    fn two_lines(&self) -> bool {
        self.view == View::Small
    }

    pub fn text(&self, file: &Recording, from: &str) -> [String; 3] {
        let game = self.names_game().then(|| file.game.clone());
        let time = match (self.view, self.under_day) {
            (View::List, _) => None,
            (_, true) => Some(clock(&file.created)),
            (_, false) => Some(self.time(&file.created)),
        };
        let kind = self.names_type().then(|| file.kind.label().to_owned());
        let size = Some(size_label(file.bytes));
        let busy = file.busy.then(|| "in use".to_owned());
        let from = Some(from.to_owned()).filter(|from| !from.is_empty());
        let line = |parts: Vec<Option<String>>| {
            let parts: Vec<String> = parts.into_iter().flatten().collect();
            parts.join(" · ")
        };
        if self.view == View::List {
            let all = line(vec![game, kind, size, from, busy]);
            [all, String::new(), String::new()]
        } else if self.two_lines() {
            let from = from.unwrap_or_default();
            [line(vec![game, time]), line(vec![kind, size, busy]), from]
        } else {
            let from = from.unwrap_or_default();
            [
                line(vec![game, time, kind, size, busy]),
                from,
                String::new(),
            ]
        }
    }
}

/// The recording that a clip or an export was made from.
pub fn recording_of<'a>(file: &Recording, all: &'a [Recording]) -> Option<&'a Recording> {
    let source = file.source.as_ref()?;
    let find = |name: &str| {
        all.iter().find(|other| {
            matches!(other.kind, Kind::Recording | Kind::Replay)
                && other.game == file.game
                && (other.name == name || other.original == name)
        })
    };
    // A further export of the same recording has a number at the end.
    let numbered = || {
        let (name, number) = source.rsplit_once('_')?;
        (number.len() == 2).then(|| find(name)).flatten()
    };
    find(source).or_else(numbered)
}

/// "From replay, 21:04" for a clip or an export.
pub fn origin(file: &Recording, all: &[Recording], today: &str) -> String {
    if file.source.is_none() {
        return String::new();
    }
    let Some(recording) = recording_of(file, all) else {
        // Deleted, or renamed after it had a name of the user's already.
        return "Recording not found".into();
    };
    let time = match recording.created[..10] == file.created[..10] {
        true => clock(&recording.created),
        false => when(&recording.created, today),
    };
    format!("From {}, {time}", recording.kind.label().to_lowercase())
}

pub fn count_label(count: usize) -> String {
    counted(count, "file")
}

pub fn counted(count: usize, what: &str) -> String {
    format!("{count} {what}{}", if count == 1 { "" } else { "s" })
}

pub fn length_label(length: Option<Duration>) -> String {
    length.map(duration_label).unwrap_or_default()
}

/// The previews of a grid in physical pixels, so that no picture has to be scaled when it is drawn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Grid {
    pub columns: usize,
    pub tile: u32,
    pub gap: u32,
    pub picture: (u32, u32),
}

impl Grid {
    /// `width` and `gap` in logical pixels, like `smallest`, the smallest width of a preview.
    pub fn new(width: f32, smallest: f32, gap: f32, scale: f32) -> Self {
        let gap = (gap * scale).round() as u32;
        let width = (width * scale).floor().max(1.0) as u32;
        let smallest = ((smallest * scale).round() as u32).clamp(1, width);
        let columns = (width + gap) / (smallest + gap);
        let tile = (width - gap * (columns - 1)) / columns;
        // The border of a preview is one logical pixel.
        let picture = tile.saturating_sub(2 * scale.ceil() as u32).max(1);
        Self {
            columns: columns as usize,
            tile,
            gap,
            picture: Self::wide(picture),
        }
    }

    /// As many of the same previews as fit into more room.
    pub fn widened(mut self, width: f32, scale: f32) -> Self {
        let width = (width * scale).floor() as u32;
        self.columns = self
            .columns
            .max(((width + self.gap) / (self.tile + self.gap)) as usize);
        self
    }

    /// A picture of 16:9.
    pub fn wide(width: u32) -> (u32, u32) {
        (width, ((width * 9 + 8) / 16).max(1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TODAY: &str = "2026-12-24_18-00-00";

    fn file(name: &str, kind: Kind, created: &str, bytes: u64) -> Recording {
        Recording {
            path: name.into(),
            name: name.into(),
            original: name.into(),
            created: created.into(),
            bytes,
            ..Recording::sample("Valheim", kind)
        }
    }

    #[test]
    fn folders_have_their_files() {
        let kinds = [
            Kind::Recording,
            Kind::Replay,
            Kind::Clip,
            Kind::Export,
            Kind::Screenshot,
        ];
        let has = |folder: Folder| {
            let files = kinds.map(|kind| Recording::sample("Valheim", kind));
            files.map(|file| folder.has(&file))
        };
        assert_eq!(has(Folder::All), [true, true, true, true, false]);
        assert_eq!(has(Folder::Captures), [true, true, false, false, false]);
        assert_eq!(has(Folder::Edits), [false, false, true, true, false]);
        assert_eq!(has(Folder::Favourites), [false; 5]);
        assert_eq!(has(Folder::Screenshots), [false, false, false, false, true]);
        assert_eq!(has(Folder::Game("Valheim".into())), [true; 5]);
        assert_eq!(has(Folder::Game("Other".into())), [false; 5]);
    }

    #[test]
    fn files_are_sorted_and_equal_ones_stay_newest_first() {
        let files = [
            file("b", Kind::Replay, "2026-12-23_10-00-00", 5),
            file("A", Kind::Clip, "2026-12-24_10-00-00", 5),
            file("c", Kind::Replay, "2026-12-22_10-00-00", 9),
        ];
        let sorted = |sort, descending| -> String {
            let mut files: Vec<&Recording> = files.iter().collect();
            arrange(&mut files, sort, descending, |file| {
                (file.name != "b").then(|| Duration::from_secs(file.bytes))
            });
            files.iter().map(|file| file.name.as_str()).collect()
        };
        assert_eq!(sorted(Sort::Date, true), "Abc");
        assert_eq!(sorted(Sort::Date, false), "cbA");
        assert_eq!(sorted(Sort::Name, false), "Abc");
        assert_eq!(sorted(Sort::Size, true), "cAb");
        assert_eq!(sorted(Sort::Size, false), "Abc");
        assert_eq!(sorted(Sort::Length, true), "cAb");
        assert_eq!(sorted(Sort::Type, false), "Abc");
    }

    #[test]
    fn rows_start_again_with_every_day() {
        let files = ["2026-12-24", "2026-12-24", "2026-12-24", "2026-12-23"]
            .map(|day| file("a", Kind::Replay, &format!("{day}_10-00-00"), 0));
        let files: Vec<&Recording> = files.iter().collect();
        let day = |day: &str, count| Row::Day(day.into(), count);
        assert_eq!(
            rows(&files, 2, true),
            [
                day("2026-12-24", 3),
                Row::Files(0, 2),
                Row::Files(2, 1),
                day("2026-12-23", 1),
                Row::Files(3, 1)
            ]
        );
        assert_eq!(rows(&files, 3, false), [Row::Files(0, 3), Row::Files(3, 1)]);
        assert!(rows(&[], 3, true).is_empty());
    }

    #[test]
    fn days_and_times_read_naturally() {
        let label = |day| day_label(day, TODAY);
        assert_eq!(label("2026-12-24"), "Today");
        assert_eq!(label("2026-12-23"), "Yesterday");
        assert_eq!(label("2026-12-21"), "Monday, 21 December");
        assert_eq!(label("2024-02-29"), "Thursday, 29 February 2024");
        assert_eq!(day_label("2025-12-31", "2026-01-01_00-00-01"), "Yesterday");
        assert_eq!(when("2026-12-04_21-04-59", TODAY), "4 Dec, 21:04");
        assert_eq!(when("2025-12-04_21-04-59", TODAY), "4 Dec 2025, 21:04");
        assert_eq!(exact("2025-12-04_21-04-59"), "2025-12-04 21:04");
    }

    #[test]
    fn the_text_leaves_out_what_the_folder_says() {
        let replay = file("a", Kind::Replay, "2026-12-24_10-05-00", 84 << 20);
        let text = |folder: &Folder, filter, view, under_day| {
            let shown = Shown {
                folder,
                filter,
                view,
                under_day,
                today: TODAY,
                relative: false,
            };
            shown.text(&replay, "")
        };
        let own = Folder::Game("Valheim".into());
        let [line, ..] = text(&Folder::All, Filter::All, View::Date, true);
        assert_eq!(line, "Valheim · 10:05 · Replay · 84 MB");
        let [line, ..] = text(&own, Filter::Replays, View::Large, false);
        assert_eq!(line, "24 Dec, 10:05 · 84 MB");
        let [first, second, _] = text(&Folder::All, Filter::All, View::Small, false);
        assert_eq!(first, "Valheim · 24 Dec, 10:05");
        assert_eq!(second, "Replay · 84 MB");
        let [line, ..] = text(&Folder::All, Filter::All, View::List, false);
        assert_eq!(line, "Valheim · Replay · 84 MB");
    }

    #[test]
    fn a_time_is_relative_until_the_date_is_easier() {
        for (stamp, label) in [
            ("2026-12-24_18-00-30", "Just now"),
            ("2026-12-24_17-15-00", "45 min ago"),
            ("2026-12-23_19-00-00", "23 h ago"),
            ("2026-12-23_18-00-00", "1 day ago"),
            ("2026-12-21_17-00-00", "3 days ago"),
            ("2026-11-04_21-04-59", "4 Nov, 21:04"),
        ] {
            assert_eq!(ago(stamp, TODAY), label);
        }
    }

    #[test]
    fn a_search_needs_every_word_in_the_name_or_the_game() {
        let file = file("Lost in the Swamp", Kind::Replay, TODAY, 0);
        for search in ["", "  ", "swamp", "valheim lost", "LOST THE"] {
            assert!(found(&file, search), "{search}");
        }
        assert!(!found(&file, "swamp factorio"));
    }

    #[test]
    fn games_have_the_sum_of_their_files() {
        let of = |game: &str, created: &str, bytes| Recording {
            game: game.into(),
            ..file("a", Kind::Replay, created, bytes)
        };
        let all = [
            of("Valheim", "2026-12-22_10-00-00", 5),
            of("factorio", "2026-12-24_10-00-00", 6),
            of("Valheim", "2026-12-23_10-00-00", 5),
        ];
        let list = |search, sort, descending| -> Vec<_> {
            let games = games(&all, search, sort, descending, |_| None);
            let game = |game: Game| (game.name.to_owned(), game.files, game.bytes);
            games.into_iter().map(game).collect()
        };
        let (valheim, factorio) = (("Valheim".into(), 2, 10), ("factorio".into(), 1, 6));
        assert_eq!(
            list("", Sort::Name, false),
            [factorio.clone(), valheim.clone()]
        );
        assert_eq!(
            list("", Sort::Size, true),
            [valheim.clone(), factorio.clone()]
        );
        assert_eq!(list("", Sort::Date, true), [factorio, valheim.clone()]);
        assert_eq!(list("val", Sort::Name, false), [valheim]);
        let newest = &games(&all, "val", Sort::Name, false, |_| None)[0]
            .newest
            .created;
        assert_eq!(newest, "2026-12-23_10-00-00");
    }

    #[test]
    fn arrow_keys_keep_the_column_across_headings() {
        // 0 1 2 / 3 | 4 5
        let rows = [
            Row::Day("a".into(), 4),
            Row::Files(0, 3),
            Row::Files(3, 1),
            Row::Day("b".into(), 2),
            Row::Files(4, 2),
        ];
        let go = |from, direction| step(&rows, from, direction);
        assert_eq!(
            [go(0, Step::Left), go(0, Step::Up), go(2, Step::Down)],
            [0, 0, 3]
        );
        assert_eq!(
            [go(3, Step::Right), go(3, Step::Down), go(5, Step::Up)],
            [4, 4, 3]
        );
        assert_eq!(
            [go(5, Step::Right), go(5, Step::Down), go(4, Step::First)],
            [5, 5, 0]
        );
        assert_eq!(
            [
                go(1, Step::Last),
                go(9, Step::Left),
                step(&[], 0, Step::Last)
            ],
            [5, 0, 0]
        );
        assert_eq!(
            [top(&rows, 0, 1.0, 10.0), top(&rows, 5, 1.0, 10.0)],
            [1.0, 22.0]
        );
    }

    #[test]
    fn edits_say_which_recording_they_come_from() {
        let all = [file("r", Kind::Replay, "2026-12-23_10-05-00", 0)];
        let from = |source: Option<&str>, created: &str| {
            let mut clip = file("clip", Kind::Clip, created, 0);
            clip.source = source.map(str::to_owned);
            origin(&clip, &all, TODAY)
        };
        let day = "2026-12-24_10-00-00";
        assert_eq!(from(Some("r"), day), "From replay, 23 Dec, 10:05");
        assert_eq!(
            from(Some("r_02"), "2026-12-23_11-00-00"),
            "From replay, 10:05"
        );
        assert_eq!(from(Some("gone"), day), "Recording not found");
        let mut renamed = all.clone();
        renamed[0].name = "Lost in the swamp".into();
        let mut clip = file("clip", Kind::Clip, day, 0);
        clip.source = Some("r".into());
        assert_eq!(origin(&clip, &renamed, TODAY), "From replay, 23 Dec, 10:05");
        assert_eq!(from(None, day), "");
    }

    #[test]
    fn previews_fill_the_width_in_whole_pixels() {
        for (width, scale) in [
            (794.0, 1.0),
            (794.0, 1.25),
            (794.5, 1.5),
            (3000.0, 2.0),
            (90.0, 1.0),
        ] {
            let grid = Grid::new(width, 250.0, 14.0, scale);
            let columns = grid.columns as u32;
            let used = columns * grid.tile + (columns - 1) * grid.gap;
            let available = (width * scale) as u32;
            assert!(used <= available && available - used < columns, "{grid:?}");
            assert!(grid.columns == 1 || grid.tile as f32 >= 250.0 * scale - 1.0);
            assert!(grid.picture.0 < grid.tile && grid.picture.1 * 16 / 9 <= grid.picture.0 + 1);
        }
        let grid = Grid::new(794.0, 250.0, 14.0, 1.0);
        assert_eq!(grid.columns, 3);
        assert_eq!(grid.widened(794.0, 1.0), grid);
        assert_eq!(grid.widened(926.0, 1.0), grid);
        assert_eq!(grid.widened(1100.0, 1.0), Grid { columns: 4, ..grid });
    }
}
