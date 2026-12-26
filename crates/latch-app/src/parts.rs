//! The parts of a recording that are marked in the player's editing mode (ARCHITECTURE s8).

use serde::{Deserialize, Serialize};

use crate::plan::Choices;
use crate::trim::SECOND;

/// First and last picture in microseconds, both included. An open end reaches to the neighbouring part
/// or the end of the recording.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Part {
    first: Option<i64>,
    last: Option<i64>,
    /// Of its own file, if the user gave it one.
    pub name: Option<String>,
    /// How its own file is saved, if that is chosen for every part.
    pub choices: Option<Choices>,
}

impl Part {
    fn new(first: Option<i64>, last: Option<i64>) -> Self {
        Self {
            first,
            last,
            ..Self::default()
        }
    }
}

#[derive(Debug, Default)]
pub struct Parts {
    /// In the order of the recording.
    marks: Vec<Part>,
    pub selected: usize,
    pub duration: i64,
    /// How long one picture is shown.
    pub interval: i64,
}

impl Parts {
    pub fn new(duration: i64, interval: i64) -> Self {
        Self {
            duration,
            interval: interval.max(1),
            ..Self::default()
        }
    }

    /// Takes over the parts of a project; marks that do not fit the recording are opened or moved.
    pub fn restore(&mut self, marks: &[Part], selected: usize) {
        self.marks = marks.to_vec();
        for part in &mut self.marks {
            let fit = |time: i64| time.clamp(0, self.duration.max(0));
            (part.first, part.last) = (part.first.map(fit), part.last.map(fit));
            if part.first > part.last {
                part.last = None;
            }
        }
        self.select(selected);
        self.sort();
    }

