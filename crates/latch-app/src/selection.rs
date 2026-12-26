//! Which files of the library are selected. A plain selection is made with Ctrl or Shift, and the next
//! click without them only ends it. The Select button ticks files instead, until it is done.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Default)]
pub struct Selection {
    pub ticking: bool,
    files: HashSet<PathBuf>,
    /// Where a range begins.
    last: Option<PathBuf>,
}

impl Selection {
    pub fn has(&self, path: &Path) -> bool {
        self.files.contains(path)
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn tick(&mut self, on: bool) {
        match on {
            true => self.ticking = true,
            false => self.clear(),
        }
    }

    pub fn all(&mut self, shown: &[&Path]) {
        self.files = shown.iter().map(|path| path.to_path_buf()).collect();
    }

    /// A click on a file. True if it is to be opened.
    pub fn click(&mut self, shown: &[&Path], path: &Path, ctrl: bool, shift: bool) -> bool {
        let place = |path: &Path| shown.iter().position(|other| *other == path);
        if shift {
            let here = place(path);
            let last = self.last.as_deref().and_then(place);
            if last.is_none() {
                self.last = Some(path.to_owned());
            }
            if !self.ticking && !ctrl {
                self.files.clear();
            }
            if let Some(here) = here {
                let last = last.unwrap_or(here);
                let range = &shown[here.min(last)..=here.max(last)];
                self.files
                    .extend(range.iter().map(|path| path.to_path_buf()));
            }
        } else if self.ticking || ctrl {
            self.last = Some(path.to_owned());
            if !self.files.remove(path) {
                self.files.insert(path.to_owned());
            }
        } else if self.is_empty() {
            return true;
        } else {
            self.clear();
        }
        false
    }

    /// A plain selection only ever has files that are shown; ticks stay through a search or filter.
    pub fn keep(&mut self, shown: &[&Path], exists: impl Fn(&Path) -> bool) {
        if self.is_empty() {
            return;
        }
        if self.ticking {
            self.files.retain(|path| exists(path));
        } else {
            let shown: HashSet<&Path> = shown.iter().copied().collect();
            self.files.retain(|path| shown.contains(&**path));
        }
    }

    pub fn renamed(&mut self, from: &Path, to: &Path) {
        if self.files.remove(from) {
            self.files.insert(to.to_owned());
        }
        if self.last.as_deref() == Some(from) {
            self.last = Some(to.to_owned());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shown() -> Vec<&'static Path> {
        ["a", "b", "c", "d", "e"].map(Path::new).to_vec()
    }

    fn selected(selection: &Selection) -> String {
        let shown = shown().into_iter().filter(|path| selection.has(path));
        shown.map(|path| path.to_str().unwrap()).collect()
    }

    #[test]
    fn a_click_without_keys_ends_the_selection_and_the_next_one_opens() {
        let mut selection = Selection::default();
        let mut click = |path: &str, ctrl, shift| {
            let open = selection.click(&shown(), Path::new(path), ctrl, shift);
            (selected(&selection), open)
        };
        assert_eq!(click("b", false, false), ("".into(), true));
        assert_eq!(click("b", true, false), ("b".into(), false));
        assert_eq!(click("d", false, true), ("bcd".into(), false));
        assert_eq!(click("a", false, true), ("ab".into(), false));
        assert_eq!(click("d", true, false), ("abd".into(), false));
        assert_eq!(click("e", true, true), ("abde".into(), false));
        assert_eq!(click("a", true, false), ("bde".into(), false));
        assert_eq!(click("c", false, false), ("".into(), false));
        assert_eq!(click("c", false, false), ("".into(), true));
        assert_eq!(click("c", false, true), ("c".into(), false));
    }

    #[test]
    fn ticking_takes_clicks_until_it_is_done() {
        let mut selection = Selection::default();
        selection.tick(true);
        for path in ["a", "d", "a"] {
            assert!(!selection.click(&shown(), Path::new(path), false, false));
        }
        assert_eq!(selected(&selection), "d");
        selection.click(&shown(), Path::new("b"), false, true);
        assert_eq!(selected(&selection), "abd");
        selection.tick(false);
        assert!(selection.is_empty() && !selection.ticking);
    }

    #[test]
    fn hidden_files_leave_a_plain_selection_but_keep_their_ticks() {
        let mut selection = Selection::default();
        selection.all(&shown());
        selection.keep(&shown()[..2], |_| true);
        assert_eq!(selected(&selection), "ab");
        selection.tick(true);
        selection.keep(&[], |path| path == Path::new("b"));
        assert_eq!(selected(&selection), "b");
        selection.renamed(Path::new("b"), Path::new("c"));
        assert_eq!(selected(&selection), "c");
    }
}
