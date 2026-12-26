use std::collections::{HashMap, HashSet, VecDeque};
use std::error::Error;
use std::fmt::{Display, Formatter};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub const DEFAULT_CHUNK_SIZE: usize = 1024 * 1024;
const RECORD_ACCOUNT: usize =
    std::mem::size_of::<PacketRecord>() + 3 * std::mem::size_of::<usize>();
const CHUNK_ACCOUNT: usize = std::mem::size_of::<Chunk>() + 2 * std::mem::size_of::<usize>();

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PacketKind {
    Video,
    Audio,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PacketMeta {
    pub kind: PacketKind,
    pub track: u16,
    pub codec_generation: u64,
    pub sequence: u64,
    pub pts: i64,
    pub dts: i64,
    pub duration: i64,
    pub keyframe: bool,
    pub discontinuity: bool,
}

#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub meta: PacketMeta,
    pub data: Arc<[u8]>,
}

impl EncodedPacket {
    pub fn new(meta: PacketMeta, data: impl Into<Arc<[u8]>>) -> Self {
        Self {
            meta,
            data: data.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReplayLimits {
    pub duration_us: i64,
    pub memory_bytes: usize,
    pub chunk_size: usize,
}

impl ReplayLimits {
    pub fn new(duration_seconds: u32, memory_bytes: usize) -> Self {
        Self {
            duration_us: i64::from(duration_seconds) * 1_000_000,
            memory_bytes,
            chunk_size: DEFAULT_CHUNK_SIZE,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReplayMemoryUsage {
    pub chunk_bytes: usize,
    pub descriptor_bytes: usize,
    pub codec_bytes: usize,
    pub total_bytes: usize,
    pub packet_count: usize,
    pub retained_us: i64,
    pub retention_gaps: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReplayError {
    EmptyPacket,
    PacketExceedsBudget,
    MissingInitialKeyframe,
    MemoryPressure,
    EmptyBuffer,
    SaveInProgress,
}

impl Display for ReplayError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::EmptyPacket => "encoded packet is empty",
            Self::PacketExceedsBudget => "encoded packet exceeds the replay memory budget",
            Self::MissingInitialKeyframe => "replay video must start at a keyframe",
            Self::MemoryPressure => "replay memory budget exhausted; retention was shortened",
            Self::EmptyBuffer => "replay buffer is empty",
            Self::SaveInProgress => "a replay save is already in progress",
        };
        formatter.write_str(message)
    }
}

impl Error for ReplayError {}

#[derive(Debug)]
struct PacketRecord {
    meta: PacketMeta,
    chunk_id: u64,
    offset: usize,
    len: usize,
}

#[derive(Debug)]
struct Chunk {
    id: u64,
    data: Vec<u8>,
    used: usize,
}

#[derive(Debug)]
pub struct PinnedPacket {
    record: Arc<PacketRecord>,
    chunk: Arc<Chunk>,
}

impl PinnedPacket {
    pub fn meta(&self) -> &PacketMeta {
        &self.record.meta
    }

    pub fn data(&self) -> &[u8] {
        &self.chunk.data[self.record.offset..self.record.offset + self.record.len]
    }
}

#[derive(Debug)]
pub struct ReplaySnapshot {
    packets: VecDeque<PinnedPacket>,
    save_active: Arc<AtomicBool>,
}

impl ReplaySnapshot {
    pub fn len(&self) -> usize {
        self.packets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    pub fn next_packet(&mut self) -> Option<PinnedPacket> {
        self.packets.pop_front()
    }
}

impl Drop for ReplaySnapshot {
    fn drop(&mut self) {
        self.save_active.store(false, Ordering::Release);
    }
}

#[derive(Debug)]
pub struct ReplayBuffer {
    limits: ReplayLimits,
    records: VecDeque<Arc<PacketRecord>>,
    chunks: HashMap<u64, Arc<Chunk>>,
    chunk_order: VecDeque<u64>,
    chunk_records: HashMap<u64, usize>,
    free_chunks: Vec<Arc<Chunk>>,
    current: Option<u64>,
    next_chunk_id: u64,
    chunk_bytes: usize,
    codec_configs: HashMap<u64, Arc<[u8]>>,
    codec_bytes: usize,
    newest_dts: Option<i64>,
    save_active: Arc<AtomicBool>,
    retention_gaps: u64,
}

impl ReplayBuffer {
    pub fn new(limits: ReplayLimits) -> Self {
        assert!(limits.duration_us > 0);
        assert!(limits.memory_bytes > 0);
        assert!(limits.chunk_size > 0);
        Self {
            limits,
            records: VecDeque::new(),
            chunks: HashMap::new(),
            chunk_order: VecDeque::new(),
            chunk_records: HashMap::new(),
            free_chunks: Vec::new(),
            current: None,
            next_chunk_id: 1,
            chunk_bytes: 0,
            codec_configs: HashMap::new(),
            codec_bytes: 0,
            newest_dts: None,
            save_active: Arc::new(AtomicBool::new(false)),
            retention_gaps: 0,
        }
    }

    pub fn memory_usage(&self) -> ReplayMemoryUsage {
        let first_dts = self
            .records
            .iter()
            .find_map(|record| (record.meta.kind == PacketKind::Video).then_some(record.meta.dts));
        ReplayMemoryUsage {
            chunk_bytes: self.chunk_bytes,
            descriptor_bytes: self.records.len() * RECORD_ACCOUNT,
            codec_bytes: self.codec_bytes,
            total_bytes: self.accounted_bytes(),
            packet_count: self.records.len(),
            retained_us: match (first_dts, self.newest_dts) {
                (Some(first), Some(newest)) => (newest - first).max(0),
                _ => 0,
            },
            retention_gaps: self.retention_gaps,
        }
    }

    pub fn save_in_progress(&self) -> bool {
        self.save_active.load(Ordering::Acquire)
    }

    pub fn set_codec_config(
        &mut self,
        generation: u64,
        data: Arc<[u8]>,
    ) -> Result<(), ReplayError> {
        let previous = self.codec_configs.insert(generation, data.clone());
        let previous_len = previous.as_ref().map_or(0, |old| old.len());
        if self.accounted_bytes() + data.len() > self.limits.memory_bytes + previous_len {
            match previous {
                Some(old) => {
                    self.codec_configs.insert(generation, old);
                }
                None => {
                    self.codec_configs.remove(&generation);
                }
            }
            return Err(ReplayError::MemoryPressure);
        }
        self.codec_bytes = self.codec_bytes + data.len() - previous_len;
        Ok(())
    }

    pub fn push(&mut self, packet: &EncodedPacket) -> Result<(), ReplayError> {
        if packet.data.is_empty() {
            return Err(ReplayError::EmptyPacket);
        }
        if packet.data.len() + RECORD_ACCOUNT + CHUNK_ACCOUNT > self.limits.memory_bytes {
            return Err(ReplayError::PacketExceedsBudget);
        }
        if packet.meta.kind == PacketKind::Video
            && !packet.meta.keyframe
            && !self
                .records
                .iter()
                .any(|record| record.meta.kind == PacketKind::Video && record.meta.keyframe)
        {
            return Err(ReplayError::MissingInitialKeyframe);
        }

        loop {
            let duration_exceeded = self.duration_exceeded(packet.meta.dts);
            if !duration_exceeded
                && self.accounted_bytes() + RECORD_ACCOUNT <= self.limits.memory_bytes
            {
                match self.write_packet(packet) {
                    Ok(record) => {
                        self.newest_dts = Some(
                            self.newest_dts
                                .map_or(packet.meta.dts, |dts| dts.max(packet.meta.dts)),
                        );
                        self.records.push_back(Arc::new(record));
                        self.discard_unused_configs();
                        return Ok(());
                    }
                    Err(()) if self.evict_for_incoming(&packet.meta) => continue,
                    Err(()) => break,
                }
            } else if self.evict_for_incoming(&packet.meta) {
                continue;
            } else {
                break;
            }
        }
        self.retention_gaps += 1;
        Err(ReplayError::MemoryPressure)
    }

    pub fn snapshot(&mut self) -> Result<ReplaySnapshot, ReplayError> {
        if self
            .save_active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(ReplayError::SaveInProgress);
        }
        if self.records.is_empty() {
            self.save_active.store(false, Ordering::Release);
            return Err(ReplayError::EmptyBuffer);
        }
        // The next write uses a new chunk so Arc::get_mut remains valid for live capture.
        self.current = None;
        let packets = self
            .records
            .iter()
            .map(|record| {
                let chunk = self
                    .chunks
                    .get(&record.chunk_id)
                    .expect("record chunk must remain alive")
                    .clone();
                PinnedPacket {
                    record: record.clone(),
                    chunk,
                }
            })
            .collect();
        Ok(ReplaySnapshot {
            packets,
            save_active: self.save_active.clone(),
        })
    }

    pub fn clear(&mut self) {
        self.records.clear();
        self.current = None;
        self.newest_dts = None;
        self.codec_configs.clear();
        self.codec_bytes = 0;
        let ids: Vec<u64> = self.chunk_records.keys().copied().collect();
        for id in ids {
            self.recycle_chunk(id);
        }
    }

    fn accounted_bytes(&self) -> usize {
        self.chunk_bytes
            + (self.chunks.len() + self.free_chunks.len()) * CHUNK_ACCOUNT
            + self.records.len() * RECORD_ACCOUNT
            + self.codec_bytes
    }

    fn duration_exceeded(&self, incoming_dts: i64) -> bool {
        let Some(first) = self
            .records
            .iter()
            .find_map(|record| (record.meta.kind == PacketKind::Video).then_some(record.meta.dts))
        else {
            return false;
        };
        incoming_dts.saturating_sub(first) > self.limits.duration_us
    }

    fn write_packet(&mut self, packet: &EncodedPacket) -> Result<PacketRecord, ()> {
        let needs_chunk = match self.current.and_then(|id| self.chunks.get(&id)) {
            Some(chunk) => chunk.data.len() - chunk.used < packet.data.len(),
            None => true,
        };
        if needs_chunk {
            self.allocate_chunk(packet.data.len())?;
        }
        let id = self.current.ok_or(())?;
        let chunk = self.chunks.get_mut(&id).ok_or(())?;
        let chunk = Arc::get_mut(chunk).ok_or(())?;
        let offset = chunk.used;
        chunk.data[offset..offset + packet.data.len()].copy_from_slice(&packet.data);
        chunk.used += packet.data.len();
        *self.chunk_records.entry(id).or_insert(0) += 1;
        Ok(PacketRecord {
            meta: packet.meta.clone(),
            chunk_id: id,
            offset,
            len: packet.data.len(),
        })
    }

    fn allocate_chunk(&mut self, packet_len: usize) -> Result<(), ()> {
        let required = self.limits.chunk_size.max(packet_len);
        if self.accounted_bytes() + RECORD_ACCOUNT > self.limits.memory_bytes {
            return Err(());
        }
        if let Some(index) = self
            .free_chunks
            .iter()
            .position(|chunk| chunk.data.len() >= required && Arc::strong_count(chunk) == 1)
        {
            let mut chunk = self.free_chunks.remove(index);
            let inner = Arc::get_mut(&mut chunk).expect("strong count was checked");
            inner.id = self.next_chunk_id;
            inner.used = 0;
            self.next_chunk_id += 1;
            self.current = Some(inner.id);
            self.chunk_order.push_back(inner.id);
            self.chunks.insert(inner.id, chunk);
            return Ok(());
        }
        if self.accounted_bytes() + required + CHUNK_ACCOUNT + RECORD_ACCOUNT
            > self.limits.memory_bytes
        {
            return Err(());
        }
        let id = self.next_chunk_id;
        self.next_chunk_id += 1;
        let chunk = Arc::new(Chunk {
            id,
            data: vec![0; required],
            used: 0,
        });
        self.chunk_bytes += required;
        self.current = Some(id);
        self.chunk_order.push_back(id);
        self.chunks.insert(id, chunk);
        Ok(())
    }

    fn evict_for_incoming(&mut self, incoming: &PacketMeta) -> bool {
        let mut keyframes = self
            .records
            .iter()
            .enumerate()
            .filter_map(|(index, record)| {
                (record.meta.kind == PacketKind::Video && record.meta.keyframe).then_some(index)
            });
        keyframes.next();
        if let Some(second_keyframe) = keyframes.next() {
            for _ in 0..second_keyframe {
                self.evict_front();
            }
            return true;
        }
        if incoming.kind == PacketKind::Video && incoming.keyframe && !self.records.is_empty() {
            let count = self.records.len();
            for _ in 0..count {
                self.evict_front();
            }
            return true;
        }
        false
    }

    fn evict_front(&mut self) {
        let Some(record) = self.records.pop_front() else {
            return;
        };
        let id = record.chunk_id;
        let remaining = self
            .chunk_records
            .get_mut(&id)
            .expect("active chunk must have a record count");
        *remaining -= 1;
        if *remaining == 0 {
            self.recycle_chunk(id);
        }
    }

    fn recycle_chunk(&mut self, id: u64) {
        self.chunk_records.remove(&id);
        if let Some(index) = self
            .chunk_order
            .iter()
            .position(|candidate| *candidate == id)
        {
            self.chunk_order.remove(index);
        }
        if self.current == Some(id) {
            self.current = None;
        }
        if let Some(chunk) = self.chunks.remove(&id) {
            self.free_chunks.push(chunk);
        }
    }

    fn discard_unused_configs(&mut self) {
        let used: HashSet<u64> = self
            .records
            .iter()
            .map(|record| record.meta.codec_generation)
            .collect();
        self.codec_configs.retain(|generation, data| {
            if used.contains(generation) {
                true
            } else {
                self.codec_bytes -= data.len();
                false
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(sequence: u64, dts: i64, keyframe: bool, bytes: usize) -> EncodedPacket {
        EncodedPacket::new(
            PacketMeta {
                kind: PacketKind::Video,
                track: 0,
                codec_generation: sequence / 4,
                sequence,
                pts: dts,
                dts,
                duration: 16_667,
                keyframe,
                discontinuity: false,
            },
            vec![sequence as u8; bytes],
        )
    }

    fn audio(sequence: u64, dts: i64) -> EncodedPacket {
        EncodedPacket::new(
            PacketMeta {
                kind: PacketKind::Audio,
                track: 1,
                codec_generation: 0,
                sequence,
                pts: dts,
                dts,
                duration: 21_333,
                keyframe: false,
                discontinuity: false,
            },
            vec![0x55; 12],
        )
    }

    fn limits(memory_bytes: usize) -> ReplayLimits {
        ReplayLimits {
            duration_us: 1_000_000,
            memory_bytes,
            chunk_size: 128,
        }
    }

    #[test]
    fn duration_eviction_starts_at_the_next_gop_and_preserves_timing() {
        let mut buffer = ReplayBuffer::new(ReplayLimits {
            duration_us: 50_000,
            ..limits(64 * 1024)
        });
        buffer.set_codec_config(0, Arc::from([1, 2, 3])).unwrap();
        buffer.push(&packet(0, 0, true, 40)).unwrap();
        buffer.push(&audio(0, 0)).unwrap();
        buffer.push(&packet(1, 16_667, false, 40)).unwrap();
        buffer.push(&packet(2, 50_000, true, 40)).unwrap();
        buffer.push(&packet(3, 66_667, false, 40)).unwrap();
        buffer.push(&packet(4, 100_000, true, 40)).unwrap();

        let mut snapshot = buffer.snapshot().unwrap();
        let first = snapshot.next_packet().unwrap();
        assert_eq!(first.meta().sequence, 2);
        assert!(first.meta().keyframe);
        assert_eq!(buffer.memory_usage().retained_us, 50_000);
    }

    #[test]
    fn memory_cap_is_enforced_and_chunks_are_reused() {
        let mut buffer = ReplayBuffer::new(limits(4096));
        for sequence in 0..100 {
            let result = buffer.push(&packet(
                sequence,
                sequence as i64 * 16_667,
                sequence % 4 == 0,
                80,
            ));
            if result == Err(ReplayError::MemoryPressure) {
                continue;
            }
            result.unwrap();
            assert!(buffer.memory_usage().total_bytes <= 4096);
        }
        let high_water = buffer.memory_usage().chunk_bytes;
        for sequence in 100..200 {
            let _ = buffer.push(&packet(
                sequence,
                sequence as i64 * 16_667,
                sequence % 4 == 0,
                80,
            ));
            assert!(buffer.memory_usage().total_bytes <= 4096);
        }
        assert!(buffer.memory_usage().chunk_bytes <= high_water);
        let snapshot = buffer.snapshot().unwrap();
        assert!(snapshot.packets.front().unwrap().meta().keyframe);
    }

    #[test]
    fn snapshot_survives_eviction_and_only_one_save_is_allowed() {
        let mut buffer = ReplayBuffer::new(limits(8192));
        buffer.push(&packet(9, 0, true, 64)).unwrap();
        buffer.push(&audio(1, 0)).unwrap();
        let mut saved = buffer.snapshot().unwrap();
        assert_eq!(buffer.snapshot().unwrap_err(), ReplayError::SaveInProgress);
        buffer.clear();
        assert_eq!(saved.next_packet().unwrap().data(), vec![9; 64]);
        assert_eq!(saved.next_packet().unwrap().data(), vec![0x55; 12]);
        assert!(saved.next_packet().is_none());
        drop(saved);
        assert!(!buffer.save_in_progress());
    }

    #[test]
    fn replay_pressure_does_not_consume_continuous_packet_storage() {
        let mut buffer = ReplayBuffer::new(limits(512));
        let continuous = packet(0, 0, true, 400);
        let _ = buffer.push(&continuous);
        for sequence in 1..20 {
            let next = packet(sequence, sequence as i64 * 16_667, sequence % 4 == 0, 400);
            let continuous_reference = next.clone();
            let _ = buffer.push(&next);
            assert_eq!(continuous_reference.data.len(), 400);
        }
        assert_eq!(&continuous.data[..], &[0u8; 400][..]);
    }

    #[test]
    fn rejects_non_keyframe_video_start_and_oversized_packets() {
        let mut buffer = ReplayBuffer::new(limits(512));
        assert_eq!(
            buffer.push(&packet(0, 0, false, 10)),
            Err(ReplayError::MissingInitialKeyframe)
        );
        assert_eq!(
            buffer.push(&packet(0, 0, true, 1024)),
            Err(ReplayError::PacketExceedsBudget)
        );
    }
}
