#[derive(Debug, Clone)]
pub struct FramePacer {
    fps: u32,
    origin_100ns: i64,
    next_index: u64,
}

impl FramePacer {
    pub fn new(fps: u32, origin_100ns: i64) -> Self {
        assert!(fps > 0);
        Self {
            fps,
            origin_100ns,
            next_index: 0,
        }
    }

    pub fn deadline_100ns(&self, index: u64) -> i64 {
        let interval = (index as i128 * 10_000_000i128 + (self.fps as i128 / 2)) / self.fps as i128;
        self.origin_100ns.saturating_add(interval as i64)
    }

    pub fn select(&mut self, timestamp_100ns: i64) -> bool {
        if timestamp_100ns < self.origin_100ns {
            return false;
        }
        if timestamp_100ns < self.deadline_100ns(self.next_index) {
            return false;
        }
        let elapsed = timestamp_100ns - self.origin_100ns;
        let elapsed_index = ((elapsed as i128 * self.fps as i128) / 10_000_000i128) as u64 + 1;
        self.next_index = (self.next_index + 1).max(elapsed_index);
        true
    }

    /// Admits a captured frame into the nearest output slot and returns that slot's timestamp.
    /// Rounding (not flooring) keeps arrival jitter around a slot boundary from rejecting frames
    /// or skipping slots. Timestamps are unique, monotonic and within half an output interval of
    /// the capture time.
    pub fn select_grid(&mut self, timestamp_100ns: i64) -> Option<i64> {
        let elapsed = i128::from(timestamp_100ns) - i128::from(self.origin_100ns);
        if elapsed < 0 {
            return None;
        }
        let index = ((elapsed * i128::from(self.fps) + 5_000_000) / 10_000_000) as u64;
        if index < self.next_index {
            return None;
        }
        self.next_index = index + 1;
        Some(self.deadline_100ns(index))
    }

    pub fn reset(&mut self, origin_100ns: i64) {
        self.origin_100ns = origin_100ns;
        self.next_index = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn high_refresh_input_selects_rational_output_without_drift() {
        let mut pacer = FramePacer::new(60, 1_000_000);
        let mut selected = 0;
        for frame in 0..2400 {
            let timestamp = 1_000_000 + (frame as i128 * 10_000_000i128 / 240) as i64;
            selected += pacer.select(timestamp) as u32;
        }
        assert_eq!(selected, 600);
        assert_eq!(pacer.deadline_100ns(60), 11_000_000);
    }

    #[test]
    fn grid_timestamps_are_unique_monotonic_and_close_to_capture_time() {
        let mut pacer = FramePacer::new(60, 0);
        let mut previous = -1;
        let mut admitted = 0;
        // 240 Hz presents with ±1.5 ms jitter.
        for frame in 0..2400i64 {
            let jitter = [0, 15_000, -15_000, 7_000][(frame % 4) as usize];
            let timestamp = (frame * 10_000_000 / 240 + jitter).max(0);
            if let Some(grid) = pacer.select_grid(timestamp) {
                assert!(grid > previous);
                assert!((timestamp - grid).abs() <= 10_000_000 / 120 + 1);
                previous = grid;
                admitted += 1;
            }
        }
        assert!((598..=601).contains(&admitted));
    }

    #[test]
    fn source_at_output_rate_with_jitter_keeps_every_frame_in_consecutive_slots() {
        // The first frame anchors the grid, so later frames sit right on slot boundaries.
        let mut pacer = FramePacer::new(60, 0);
        let mut previous = None;
        for frame in 0..600i64 {
            let jitter = if frame % 2 == 0 { 0 } else { -3_000 };
            let timestamp = (frame * 10_000_000 / 60 + jitter).max(0);
            let grid = pacer.select_grid(timestamp).expect("frame rejected");
            if let Some(previous) = previous {
                assert!(grid - previous < 170_000, "gap before frame {frame}");
            }
            previous = Some(grid);
        }
    }

    #[test]
    fn late_frames_skip_due_slots_instead_of_accumulating_deltas() {
        let mut pacer = FramePacer::new(60, 0);
        assert!(pacer.select(0));
        assert!(!pacer.select(100_000));
        assert!(pacer.select(1_000_000));
        assert!(pacer.select(1_166_667));
    }
}
