//! What an export makes of the open recording: which files, under which names, and how they are saved
//! (ARCHITECTURE s8).

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::library::duration_label;
use crate::parts::Parts;
use crate::shrink::Expected;
use crate::trim::{Mp4, NewFile, Target};

/// The sizes offered, in MB. Before them comes no limit, after them another one.
pub const LIMITS: [&str; 4] = ["10", "25", "50", "100"];

/// How a file is saved.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Choices {
    /// Like the recording, instead of MP4.
    pub mkv: bool,
    /// In MB as typed; empty for no limit.
    pub limit: String,
    /// The limit is typed.
    pub other: bool,
    /// 0 is automatic, then the sizes of `shrink::sizes`, the recording's own first.
    pub picture: usize,
    /// The audio tracks stay apart.
    pub separate: bool,
    /// A recording in another format than H.264 keeps it if nothing else needs encoding.
    pub keep_format: bool,
}

impl Choices {
    pub fn limit_choice(&self) -> usize {
        match LIMITS.iter().position(|limit| *limit == self.limit) {
            _ if self.other => LIMITS.len() + 1,
            Some(limit) => limit + 1,
            None => 0,
        }
    }

    pub fn pick_limit(&mut self, choice: usize) {
        self.other = choice > LIMITS.len();
        if !self.other {
            let limit = choice.checked_sub(1).map(|limit| LIMITS[limit]);
            self.limit = limit.unwrap_or_default().into();
        }
    }

    pub fn target(&self, sizes: &[(u32, u32)]) -> Result<Target, String> {
        if self.mkv {
            return Ok(Target::Mkv);
        }
        let limit = limit(&self.limit)?;
        if self.other && limit.is_none() {
            return Err("Enter the largest size in MB.".into());
        }
        // Without a limit the recording's own size needs no encoding.
        let picture = self.picture.checked_sub(1);
        let picture = picture.filter(|size| *size > 0 || limit.is_some());
        Ok(Target::Mp4(Mp4 {
            merge_audio: !self.separate,
            limit,
            picture: picture.and_then(|size| sizes.get(size).copied()),
            h264: !self.keep_format,
            expected: None,
        }))
    }

    /// An HDR recording is saved in normal colours, because its pictures are encoded again.
    pub fn sdr(&self) -> bool {
        !self.mkv && (!self.keep_format || !self.limit.trim().is_empty() || self.picture > 1)
    }

    pub fn extension(&self) -> &'static str {
        if self.mkv { "mkv" } else { "mp4" }
    }

    /// "MP4 · 10 MB · Auto", for the list of the parts.
    pub fn label(&self, sizes: &[(u32, u32)], several_tracks: bool) -> String {
        if self.mkv {
            return "MKV · original".into();
        }
        let limit = match self.limit.trim() {
            "" => "No limit".into(),
            limit => format!("{limit} MB"),
        };
        let size = self.picture.checked_sub(1).and_then(|size| sizes.get(size));
        let picture = size.map_or_else(|| "Auto".into(), |size| lines(*size));
        let sound = match self.separate && several_tracks {
            true => " · separate tracks",
            false => "",
        };
        format!("MP4 · {limit} · {picture}{sound}")
    }
}

/// Bytes from a size in MB. Sites mean 1,000,000 bytes or a little more.
pub fn limit(text: &str) -> Result<Option<u64>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match text.replace(',', ".").parse::<f64>() {
        Ok(size) if (1.0..=100_000.0).contains(&size) => Ok(Some((size * 1e6) as u64)),
        _ => Err("The size must be a number of MB, 1 or more.".into()),
    }
}

