//! Unfinished edits, each kept in a small file beside its recording (`latch_shared::project_file`), so that
//! the editor continues where it was (ARCHITECTURE s8). A recording has one project at most.

use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};

use latch_shared::{PROJECT_EXTENSION, has_project, project_file};
use serde::{Deserialize, Serialize};

use crate::folders::{Sort, ago, clock, counted, has_words, when};
use crate::levels::Level;
use crate::library::local_stamp;
use crate::parts::Part;
use crate::plan::Plan;

/// Of the file. A newer one is not read, so that it is not overwritten either.
const VERSION: u32 = 1;

/// Everything about an edit that a saved file depends on, and how it is shown.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Edit {
    pub parts: Vec<Part>,
    pub levels: Vec<Level>,
    pub combined: bool,
    pub plan: Plan,
}

impl Edit {
    /// Choices for an export alone are no edit worth keeping.
    pub fn is_blank(&self) -> bool {
        let name = self.plan.name.as_deref().unwrap_or_default();
        self.parts.is_empty() && name.trim().is_empty() && self.levels.iter().all(Level::is_plain)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Project {
    pub version: u32,
    /// If the user gave it one; else it is shown with the recording's.
    pub name: Option<String>,
    /// Local time of the last change of the edit, as in Latch's file names.
    pub changed: String,
    pub selected: usize,
    /// The picture shown last, in microseconds.
    pub position: i64,
    pub edit: Edit,
}

/// The project of a recording, `None` if it has none.
pub fn read(recording: &Path) -> Result<Option<Project>, String> {
    let file = project_file(recording);
    let text = match std::fs::read(&file) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("The project could not be read: {error}")),
    };
    let mut project: Project = serde_json::from_slice(&text)
        .map_err(|error| format!("The project could not be read: {error}"))?;
    if project.version > VERSION {
        return Err("The project was made by a newer version of Latch.".into());
    }
    if !is_stamp(&project.changed) {
        let time = std::fs::metadata(&file).map(|info| info.last_write_time());
        project.changed = local_stamp(time.ok());
    }
    Ok(Some(project))
}

/// Whether something would be lost without the recording; not while an edit has only been opened.
pub fn has_edit(recording: &Path) -> bool {
    match read(recording) {
        Ok(project) => project.is_some_and(|it| it.name.is_some() || !it.edit.is_blank()),
        Err(_) => true,
    }
}

/// The texts about it are cut out of the stamp.
fn is_stamp(text: &str) -> bool {
    let shape = |(at, letter): (usize, u8)| match at {
        4 | 7 | 13 | 16 => letter == b'-',
        10 => letter == b'_',
        _ => letter.is_ascii_digit(),
    };
    text.len() == 19 && text.bytes().enumerate().all(shape)
}

/// Replaces the file at once, so that there is always a whole one.
pub fn write(recording: &Path, project: &Project) -> Result<(), String> {
    let file = project_file(recording);
    let mut new = file.clone().into_os_string();
    new.push(".new");
    let project = Project {
        version: VERSION,
        ..project.clone()
    };
    let written = serde_json::to_vec_pretty(&project)
        .map_err(std::io::Error::from)
        .and_then(|text| std::fs::write(&new, text))
        .and_then(|()| std::fs::rename(&new, &file));
    written.map_err(|error| {
        let _ = std::fs::remove_file(&new);
        format!("The project could not be saved: {error}")
    })
}

/// Of an edit that was undone completely.
pub fn remove(recording: &Path) -> Result<(), String> {
    match has_project(recording) {
        true => std::fs::remove_file(project_file(recording))
            .map_err(|error| format!("The project could not be removed: {error}")),
        false => Ok(()),
    }
}

/// Gives a project another name; an empty one is refused, the recording's own gives it back.
pub fn rename(recording: &Path, name: &str) -> Result<(), String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Enter a name.".into());
    }
    let mut project = read(recording)?.ok_or("The project no longer exists.")?;
    project.name = (name != stem(recording)).then(|| name.to_owned());
    write(recording, &project)
}

fn stem(recording: &Path) -> String {
    let stem = recording.file_stem().unwrap_or_default();
    stem.to_string_lossy().into_owned()
}

