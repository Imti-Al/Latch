//! What the info dialog tells about a file. Read from the file's headers; nothing is decoded.

use std::io::Read;
use std::path::Path;
use std::time::Duration;

use ffmpeg_next::media;

use crate::folders;
use crate::library::{Kind, Recording, duration_label, size_label};
use crate::player::track_title;
use crate::preview::open_shared;
use crate::tonemap::is_hdr;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Details {
    /// Width and height.
    pub picture: Option<(u32, u32)>,
    /// Pictures per second.
    pub rate: Option<f64>,
    pub video: Option<String>,
    /// Average bits per second of the pictures if known, else of the whole file.
    pub video_bits: Option<u64>,
    /// The name of every audio track.
    pub sound: Vec<String>,
    pub length: Option<Duration>,
}

/// Empty where the file does not tell. Reads the disk; call it off the UI thread.
pub fn details(path: &Path) -> Details {
    let png = path
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("png"));
    if png {
        return Details {
            picture: png_size(path),
            ..Details::default()
        };
    }
    video(path).unwrap_or_default()
}

/// From the first chunk; FFmpeg would read `%` in the name of a picture as a pattern.
fn png_size(path: &Path) -> Option<(u32, u32)> {
    let mut head = [0; 24];
    std::fs::File::open(path).ok()?.read_exact(&mut head).ok()?;
    let number = |at: usize| u32::from_be_bytes([0, 1, 2, 3].map(|byte| head[at + byte]));
    (head.starts_with(b"\x89PNG\r\n\x1a\n") && &head[12..16] == b"IHDR")
        .then(|| (number(16), number(20)))
}

fn video(path: &Path) -> Option<Details> {
    let input = open_shared(path).ok()?;
    let length = u64::try_from(input.duration()).ok().filter(|&us| us > 0);
    let mut details = Details {
        length: length.map(Duration::from_micros),
        ..Details::default()
    };
    if let Some(stream) = input.streams().best(media::Type::Video) {
        let parameters = stream.parameters();
        // Safety: the parameters live as long as `input`.
        let (width, height, stream_bits) = unsafe {
            let raw = &*parameters.as_ptr();
            (raw.width, raw.height, raw.bit_rate)
        };
        if width > 0 && height > 0 {
            details.picture = Some((width as u32, height as u32));
        }
        let rate = stream.avg_frame_rate();
        if rate.numerator() > 0 && rate.denominator() > 0 {
            details.rate = Some(f64::from(rate.numerator()) / f64::from(rate.denominator()));
        }
        let mut video = match parameters.id().name() {
            "h264" => "H.264".into(),
            "hevc" => "HEVC".into(),
            "av1" => "AV1".into(),
            other => other.to_ascii_uppercase(),
        };
        if is_hdr(&parameters) {
            video.push_str(", HDR");
        }
        details.video = Some(video);
        // MP4 counts the bytes of the track. In other files this field can be the encoder's limit.
        let counted = match input.format().name().contains("mp4") {
            true => u64::try_from(stream_bits).ok(),
            false => stream
                .metadata()
                .get("BPS")
                .and_then(|bits| bits.parse().ok()),
        };
        details.video_bits = counted.filter(|&bits| bits > 0).or_else(|| {
            u64::try_from(input.bit_rate())
                .ok()
                .filter(|&bits| bits > 0)
        });
    }
    let audio = input
        .streams()
        .filter(|stream| stream.parameters().medium() == media::Type::Audio);
    details.sound = audio
        .enumerate()
        .map(|(index, stream)| track_name(&track_title(&stream), index))
        .collect();
    Some(details)
}

/// What the dialog calls an audio track; files without titles have their tracks numbered.
fn track_name(title: &str, index: usize) -> String {
    match title {
        "" => format!("Track {}", index + 1),
        "Mixed" => "One mixed track".into(),
        title => title.to_owned(),
    }
}

