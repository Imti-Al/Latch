//! How loud each audio track of the open recording is in the files saved from it (ARCHITECTURE s8).

use serde::{Deserialize, Serialize};

/// The loudest a track can be made: 200 %.
const MOST: f32 = 2.0;
/// Where a level starts again from nothing, so that all tracks can be scaled together.
const LEAST: f32 = 0.05;
/// A dragged level this close to 100 % is meant to be 100 %.
const NEAR: f32 = 0.05;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Level {
    level: f32,
    muted: bool,
}

impl Level {
    /// The track is heard as it was recorded.
    pub fn is_plain(&self) -> bool {
        !self.muted && (self.level - 1.0).abs() < 0.001
    }
}

#[derive(Debug, Clone, Default)]
pub struct Levels {
    tracks: Vec<Level>,
    /// One lane for all tracks. Only the view: their levels keep the difference between them.
    pub combined: bool,
    /// The levels when a drag began.
    before: Vec<Level>,
}

impl Levels {
    pub fn new(tracks: usize) -> Self {
        let level = Level {
            level: 1.0,
            muted: false,
        };
        Self {
            tracks: vec![level; tracks],
            ..Self::default()
        }
    }

    pub fn kept(&self) -> Vec<Level> {
        self.tracks.clone()
    }

    /// Takes over the levels of a project, if they are for as many tracks.
    pub fn restore(&mut self, kept: &[Level], combined: bool) {
        if kept.len() == self.tracks.len() {
            self.tracks = kept.to_vec();
            for track in &mut self.tracks {
                track.level = track.level.clamp(0.0, MOST);
            }
            self.combined = combined && kept.len() > 1;
        }
    }

    /// The tracks that each lane shows.
    pub fn lanes(&self) -> Vec<Vec<usize>> {
        let all = 0..self.tracks.len();
        match self.combined {
            true => vec![all.collect()],
            false => all.map(|track| vec![track]).collect(),
        }
    }

    fn lane(&mut self, lane: usize) -> impl Iterator<Item = &mut Level> {
        let combined = self.combined;
        let tracks = self.tracks.iter_mut().enumerate();
        tracks
            .filter(move |(track, _)| combined || *track == lane)
            .map(|(_, level)| level)
    }

    /// Of every track, 0 for a muted one.
    pub fn saved(&self) -> Vec<f32> {
        let level = |track: &Level| match track.level {
            _ if track.muted => 0.0,
            // Combined tracks are multiplied, which may miss it by a rounding error.
            level if (level - 1.0).abs() < 0.001 => 1.0,
            level => level,
        };
        self.tracks.iter().map(level).collect()
    }

    /// Changes a lane by a share of 100 % and makes it heard again.
    pub fn change(&mut self, lane: usize, by: f32) {
        let loudest = self.lane(lane).fold(0.0, |most, t| t.level.max(most));
        self.set(lane, loudest, loudest + by);
    }

    fn set(&mut self, lane: usize, loudest: f32, wanted: f32) {
        let several = self.lane(lane).count() > 1;
        // A track that was muted alone stays so in a lane with others.
        let muted = self.is_muted(lane);
        for track in self.lane(lane) {
            track.muted &= !muted;
            track.level = if !several {
                (wanted.clamp(0.0, MOST) * 100.0).round() / 100.0
            } else if loudest > 0.0 {
                track.level * (wanted.clamp(LEAST, MOST) / loudest)
            } else {
                LEAST
            };
        }
    }

    pub fn grab(&mut self) {
        self.before = self.tracks.clone();
    }

    /// Changes a lane by this much since `grab`.
    pub fn drag(&mut self, lane: usize, by: f32) {
        if self.before.len() != self.tracks.len() {
            return;
        }
        self.tracks = self.before.clone();
        let loudest = self.lane(lane).fold(0.0, |most, t| t.level.max(most));
        let wanted = loudest + by;
        let near = (wanted - 1.0).abs() < NEAR;
        self.set(lane, loudest, if near { 1.0 } else { wanted });
    }

    pub fn reset(&mut self, lane: usize) {
        for track in self.lane(lane) {
            (track.level, track.muted) = (1.0, false);
        }
    }

    /// Mutes a lane, or makes it heard again if all of it is muted.
    pub fn mute(&mut self, lane: usize) {
        let muted = !self.is_muted(lane);
        self.lane(lane).for_each(|track| track.muted = muted);
    }

    pub fn is_muted(&mut self, lane: usize) -> bool {
        self.lane(lane).all(|track| track.muted)
    }

    /// In percent, one value for each different level.
    pub fn percent(&mut self, lane: usize) -> Vec<i32> {
        let muted = self.is_muted(lane);
        let percent = |track: &mut Level| match track.muted && !muted {
            true => 0,
            false => (track.level * 100.0).round() as i32,
        };
        let mut all: Vec<_> = self.lane(lane).map(percent).collect();
        if all.iter().all(|percent| *percent == all[0]) {
            all.truncate(1);
        }
        all
    }

    pub fn label(&mut self, lane: usize) -> String {
        if self.is_muted(lane) {
            return "Muted".into();
        }
        let percent = self.percent(lane);
        let percent: Vec<_> = percent.iter().map(i32::to_string).collect();
        percent.join(" / ") + " %"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_track_is_changed_alone_and_within_bounds() {
        let mut levels = Levels::new(2);
        levels.change(1, 0.05);
        assert_eq!(levels.saved(), [1.0, 1.05]);
        assert_eq!(levels.label(1), "105 %");
        levels.change(1, 5.0);
        assert_eq!(levels.saved(), [1.0, 2.0]);
        levels.change(1, -5.0);
        assert_eq!(levels.saved(), [1.0, 0.0]);
        levels.reset(1);
        levels.mute(0);
        assert_eq!(levels.saved(), [0.0, 1.0]);
        assert_eq!(levels.label(0), "Muted");
        // Changing it makes it heard, from the level it had.
        levels.change(0, -0.1);
        assert_eq!(levels.saved(), [0.9, 1.0]);
    }

    #[test]
    fn together_the_tracks_keep_their_difference() {
        let mut levels = Levels::new(2);
        levels.change(1, -0.5);
        levels.combined = true;
        assert_eq!(levels.lanes(), [[0, 1]]);
        assert_eq!(levels.label(0), "100 / 50 %");
        levels.change(0, 0.5);
        assert_eq!(levels.saved(), [1.5, 0.75]);
        levels.change(0, 9.0);
        assert_eq!(levels.saved(), [2.0, 1.0]);
        levels.change(0, -9.0);
        assert_eq!(levels.saved(), [0.05, 0.025]);
        levels.reset(0);
        assert_eq!(levels.label(0), "100 %");
        levels.change(0, 0.05);
        levels.change(0, -0.05);
        assert_eq!(levels.saved(), [1.0, 1.0]);
        levels.mute(0);
        assert_eq!(levels.saved(), [0.0, 0.0]);
        // One that was muted alone stays so.
        levels.combined = false;
        levels.mute(0);
        levels.combined = true;
        levels.change(0, 0.5);
        assert_eq!(levels.saved(), [1.5, 0.0]);
        assert_eq!(levels.label(0), "150 / 0 %");
    }

    #[test]
    fn a_drag_starts_from_the_level_it_found_and_stops_at_100() {
        let mut levels = Levels::new(1);
        levels.change(0, 0.5);
        levels.grab();
        levels.drag(0, 0.2);
        levels.drag(0, 0.3);
        assert_eq!(levels.saved(), [1.8]);
        levels.drag(0, -0.47);
        assert_eq!(levels.saved(), [1.0]);
    }
}