/// "1440p".
pub fn lines(size: (u32, u32)) -> String {
    format!("{}p", size.0.min(size.1))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum What {
    /// The parts in one file.
    #[default]
    Joined,
    /// A file for each part.
    Each,
    /// The whole recording.
    Whole,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Plan {
    pub what: What,
    /// Each part's own file has its own choices.
    pub per_part: bool,
    /// Of all files; the parts start with a copy of it.
    pub common: Choices,
    /// Of the one file, if the user gave it one.
    pub name: Option<String>,
}

/// A file to make.
#[derive(Debug, Clone, PartialEq)]
pub struct File {
    /// Empty for the whole recording.
    pub ranges: Vec<(i64, i64)>,
    pub target: Target,
    pub name: String,
}

impl Plan {
    /// What the parts allow.
    pub fn what(&self, parts: &Parts) -> What {
        match (self.what, parts.len()) {
            (_, 0) => What::Whole,
            (What::Each, 1) => What::Joined,
            (what, _) => what,
        }
    }

    pub fn is_per_part(&self, parts: &Parts) -> bool {
        self.per_part && self.what(parts) == What::Each
    }

    /// Those of a part, or the common ones.
    pub fn choices<'a>(&'a self, parts: &'a Parts, part: usize) -> &'a Choices {
        let own = parts
            .iter()
            .nth(part)
            .and_then(|part| part.choices.as_ref());
        own.filter(|_| self.is_per_part(parts))
            .unwrap_or(&self.common)
    }

    /// Changes the choices shown: those of the selected part, or the common ones.
    pub fn change(&mut self, parts: &mut Parts, change: impl FnOnce(&mut Choices)) {
        let selected = parts.selected;
        let own = self.is_per_part(parts);
        match parts.iter_mut().nth(selected).filter(|_| own) {
            Some(part) => change(part.choices.get_or_insert_with(|| self.common.clone())),
            None => change(&mut self.common),
        }
    }

    /// The name of every file: the user's, or a free one after the recording.
    pub fn names(&self, source: &Path, parts: &Parts) -> Vec<String> {
        let what = self.what(parts);
        let own: Vec<Option<&String>> = match what {
            What::Each => parts.iter().map(|part| part.name.as_ref()).collect(),
            _ => vec![self.name.as_ref()],
        };
        let mut taken: Vec<String> = own.iter().flatten().map(|name| key(name)).collect();
        let names = own.iter().enumerate().map(|(index, name)| {
            if let Some(name) = name {
                return (*name).clone();
            }
            let new = NewFile {
                source,
                clip: what != What::Whole,
                target: match self.choices(parts, index).mkv {
                    true => Target::Mkv,
                    false => Target::Mp4(Mp4::default()),
                },
                name: None,
            };
            let name = new.suggestion(&taken);
            taken.push(key(&name));
            name
        });
        names.collect()
    }

    /// The files, or what is wrong with the choices.
    pub fn files(
        &self,
        source: &Path,
        parts: &Parts,
        sizes: &[(u32, u32)],
    ) -> Result<Vec<File>, String> {
        let ranges = match self.what(parts) {
            What::Joined => vec![parts.ranges()],
            What::Each => parts.ranges().into_iter().map(|part| vec![part]).collect(),
            What::Whole => vec![Vec::new()],
        };
        let several = ranges.len() > 1;
        let files = ranges.into_iter().zip(self.names(source, parts));
        let files = files.enumerate().map(|(index, (ranges, name))| {
            let whose = |error: String| match several && self.is_per_part(parts) {
                true => format!("Part {}: {error}", index + 1),
                false => error,
            };
            let choices = self.choices(parts, index);
            let target = choices.target(sizes).map_err(whose)?;
            Ok(File {
                ranges,
                target,
                name: without_extension(&name, choices.extension()).to_owned(),
            })
        });
        files.collect()
    }
}

/// People type it too, although it is shown beside the field.
fn without_extension<'a>(name: &'a str, extension: &str) -> &'a str {
    let name = name.trim();
    match name.rsplit_once('.') {
        Some((stem, end)) if end.eq_ignore_ascii_case(extension) => stem.trim_end(),
        _ => name,
    }
}

/// For Windows two names are the same whatever their case.
fn key(name: &str) -> String {
    name.trim().to_lowercase()
}

/// The files whose name cannot be used, and why the first one cannot.
pub fn wrong_names(source: &Path, files: &[File]) -> (Vec<bool>, Option<String>) {
    let keys: Vec<_> = files.iter().map(|file| key(&file.name)).collect();
    let problems: Vec<Option<String>> = files
        .iter()
        .zip(&keys)
        .map(|(file, name)| {
            if files.len() > 1 && name.is_empty() {
                return Some("Give every file a name.".into());
            }
            if keys.iter().filter(|other| *other == name).count() > 1 {
                return Some("Two files have the same name.".into());
            }
            let new = NewFile {
                source,
                clip: !file.ranges.is_empty(),
                target: file.target,
                name: Some(&file.name),
            };
            let problem = new.check().err()?;
            Some(match files.len() {
                1 => problem,
                _ => format!("{}: {problem}", file.name),
            })
        })
        .collect();
    let wrong = problems.iter().map(Option::is_some).collect();
    (wrong, problems.into_iter().flatten().next())
}