/// The rows of the info dialog; what is not known is left out. `from` says where an edit comes from.
pub fn describe(
    file: &Recording,
    details: &Details,
    from: Option<String>,
) -> Vec<(&'static str, String)> {
    let screenshot = file.kind == Kind::Screenshot;
    let name = file.path.file_name().unwrap_or_default();
    let mut rows = vec![
        ("Name", name.to_string_lossy().into_owned()),
        ("Game", file.game.clone()),
        ("Type", file.kind.label().into()),
        // No file is from the year 0, so the year is always shown.
        ("Created", folders::when(&file.created, "0000")),
    ];
    if let Some(length) = details.length.filter(|_| !screenshot) {
        rows.push(("Length", duration_label(length)));
    }
    rows.push(("Size", size_label(file.bytes)));
    if let Some((width, height)) = details.picture {
        let mut picture = format!("{width} × {height}");
        if let Some(rate) = details.rate.filter(|_| !screenshot) {
            // Two decimals at most: 60, 59.94.
            let rate = (rate * 100.0).round() / 100.0;
            picture = format!("{picture} at {rate} fps");
        }
        rows.push(("Picture", picture));
    }
    if let Some(video) = &details.video {
        let video = match details.video_bits {
            Some(bits) => format!("{video}, {:.1} Mbit/s average", bits as f64 / 1e6),
            None => video.clone(),
        };
        rows.push(("Video", video));
    }
    if !details.sound.is_empty() {
        rows.push(("Sound", details.sound.join(", ")));
    } else if details.video.is_some() {
        rows.push(("Sound", "None".into()));
    }
    if let Some(from) = from {
        rows.push(("From", from));
    }
    if file.original != file.name {
        rows.push(("Original name", file.original.clone()));
    }
    if let Some(folder) = file.path.parent() {
        rows.push(("Folder", folder.display().to_string()));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trim::tests::sample;

    #[test]
    fn a_video_is_described_from_its_headers() {
        let path = sample("details", "-c:v libx264 -preset ultrafast");
        let found = details(&path);
        assert_eq!(found.picture, Some((640, 360)));
        assert_eq!(found.rate, Some(60.0));
        assert_eq!(found.video.as_deref(), Some("H.264"));
        assert!(found.video_bits.unwrap() > 100_000);
        assert_eq!(found.sound, ["Track 1", "Microphone"]);
        assert_eq!(duration_label(found.length.unwrap()), "0:06");

        let file = Recording {
            path: path.clone(),
            name: "best".into(),
            original: "game_2026-01-02_03-04-05_Replay".into(),
            created: "2026-01-02_03-04-05".into(),
            bytes: 3 << 20,
            ..Recording::sample("game", Kind::Replay)
        };
        let rows = describe(&file, &found, None);
        let labels: Vec<_> = rows.iter().map(|row| row.0).collect();
        assert_eq!(
            labels.join(","),
            "Name,Game,Type,Created,Length,Size,Picture,Video,Sound,Original name,Folder"
        );
        assert_eq!(rows[3].1, "2 Jan 2026, 03:04");
        assert_eq!(rows[6].1, "640 × 360 at 60 fps");
        assert!(rows[7].1.ends_with("Mbit/s average"), "{}", rows[7].1);
        assert_eq!(rows[8].1, "Track 1, Microphone");
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    fn hevc_and_av1_are_named() {
        for (encoder, name) in [("hevc_nvenc", "HEVC"), ("av1_nvenc", "AV1")] {
            let path = sample(&format!("details-{encoder}"), &format!("-c:v {encoder}"));
            let found = details(&path);
            assert_eq!(found.video.as_deref(), Some(name));
            assert_eq!((found.picture, found.rate), (Some((640, 360)), Some(60.0)));
            assert!(found.video_bits.unwrap() > 100_000);
            std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn hdr_is_named() {
        use crate::tonemap::tests::{HDR10, file};
        for (encoder, name) in [("hevc_nvenc", "HEVC, HDR"), ("av1_nvenc", "AV1, HDR")] {
            let path = file(&format!("details-hdr-{encoder}"), encoder, HDR10);
            assert_eq!(details(&path).video.as_deref(), Some(name));
            std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }
    }

    #[test]
    fn audio_tracks_are_named_by_their_titles() {
        assert_eq!(track_name("Game", 0), "Game");
        assert_eq!(track_name("Microphone", 1), "Microphone");
        assert_eq!(track_name("Mixed", 0), "One mixed track");
        assert_eq!(track_name("", 0), "Track 1");
        assert_eq!(track_name("", 1), "Track 2");
    }

    #[test]
    fn pictures_and_broken_files_tell_what_they_can() {
        let folder = std::env::temp_dir().join(format!("latch-details-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let (png, broken) = (folder.join("100%d.png"), folder.join("broken.mkv"));
        let mut head = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        head.extend_from_slice(&2560u32.to_be_bytes());
        head.extend_from_slice(&1440u32.to_be_bytes());
        std::fs::write(&png, head).unwrap();
        std::fs::write(&broken, b"not a video").unwrap();
        let picture = Details {
            picture: Some((2560, 1440)),
            ..Details::default()
        };
        assert_eq!(details(&png), picture);
        assert_eq!(details(&broken), Details::default());
        assert_eq!(details(&folder.join("missing.png")), Details::default());

        let file = Recording {
            path: png,
            ..Recording::sample("game", Kind::Screenshot)
        };
        let rows = describe(&file, &picture, Some("x".into()));
        assert!(rows.contains(&("Picture", "2560 × 1440".into())));
        assert!(rows.contains(&("From", "x".into())));
        assert!(!rows.iter().any(|row| row.0 == "Sound"));
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
