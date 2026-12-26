#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlotState {
    Free,
    Writing,
    Ready,
    Reading,
    Faulted,
}

#[derive(Debug, Clone, Copy)]
struct Slot {
    state: SlotState,
    generation: u64,
    sequence: u64,
    timestamp_100ns: i64,
    timeouts: u8,
}

impl Slot {
    const fn empty() -> Self {
        Self {
            state: SlotState::Free,
            generation: 0,
            sequence: 0,
            timestamp_100ns: 0,
            timeouts: 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsumeOutcome {
    Released,
    Timeout,
    Abandoned,
    ReleaseFailed,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DrainReport {
    pub selected_sequence: Option<u64>,
    pub skipped: u32,
    pub timeouts: u32,
    pub faulted: bool,
}

#[derive(Debug)]
pub struct TwoSlotTracker {
    slots: [Slot; 2],
    max_timeouts: u8,
}

impl Default for TwoSlotTracker {
    fn default() -> Self {
        Self {
            slots: [Slot::empty(), Slot::empty()],
            max_timeouts: 3,
        }
    }
}

impl TwoSlotTracker {
    pub fn state(&self, slot: usize) -> SlotState {
        self.slots[slot].state
    }

    pub fn begin_write(&mut self, generation: u64) -> Option<usize> {
        let index = self
            .slots
            .iter()
            .position(|slot| slot.state == SlotState::Free)?;
        let slot = &mut self.slots[index];
        slot.state = SlotState::Writing;
        slot.generation = generation;
        slot.timeouts = 0;
        Some(index)
    }

    pub fn finish_write(&mut self, index: usize, sequence: u64, timestamp_100ns: i64) {
        let slot = &mut self.slots[index];
        assert_eq!(slot.state, SlotState::Writing);
        slot.sequence = sequence;
        slot.timestamp_100ns = timestamp_100ns;
        slot.state = SlotState::Ready;
    }

    /// Mirrors a producer-published slot at its own index; false if the slot is already tracked.
    pub fn mark_ready(
        &mut self,
        index: usize,
        generation: u64,
        sequence: u64,
        timestamp_100ns: i64,
    ) -> bool {
        let slot = &mut self.slots[index];
        if slot.state != SlotState::Free {
            return false;
        }
        slot.generation = generation;
        slot.timeouts = 0;
        slot.sequence = sequence;
        slot.timestamp_100ns = timestamp_100ns;
        slot.state = SlotState::Ready;
        true
    }

    pub fn abort_write(&mut self, index: usize) {
        let slot = &mut self.slots[index];
        assert_eq!(slot.state, SlotState::Writing);
        slot.state = SlotState::Free;
    }

    pub fn drain_ready(
        &mut self,
        mut consume: impl FnMut(usize, bool, u64, i64) -> ConsumeOutcome,
    ) -> DrainReport {
        let ready = [self.ready_metadata(0), self.ready_metadata(1)];
        let newest = ready
            .iter()
            .enumerate()
            .filter_map(|(index, metadata)| metadata.map(|(_, sequence, _)| (index, sequence)))
            .max_by_key(|(_, sequence)| *sequence)
            .map(|(index, _)| index);
        let mut report = DrainReport::default();

        for (index, metadata) in ready.into_iter().enumerate() {
            let Some((generation, sequence, timestamp)) = metadata else {
                continue;
            };
            let copy = newest == Some(index);
            self.slots[index].state = SlotState::Reading;
            match consume(index, copy, generation, timestamp) {
                ConsumeOutcome::Released => {
                    self.slots[index].state = SlotState::Free;
                    self.slots[index].timeouts = 0;
                    if copy {
                        report.selected_sequence = Some(sequence);
                    } else {
                        report.skipped += 1;
                    }
                }
                ConsumeOutcome::Timeout => {
                    self.slots[index].state = SlotState::Ready;
                    self.slots[index].timeouts += 1;
                    report.timeouts += 1;
                    if self.slots[index].timeouts >= self.max_timeouts {
                        self.fault();
                        report.faulted = true;
                        break;
                    }
                }
                ConsumeOutcome::Abandoned | ConsumeOutcome::ReleaseFailed => {
                    self.fault();
                    report.faulted = true;
                    break;
                }
            }
        }
        report
    }

    pub fn fault(&mut self) {
        for slot in &mut self.slots {
            slot.state = SlotState::Faulted;
        }
    }

    pub fn reset(&mut self) {
        self.slots = [Slot::empty(), Slot::empty()];
    }

    fn ready_metadata(&self, index: usize) -> Option<(u64, u64, i64)> {
        let slot = self.slots[index];
        (slot.state == SlotState::Ready).then_some((
            slot.generation,
            slot.sequence,
            slot.timestamp_100ns,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mark_ready_preserves_the_producer_slot_index() {
        let mut ring = TwoSlotTracker::default();
        assert!(ring.mark_ready(1, 7, 5, 50));
        assert!(!ring.mark_ready(1, 7, 6, 60));
        let mut seen = Vec::new();
        ring.drain_ready(|index, copy, _, timestamp| {
            seen.push((index, copy, timestamp));
            ConsumeOutcome::Released
        });
        assert_eq!(seen, [(1, true, 50)]);
        assert_eq!(ring.state(0), SlotState::Free);
    }

    #[test]
    fn full_ring_skips_older_slot_and_both_slots_cycle() {
        let mut ring = TwoSlotTracker::default();
        for sequence in [1, 2] {
            let slot = ring.begin_write(7).unwrap();
            ring.finish_write(slot, sequence, sequence as i64 * 16_667);
        }
        assert!(ring.begin_write(7).is_none());

        let mut copies = Vec::new();
        let report = ring.drain_ready(|slot, copy, _, _| {
            copies.push((slot, copy));
            ConsumeOutcome::Released
        });
        assert_eq!(report.selected_sequence, Some(2));
        assert_eq!(report.skipped, 1);
        assert_eq!(copies, vec![(0, false), (1, true)]);
        assert_eq!(ring.state(0), SlotState::Free);
        assert_eq!(ring.state(1), SlotState::Free);

        for sequence in [3, 4] {
            let slot = ring.begin_write(7).unwrap();
            ring.finish_write(slot, sequence, sequence as i64 * 16_667);
        }
        let report = ring.drain_ready(|_, _, _, _| ConsumeOutcome::Released);
        assert_eq!(report.selected_sequence, Some(4));
        assert_eq!(report.skipped, 1);
    }

    #[test]
    fn timeout_does_not_release_and_bounded_retry_faults() {
        let mut ring = TwoSlotTracker::default();
        let slot = ring.begin_write(1).unwrap();
        ring.finish_write(slot, 1, 0);
        for _ in 0..2 {
            let report = ring.drain_ready(|_, _, _, _| ConsumeOutcome::Timeout);
            assert_eq!(ring.state(slot), SlotState::Ready);
            assert!(!report.faulted);
        }
        assert!(
            ring.drain_ready(|_, _, _, _| ConsumeOutcome::Timeout)
                .faulted
        );
        assert_eq!(ring.state(slot), SlotState::Faulted);
    }

    #[test]
    fn abandoned_and_failed_release_fault_the_generation() {
        for outcome in [ConsumeOutcome::Abandoned, ConsumeOutcome::ReleaseFailed] {
            let mut ring = TwoSlotTracker::default();
            let slot = ring.begin_write(1).unwrap();
            ring.finish_write(slot, 1, 0);
            assert!(ring.drain_ready(|_, _, _, _| outcome).faulted);
            assert_eq!(ring.state(slot), SlotState::Faulted);
        }
    }
}