/// A project in the library.
#[derive(Debug, Clone, PartialEq)]
pub struct Listed {
    /// It may be gone.
    pub recording: PathBuf,
    game: String,
    pub name: String,
    pub changed: String,
    /// `None` if the file could not be read.
    parts: Option<usize>,
}

impl Listed {
    /// "game · recording".
    pub fn source(&self) -> String {
        format!("{} · {}", self.game, stem(&self.recording))
    }

    pub fn parts_label(&self) -> String {
        self.parts
            .map(|parts| parts.to_string())
            .unwrap_or_default()
    }

    /// "2 parts · changed 21:20", or what is wrong with it.
    pub fn state(&self, missing: bool, now: &str, relative: bool) -> String {
        if missing {
            return "Recording missing".into();
        }
        let parts = match self.parts {
            None => return "Cannot be read".into(),
            Some(0) => "Whole recording".into(),
            Some(parts) => counted(parts, "part"),
        };
        let time = match self.changed[..10] == now[..10] {
            _ if relative => ago(&self.changed, now).replace("Just", "just"),
            true => clock(&self.changed),
            false => when(&self.changed, now),
        };
        format!("{parts} · changed {time}")
    }
}

/// All projects one folder below `root`, like the recordings.
pub fn scan(root: &Path) -> Vec<Listed> {
    let mut found = Vec::new();
    for folder in std::fs::read_dir(root).into_iter().flatten().flatten() {
        if !folder.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let game = folder.file_name().to_string_lossy().into_owned();
        let files = std::fs::read_dir(folder.path());
        for file in files.into_iter().flatten().flatten() {
            let path = file.path();
            let recording = path.with_extension("");
            let video = recording.extension().is_some_and(|extension| {
                extension.eq_ignore_ascii_case("mkv") || extension.eq_ignore_ascii_case("mp4")
            });
            let ours = path.extension().is_some_and(|end| end == PROJECT_EXTENSION);
            let Some(info) = file.metadata().ok().filter(|info| info.is_file()) else {
                continue;
            };
            if !ours || !video {
                continue;
            }
            let project = read(&recording).ok().flatten();
            let parts = project.as_ref().map(|project| project.edit.parts.len());
            let (name, changed) = match project {
                Some(project) => (project.name, project.changed),
                None => (None, local_stamp(Some(info.last_write_time()))),
            };
            found.push(Listed {
                name: name.unwrap_or_else(|| stem(&recording)),
                game: game.clone(),
                changed,
                parts,
                recording,
            });
        }
    }
    found
}