/// What the panel says about the files before they are made: a heading, more, and whether it is a warning.
pub fn summary(
    files: &[(&File, &Result<Expected, String>)],
    seconds: f64,
    rate: f64,
    selected: Option<usize>,
) -> (String, String, bool) {
    let several = files.len() > 1;
    let mut total = 0;
    let mut kind = "About";
    let mut sizes = Vec::new();
    let (mut copied, mut poor) = (true, None);
    for (index, (file, expected)) in files.iter().enumerate() {
        let expected = match expected {
            Ok(expected) => expected,
            Err(error) => {
                let error = match several {
                    true => format!("Part {}: {error}", index + 1),
                    false => error.clone(),
                };
                return ("This will not work".into(), error, true);
            }
        };
        total += expected.bytes;
        sizes.push(expected.picture);
        if !expected.copied {
            copied = false;
            let Target::Mp4(options) = file.target else {
                continue;
            };
            // Estimated from a few pieces, unless a limit decides.
            kind = match options.limit {
                Some(_) if kind != "Roughly" => "At most",
                _ => "Roughly",
            };
            if expected.poor {
                poor = Some(options.picture.is_some());
            }
        }
    }
    let count = match several {
        true => format!(" in {} files", files.len()),
        false => String::new(),
    };
    let same = sizes.iter().all(|size| *size == sizes[0]);
    let picture = match same {
        true => lines(sizes[0]),
        false => "mixed picture sizes".into(),
    };
    let long = duration_label(std::time::Duration::from_secs_f64(seconds.max(0.0)));
    let mut more = format!("{long} long, {picture}, {rate:.0} fps");
    if copied {
        more += ", picture copied";
    }
    if let Some((part, (_, Ok(expected)))) =
        selected.and_then(|part| Some((part, files.get(part)?)))
    {
        let (size, picture) = (megabytes(expected.bytes), lines(expected.picture));
        more += &format!("\nPart {}: about {size}, {picture}", part + 1);
    }
    if let Some(fixed) = poor {
        more += match fixed {
            true => "\nBlocks will be visible; a smaller picture or a shorter part looks better.",
            false => "\nBlocks will be visible; a shorter part or a larger file looks better.",
        };
    }
    let heading = format!("{kind} {}{count}", megabytes(total));
    (heading, more, poor.is_some())
}

