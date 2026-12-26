//! What the app remembers between starts and nobody else needs: the state of its navigation and which
//! files were opened. Settings belong to the engine; this file is the app's own.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::folders::View;
use crate::library::{Recording, local_stamp};

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Memory {
    pub collapsed: bool,
    pub games_closed: bool,
    /// The panel beside the player.
    pub panel_closed: bool,
    pub view: View,
    /// The picture the user picked for a game.
    pub pictures: BTreeMap<String, PathBuf>,
    /// The program file of a game, for its icon.
    pub programs: BTreeMap<String, PathBuf>,
    /// Files made before the app first ran are not new.
    since: String,
    opened: BTreeSet<PathBuf>,
}

fn file() -> PathBuf {
    latch_shared::data_directory().join("app.json")
}

impl Memory {
    pub fn load() -> Self {
        let mut memory: Self = std::fs::read(file())
            .ok()
            .and_then(|text| serde_json::from_slice(&text).ok())
            .unwrap_or_default();
        if memory.since.is_empty() {
            memory.since = local_stamp(None);
            memory.save();
        }
        memory
    }

    /// Without it the app only forgets, so a failure is not worth a message.
    pub fn save(&self) {
        let (file, new) = (file(), file().with_extension("json.new"));
        let _ = std::fs::create_dir_all(latch_shared::data_directory());
        if let Ok(text) = serde_json::to_vec_pretty(self)
            && std::fs::write(&new, text).is_ok()
        {
            let _ = std::fs::rename(new, file);
        }
    }

    pub fn is_new(&self, recording: &Recording) -> bool {
        recording.created > self.since && !self.opened.contains(&recording.path)
    }

    pub fn open(&mut self, recording: &Recording) {
        if self.is_new(recording) {
            self.opened.insert(recording.path.clone());
            self.save();
        }
    }

    pub fn renamed(&mut self, from: &Path, to: &Path) {
        if self.opened.remove(from) {
            self.opened.insert(to.to_owned());
            self.save();
        }
    }

    /// Forgets the files that left the library. An empty one may only be a drive that is missing.
    pub fn tidy(&mut self, root: &Path, all: &[Recording]) {
        let before = self.opened.len();
        if !all.is_empty() {
            let here: HashSet<&Path> = all.iter().map(|recording| &*recording.path).collect();
            self.opened
                .retain(|path| !path.starts_with(root) || here.contains(&**path));
        }
        if self.opened.len() != before {
            self.save();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::Kind;

    #[test]
    fn files_are_new_until_opened() {
        let file = |path: &str, created: &str| Recording {
            path: path.into(),
            created: created.into(),
            ..Recording::sample("game", Kind::Replay)
        };
        let old = file(r"C:\v\game\old.mkv", "2026-01-01_00-00-00");
        let new = file(r"C:\v\game\new.mkv", "2026-01-03_00-00-00");
        let mut memory = Memory {
            since: "2026-01-02_00-00-00".into(),
            opened: [r"D:\other\a.mkv".into(), new.path.clone()].into(),
            ..Default::default()
        };
        assert!(!memory.is_new(&old) && !memory.is_new(&new));
        memory.opened.remove(&new.path);
        assert!(memory.is_new(&new));
        memory.opened.insert(new.path.clone());
        memory.opened.insert(r"C:\v\game\gone.mkv".into());
        let read: Memory = serde_json::from_str(&serde_json::to_string(&memory).unwrap()).unwrap();
        assert_eq!(read, memory);
        // In memory only: `tidy` saves what changed, so the test stays with what needs no change.
        memory.opened.remove(Path::new(r"C:\v\game\gone.mkv"));
        memory.tidy(Path::new(r"C:\v"), &[]);
        memory.tidy(Path::new(r"C:\v"), &[old, new]);
        assert_eq!(memory.opened.len(), 2);
    }
}