/// Those with every word of the search, in order.
pub fn arrange<'a>(
    all: &'a [Listed],
    search: &str,
    sort: Sort,
    descending: bool,
) -> Vec<&'a Listed> {
    let matches =
        |project: &&Listed| has_words(&format!("{} {}", project.name, project.source()), search);
    let mut projects: Vec<&Listed> = all.iter().filter(matches).collect();
    projects.sort_by(|a, b| {
        let order = match sort {
            Sort::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            _ => a.changed.cmp(&b.changed),
        };
        let order = if descending { order.reverse() } else { order };
        order.then_with(|| a.recording.cmp(&b.recording))
    });
    projects
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::levels::Levels;
    use crate::parts::Parts;
    use crate::plan::What;

    struct Folder(PathBuf);

    impl Folder {
        fn new(name: &str) -> Self {
            let folder = format!("latch-projects-{name}-{}", std::process::id());
            let folder = std::env::temp_dir().join(folder);
            std::fs::create_dir_all(folder.join("game")).unwrap();
            Self(folder)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn project() -> Project {
        let mut parts = Parts::new(10_000_000, 16_667);
        parts.split(4_000_000);
        parts.mark(false, 5_000_000);
        let mut levels = Levels::new(2);
        levels.change(1, -0.5);
        levels.mute(0);
        let mut plan = Plan {
            what: What::Each,
            per_part: true,
            name: Some("both".into()),
            ..Plan::default()
        };
        plan.change(&mut parts, |choices| choices.pick_limit(1));
        Project {
            version: VERSION,
            changed: "2026-12-24_21-20-00".into(),
            position: 7_000_000,
            selected: 1,
            edit: Edit {
                parts: parts.iter().cloned().collect(),
                levels: levels.kept(),
                combined: true,
                plan,
            },
            ..Project::default()
        }
    }

    #[test]
    fn an_edit_comes_back_as_it_was() {
        let folder = Folder::new("back");
        let recording = folder.0.join("game").join("a.mkv");
        assert_eq!(read(&recording), Ok(None));
        write(&recording, &project()).unwrap();
        assert_eq!(read(&recording), Ok(Some(project())));
        let files = std::fs::read_dir(folder.0.join("game")).unwrap();
        assert_eq!(files.count(), 1, "nothing else is left");
        assert!(has_edit(&recording) && !has_edit(&folder.0.join("other.mkv")));
        rename(&recording, " Swamp run ").unwrap();
        let name = || read(&recording).unwrap().unwrap().name;
        assert_eq!(name().as_deref(), Some("Swamp run"));
        assert!(rename(&recording, " ").is_err());
        rename(&recording, "a").unwrap();
        assert_eq!(name(), None);
        remove(&recording).unwrap();
        remove(&recording).unwrap();
        assert_eq!(read(&recording), Ok(None));
    }

    #[test]
    fn only_an_edit_is_worth_a_project() {
        let mut edit = Edit {
            levels: Levels::new(2).kept(),
            ..Edit::default()
        };
        edit.plan.common.pick_limit(1);
        assert!(edit.is_blank());
        edit.plan.name = Some(" ".into());
        assert!(edit.is_blank());
        edit.plan.name = Some("best".into());
        assert!(!edit.is_blank());
        assert!(!project().edit.is_blank());
    }

    #[test]
    fn unreadable_and_newer_files_are_refused_and_still_listed() {
        let folder = Folder::new("odd");
        let game = folder.0.join("game");
        let file = |name: &str, text: &str| {
            std::fs::write(project_file(&game.join(name)), text).unwrap();
            read(&game.join(name))
        };
        assert!(file("broken.mkv", "{").is_err());
        assert!(file("newer.mkv", r#"{"version": 2}"#).is_err());
        let odd = file("odd.mkv", r#"{"changed": "yesterday", "more": 1}"#);
        assert!(is_stamp(&odd.unwrap().unwrap().changed));
        file("notes.txt", "{}").unwrap();
        let listed = scan(&folder.0);
        let mut names: Vec<_> = listed.iter().map(|project| &*project.name).collect();
        names.sort();
        assert_eq!(names, ["broken", "newer", "odd"]);
        let broken = listed.iter().find(|project| project.name == "broken");
        let now = local_stamp(None);
        assert_eq!(broken.unwrap().state(false, &now, false), "Cannot be read");
        assert!(scan(&folder.0.join("nothing")).is_empty());
    }

    #[test]
    fn the_list_tells_parts_and_last_change() {
        let listed = |name: &str, changed: &str, parts| Listed {
            recording: format!(r"C:\v\game\{name}_file.mkv").into(),
            game: "game".into(),
            name: name.into(),
            changed: changed.into(),
            parts: Some(parts),
        };
        let all = [
            listed("Boss", "2026-12-23_09-05-00", 1),
            listed("Arena", "2026-12-24_21-20-00", 2),
        ];
        let now = "2026-12-24_22-00-00";
        assert_eq!(all[1].state(false, now, false), "2 parts · changed 21:20");
        assert_eq!(
            all[1].state(false, now, true),
            "2 parts · changed 40 min ago"
        );
        assert_eq!(
            all[0].state(false, now, false),
            "1 part · changed 23 Dec, 09:05"
        );
        assert_eq!(all[0].state(true, now, false), "Recording missing");
        assert_eq!(all[1].source(), "game · Arena_file");
        let names = |search, sort, descending| -> Vec<&str> {
            let found = arrange(&all, search, sort, descending).into_iter();
            found.map(|project| &*project.name).collect()
        };
        assert_eq!(names("", Sort::Date, true), ["Arena", "Boss"]);
        assert_eq!(names("", Sort::Name, true), ["Boss", "Arena"]);
        assert_eq!(names("GAME boss", Sort::Date, true), ["Boss"]);
    }
}