    pub fn len(&self) -> usize {
        self.marks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.marks.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = &Part> {
        self.marks.iter()
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut Part> {
        self.marks.iter_mut()
    }

    pub fn ranges(&self) -> Vec<(i64, i64)> {
        (0..self.len()).map(|index| self.range(index)).collect()
    }

    pub fn current(&self) -> Option<(i64, i64)> {
        (self.selected < self.len()).then(|| self.range(self.selected))
    }

    fn range(&self, index: usize) -> (i64, i64) {
        let others = || {
            let others = self.marks.iter().enumerate();
            others.filter(move |(other, _)| *other != index)
        };
        let Part { first, last, .. } = self.marks[index];
        let before = |limit: i64| {
            let ends = others().filter_map(|(_, part)| part.last);
            let end = ends.filter(|end| *end < limit).max();
            end.map_or(0, |end| (end + self.interval).min(limit))
        };
        let after = |limit: i64| {
            let starts = others().filter_map(|(_, part)| part.first);
            let start = starts.filter(|start| *start > limit).min();
            start.map_or(self.duration, |start| (start - self.interval).max(limit))
        };
        (
            first.unwrap_or_else(|| before(last.unwrap_or(self.duration))),
            last.unwrap_or_else(|| after(first.unwrap_or(0))),
        )
    }

    fn sort(&mut self) {
        let ranges = self.ranges();
        let mut order: Vec<usize> = (0..self.len()).collect();
        order.sort_by_key(|index| ranges[*index]);
        self.marks = order
            .iter()
            .map(|index| self.marks[*index].clone())
            .collect();
        let selected = order.iter().position(|index| *index == self.selected);
        self.selected = selected.unwrap_or(0);
    }

    /// Marks the start or the end of the selected part; the first mark makes one. A mark beyond the
    /// other end opens that end.
    pub fn mark(&mut self, end: bool, at: i64) {
        if self.is_empty() {
            self.marks.push(Part::default());
            self.selected = 0;
        }
        let Part { first, last, .. } = &mut self.marks[self.selected];
        if end {
            *last = Some(at);
            *first = first.filter(|first| *first <= at);
        } else {
            *first = Some(at);
            *last = last.filter(|last| *last >= at);
        }
        self.sort();
    }

    /// Moves the start or the end of the selected part, at most to its other end.
    pub fn drag(&mut self, end: bool, at: i64) -> Option<i64> {
        let (first, last) = self.current()?;
        let at = match end {
            true => at.clamp(first, self.duration.max(first)),
            false => at.clamp(0, last),
        };
        let marks = &mut self.marks[self.selected];
        match end {
            true => marks.last = Some(at),
            false => marks.first = Some(at),
        }
        self.sort();
        Some(at)
    }

    /// The part at this time; of several, the selected one or else the first.
    fn at(&self, time: i64) -> Option<usize> {
        let inside = |index: &usize| {
            let (first, last) = self.range(*index);
            (first..=last).contains(&time)
        };
        let selected = Some(self.selected).filter(|index| *index < self.len());
        selected.into_iter().chain(0..self.len()).find(inside)
    }

    /// Selects the part at this time, if there is one.
    pub fn select_at(&mut self, time: i64) {
        self.selected = self.at(time).unwrap_or(self.selected);
    }

    pub fn select(&mut self, index: usize) {
        self.selected = index.min(self.len().saturating_sub(1));
    }

    /// Whether a part can be split here.
    pub fn splits(&self, at: i64) -> bool {
        self.at(at).is_some_and(|index| self.range(index).0 < at)
    }

    /// The end of a part closest to this time and not further away: twice its part, plus one for its last
    /// picture. The selected part goes first.
    pub fn edge(&self, at: i64, within: i64) -> Option<usize> {
        let ranges = self.ranges().into_iter().enumerate();
        let edges = ranges.flat_map(|(index, (first, last))| {
            let other = index != self.selected;
            [(first, 2 * index), (last, 2 * index + 1)].map(|(time, edge)| (other, time, edge))
        });
        edges
            .map(|(other, time, edge)| (other, (time - at).abs(), edge))
            .filter(|(_, distance, _)| *distance <= within)
            .min_by_key(|(other, distance, _)| (*other, *distance))
            .map(|(_, _, edge)| edge)
    }

    /// Starts another part at this picture. `false` inside a part.
    pub fn add(&mut self, at: i64) -> bool {
        if self.at(at).is_some() {
            return false;
        }
        self.marks.push(Part::new(Some(at), None));
        self.selected = self.len() - 1;
        self.sort();
        true
    }

    /// Divides the part at this picture, which becomes the first of the second half. Without parts the
    /// whole recording is divided. `false` if there is nothing before it.
    pub fn split(&mut self, at: i64) -> bool {
        let whole = self.is_empty();
        if whole {
            let all = Part::new(Some(0), Some(self.duration));
            self.marks.push(all);
            self.selected = 0;
        }
        let part = self.at(at).filter(|index| self.range(*index).0 < at);
        let Some(index) = part else {
            if whole {
                self.marks.clear();
            }
            return false;
        };
        let (first, last) = self.range(index);
        let half = &mut self.marks[index];
        (half.first, half.last) = (Some(first), Some((at - self.interval).max(first)));
        let mut other = Part::new(Some(at), Some(last));
        other.choices = half.choices.clone();
        self.marks.insert(index + 1, other);
        self.selected = index + 1;
        self.sort();
        true
    }

    pub fn remove(&mut self, index: usize) {
        if index < self.len() {
            self.marks.remove(index);
            self.select(self.selected - usize::from(index < self.selected));
        }
    }

    /// Seconds of all parts together.
    pub fn seconds(&self) -> f64 {
        let lengths = self.ranges().into_iter().map(|(first, last)| last - first);
        lengths.sum::<i64>() as f64 / SECOND as f64
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts() -> Parts {
        Parts::new(1000, 10)
    }

    #[test]
    fn one_part_reaches_to_the_ends_until_both_are_marked() {
        let mut parts = parts();
        parts.mark(false, 200);
        assert_eq!(parts.ranges(), [(200, 1000)]);
        parts.mark(true, 500);
        assert_eq!(parts.ranges(), [(200, 500)]);
        // A start behind the end opens the end.
        parts.mark(false, 600);
        assert_eq!(parts.ranges(), [(600, 1000)]);
        parts.mark(true, 100);
        assert_eq!(parts.ranges(), [(0, 100)]);
    }

    #[test]
    fn more_parts_stay_in_order_and_open_ends_stop_at_the_next() {
        let mut parts = parts();
        parts.mark(false, 500);
        parts.mark(true, 700);
        assert!(!parts.add(600), "inside a part");
        assert!(parts.add(100));
        assert_eq!(parts.selected, 0);
        assert_eq!(parts.ranges(), [(100, 490), (500, 700)]);
        parts.mark(true, 200);
        assert!(parts.add(800));
        assert_eq!(parts.selected, 2);
        assert_eq!(parts.ranges(), [(100, 200), (500, 700), (800, 1000)]);
        // Past its neighbours: it is still the selected one.
        parts.mark(false, 300);
        assert_eq!(parts.current(), Some((300, 490)));
        assert_eq!(parts.selected, 1);
        parts.remove(parts.selected);
        assert_eq!(parts.ranges(), [(100, 200), (500, 700)]);
        parts.select_at(150);
        assert_eq!(parts.selected, 0);
        parts.select_at(300);
        assert_eq!(parts.selected, 0);
        parts.remove(parts.selected);
        parts.remove(parts.selected);
        parts.remove(parts.selected);
        assert!(parts.is_empty() && parts.current().is_none());
    }

    #[test]
    fn restored_parts_fit_the_recording() {
        let mut parts = parts();
        let part = |first, last| Part::new(first, last);
        let marks = [
            part(Some(600), Some(5000)),
            part(Some(300), Some(200)),
            part(None, Some(100)),
        ];
        parts.restore(&marks, 0);
        assert_eq!(parts.ranges(), [(0, 100), (300, 590), (600, 1000)]);
        assert_eq!(parts.selected, 2);
        parts.restore(&marks[..1], 9);
        assert_eq!(parts.current(), Some((600, 1000)));
        parts.restore(&[], 3);
        assert!(parts.current().is_none());
    }

    #[test]
    fn halves_of_a_split_part_follow_each_other() {
        let mut parts = parts();
        assert!(!parts.split(0));
        assert!(parts.is_empty());
        assert!(parts.split(400));
        assert_eq!(parts.ranges(), [(0, 390), (400, 1000)]);
        assert_eq!(parts.selected, 1);
        assert!(parts.split(700));
        assert_eq!(parts.ranges(), [(0, 390), (400, 690), (700, 1000)]);
        assert!(!parts.split(700));
        assert!(parts.split(200), "not the selected one");
        assert_eq!(parts.len(), 4);
        assert_eq!(parts.current(), Some((200, 390)));
        assert!(parts.splits(300) && !parts.splits(200));
    }

    #[test]
    fn the_closest_end_is_found_and_the_selected_part_goes_first() {
        let mut parts = parts();
        assert_eq!(parts.edge(0, 1000), None);
        parts.split(400);
        assert_eq!(parts.edge(395, 20), Some(2));
        parts.select(0);
        assert_eq!(parts.edge(396, 20), Some(1));
        assert_eq!(parts.edge(990, 20), Some(3));
        assert_eq!(parts.edge(200, 20), None);
    }

    #[test]
    fn a_dragged_end_stops_at_the_other_one_and_at_the_recording() {
        let mut parts = parts();
        assert_eq!(parts.drag(true, 5), None);
        parts.mark(false, 200);
        parts.mark(true, 500);
        assert_eq!(parts.drag(false, 900), Some(500));
        assert_eq!(parts.drag(false, -5), Some(0));
        assert_eq!(parts.drag(true, 5000), Some(1000));
        assert_eq!(parts.drag(true, -5), Some(0));
        assert_eq!(parts.ranges(), [(0, 0)]);
    }
}
