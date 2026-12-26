use std::collections::HashMap;
use std::error::Error;
use std::fmt::{Display, Formatter};

use crate::replay::{EncodedPacket, PacketKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinError {
    BoundaryNotFound,
    BoundaryNotKeyframe,
    EmptyOngoing,
    NonContiguousSequence,
    InvalidTimestamp,
    CodecGenerationChanged,
}

impl Display for JoinError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        let message = match self {
            Self::BoundaryNotFound => "continuous boundary packet was not found",
            Self::BoundaryNotKeyframe => "continuous boundary is not a random-access keyframe",
            Self::EmptyOngoing => "continuous recording has no packets after the boundary",
            Self::NonContiguousSequence => {
                "packet sequences are not continuous at the recording join"
            }
            Self::InvalidTimestamp => "packet DTS values go backwards at the recording join",
            Self::CodecGenerationChanged => "codec configuration changed across the recording join",
        };
        formatter.write_str(message)
    }
}

impl Error for JoinError {}

pub fn split_at_idr(
    packets: &[EncodedPacket],
    boundary_sequence: u64,
) -> Result<(Vec<EncodedPacket>, Vec<EncodedPacket>), JoinError> {
    let boundary = packets
        .iter()
        .position(|packet| {
            packet.meta.kind == PacketKind::Video && packet.meta.sequence == boundary_sequence
        })
        .ok_or(JoinError::BoundaryNotFound)?;
    if !packets[boundary].meta.keyframe {
        return Err(JoinError::BoundaryNotKeyframe);
    }
    let prefix = packets[..boundary].to_vec();
    let ongoing = packets[boundary..].to_vec();
    validate_join(&prefix, &ongoing)?;
    Ok((prefix, ongoing))
}

pub fn validate_join(prefix: &[EncodedPacket], ongoing: &[EncodedPacket]) -> Result<(), JoinError> {
    if ongoing.is_empty() {
        return Err(JoinError::EmptyOngoing);
    }
    let first_video = ongoing
        .iter()
        .find(|packet| packet.meta.kind == PacketKind::Video)
        .ok_or(JoinError::EmptyOngoing)?;
    if !first_video.meta.keyframe {
        return Err(JoinError::BoundaryNotKeyframe);
    }
    if let Some(generation) = prefix.last().map(|packet| packet.meta.codec_generation) {
        if ongoing
            .iter()
            .any(|packet| packet.meta.codec_generation != generation)
        {
            return Err(JoinError::CodecGenerationChanged);
        }
    }

    let mut last_sequences: HashMap<(PacketKind, u16), u64> = HashMap::new();
    let mut last_dts: HashMap<(PacketKind, u16), i64> = HashMap::new();
    for packet in prefix.iter().chain(ongoing) {
        let key = (packet.meta.kind, packet.meta.track);
        if let Some(sequence) = last_sequences.get(&key) {
            if packet.meta.sequence != sequence.saturating_add(1) {
                return Err(JoinError::NonContiguousSequence);
            }
        }
        if let Some(dts) = last_dts.get(&key) {
            if packet.meta.dts < *dts {
                return Err(JoinError::InvalidTimestamp);
            }
        }
        last_sequences.insert(key, packet.meta.sequence);
        last_dts.insert(key, packet.meta.dts);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::PacketMeta;

    fn packet(
        kind: PacketKind,
        track: u16,
        sequence: u64,
        dts: i64,
        pts: i64,
        keyframe: bool,
    ) -> EncodedPacket {
        EncodedPacket::new(
            PacketMeta {
                kind,
                track,
                codec_generation: 3,
                sequence,
                pts,
                dts,
                duration: if kind == PacketKind::Video {
                    16_667
                } else {
                    21_333
                },
                keyframe,
                discontinuity: false,
            },
            vec![sequence as u8],
        )
    }

    fn valid_stream() -> Vec<EncodedPacket> {
        vec![
            packet(PacketKind::Video, 0, 0, 0, 16_667, true),
            packet(PacketKind::Audio, 1, 0, 0, 0, false),
            packet(PacketKind::Audio, 2, 0, 0, 0, false),
            packet(PacketKind::Video, 0, 1, 16_667, 0, false),
            packet(PacketKind::Audio, 1, 1, 21_333, 21_333, false),
            packet(PacketKind::Audio, 2, 1, 21_333, 21_333, false),
            packet(PacketKind::Video, 0, 2, 100_000, 116_667, true),
            packet(PacketKind::Audio, 1, 2, 100_000, 100_000, false),
            packet(PacketKind::Audio, 2, 2, 100_000, 100_000, false),
            packet(PacketKind::Video, 0, 3, 116_667, 100_000, false),
        ]
    }

    #[test]
    fn pre_roll_boundary_preserves_b_frames_vfr_and_audio_sequences() {
        let stream = valid_stream();
        let (prefix, ongoing) = split_at_idr(&stream, 2).unwrap();
        assert_eq!(prefix.len(), 6);
        assert_eq!(ongoing.len(), 4);
        assert!(ongoing[0].meta.keyframe);
        assert_eq!(prefix.last().unwrap().meta.kind, PacketKind::Audio);
        assert_eq!(ongoing[1].meta.kind, PacketKind::Audio);
        assert_eq!(ongoing[2].meta.sequence, 2);
        assert_eq!(ongoing[3].meta.pts, 100_000);
    }

    #[test]
    fn missing_or_duplicate_audio_packet_fails_join_validation() {
        let mut stream = valid_stream();
        stream.remove(5);
        assert_eq!(
            split_at_idr(&stream, 2).unwrap_err(),
            JoinError::NonContiguousSequence
        );

        let mut stream = valid_stream();
        stream.insert(6, packet(PacketKind::Audio, 2, 1, 21_333, 21_333, false));
        assert_eq!(
            split_at_idr(&stream, 2).unwrap_err(),
            JoinError::NonContiguousSequence
        );
    }

    #[test]
    fn codec_generation_change_rejects_lossless_join() {
        let mut stream = valid_stream();
        stream[6].meta.codec_generation = 4;
        assert_eq!(
            split_at_idr(&stream, 2).unwrap_err(),
            JoinError::CodecGenerationChanged
        );
    }
}