pub fn megabytes(bytes: u64) -> String {
    let size = bytes as f64 / 1e6;
    match size {
        // A limit of 2.5 MB, but not 10.0 MB.
        _ if size >= 1000.0 => format!("{:.1} GB", size / 1000.0),
        _ if size >= 9.95 || size.fract() == 0.0 => format!("{size:.0} MB"),
        _ => format!("{size:.1} MB"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZES: [(u32, u32); 3] = [(2560, 1440), (1920, 1080), (1280, 720)];

    fn two_parts() -> Parts {
        let mut parts = Parts::new(10_000_000, 16_667);
        parts.split(4_000_000);
        parts
    }

    #[test]
    fn choices_become_a_target() {
        let mut choices = Choices::default();
        let target = |choices: &Choices| match choices.target(&SIZES).unwrap() {
            Target::Mp4(options) => (options.limit, options.picture),
            Target::Mkv => panic!(),
        };
        assert_eq!(target(&choices), (None, None));
        choices.picture = 1;
        assert_eq!(target(&choices), (None, None), "its own size is copied");
        choices.pick_limit(2);
        assert_eq!((choices.limit_choice(), &*choices.limit), (2, "25"));
        assert_eq!(target(&choices), (Some(25_000_000), Some((2560, 1440))));
        assert_eq!(choices.label(&SIZES, true), "MP4 · 25 MB · 1440p");
        let h264 = |choices: &Choices| match choices.target(&SIZES).unwrap() {
            Target::Mp4(options) => options.h264,
            Target::Mkv => panic!(),
        };
        assert!(h264(&choices));
        choices.keep_format = true;
        assert!(!h264(&choices));
        assert!(choices.sdr());
        // Another size starts with the one before.
        choices.pick_limit(5);
        assert_eq!((choices.limit_choice(), &*choices.limit), (5, "25"));
        choices.limit = "2,5".into();
        assert_eq!(target(&choices).0, Some(2_500_000));
        for wrong in ["", "x", "0.5"] {
            choices.limit = wrong.into();
            assert!(choices.target(&SIZES).is_err(), "{wrong}");
        }
        // Not asked for in an MKV.
        choices.mkv = true;
        assert_eq!(choices.target(&SIZES), Ok(Target::Mkv));
    }

    #[test]
    fn only_an_original_keeps_hdr() {
        let mut choices = Choices::default();
        assert!(choices.sdr());
        choices.keep_format = true;
        for (picture, limit, sdr) in [
            (0, "", false),
            (1, "", false),
            (2, "", true),
            (0, "25", true),
        ] {
            (choices.picture, choices.limit) = (picture, limit.into());
            assert_eq!(choices.sdr(), sdr, "{picture} {limit}");
        }
        choices.mkv = true;
        assert!(!choices.sdr());
    }

    #[test]
    fn what_is_saved_follows_the_parts() {
        let source = Path::new("game_2026-01-02_03-04-05_Replay.mkv");
        let mut plan = Plan {
            what: What::Each,
            ..Plan::default()
        };
        let none = Parts::new(10_000_000, 16_667);
        assert_eq!(plan.what(&none), What::Whole);
        assert_eq!(plan.files(source, &none, &SIZES).unwrap()[0].ranges, []);
        let mut parts = two_parts();
        let files = plan.files(source, &parts, &SIZES).unwrap();
        assert_eq!(files.len(), 2);
        assert_ne!(files[0].name, files[1].name);
        plan.what = What::Joined;
        let files = plan.files(source, &parts, &SIZES).unwrap();
        assert_eq!((files.len(), files[0].ranges.len()), (1, 2));
        plan.what = What::Each;
        parts.remove(0);
        assert_eq!(plan.what(&parts), What::Joined);
    }

    #[test]
    fn parts_can_have_their_own_choices_and_keep_them() {
        let mut parts = two_parts();
        let mut plan = Plan {
            what: What::Each,
            per_part: true,
            ..Plan::default()
        };
        parts.select(0);
        plan.change(&mut parts, |choices| choices.mkv = true);
        assert!(plan.choices(&parts, 0).mkv && !plan.choices(&parts, 1).mkv);
        assert!(!plan.common.mkv);
        // The halves of a part are saved alike.
        assert!(parts.split(2_000_000));
        assert!(plan.choices(&parts, 1).mkv && !plan.choices(&parts, 2).mkv);
        plan.per_part = false;
        assert!(!plan.choices(&parts, 0).mkv);
    }

    #[test]
    fn names_are_refused_before_anything_is_made() {
        let source = std::env::temp_dir().join("game_2026-01-02_03-04-05_Replay.mkv");
        let mut parts = two_parts();
        let plan = Plan {
            what: What::Each,
            ..Plan::default()
        };
        let mut problem = |names: [&str; 2]| {
            for (part, name) in parts.iter_mut().zip(names) {
                part.name = Some(name.into());
            }
            let files = plan.files(&source, &parts, &SIZES).unwrap();
            wrong_names(&source, &files)
        };
        assert_eq!(problem(["latch one", "latch two"]), (vec![false; 2], None));
        let (wrong, why) = problem(["latch one", "Latch ONE "]);
        assert_eq!(wrong, [true, true]);
        assert_eq!(why.unwrap(), "Two files have the same name.");
        assert_eq!(problem(["a", " "]).0, [false, true]);
        assert!(problem(["a?", "b"]).1.unwrap().starts_with("a?: "));
    }

    #[test]
    fn a_typed_extension_is_not_doubled() {
        assert_eq!(without_extension(" my best.MP4 ", "mp4"), "my best");
        assert_eq!(without_extension("my best.mp4", "mkv"), "my best.mp4");
        assert_eq!(without_extension("v1.5", "mp4"), "v1.5");
    }

    #[test]
    fn the_summary_adds_up_the_files() {
        let file = |limit| File {
            ranges: Vec::new(),
            target: Target::Mp4(Mp4 {
                limit,
                ..Mp4::default()
            }),
            name: String::new(),
        };
        let expected = |bytes, picture, copied| {
            Ok(Expected {
                bytes,
                picture,
                copied,
                poor: false,
            })
        };
        let (plain, small) = (file(None), file(Some(10_000_000)));
        let copy = expected(20_300_000, SIZES[0], true);
        let made = expected(10_000_000, SIZES[2], false);
        assert_eq!(
            summary(&[(&plain, &copy)], 25.0, 60.0, None),
            (
                "About 20 MB".into(),
                "0:25 long, 1440p, 60 fps, picture copied".into(),
                false
            )
        );
        let both = [(&plain, &copy), (&small, &made)];
        let (heading, more, _) = summary(&both, 25.0, 60.0, Some(1));
        assert_eq!(heading, "At most 30 MB in 2 files");
        assert_eq!(
            more,
            "0:25 long, mixed picture sizes, 60 fps\nPart 2: about 10 MB, 720p"
        );
        let failed = Err("too long".into());
        let (_, more, warn) = summary(&[(&plain, &copy), (&small, &failed)], 25.0, 60.0, None);
        assert_eq!((&*more, warn), ("Part 2: too long", true));
    }
}
