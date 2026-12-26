//! File names the engine writes: `<folder>_yyyy-MM-dd_HH-mm-ss[_Replay][_NN]`, in a folder of that name.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LatchName<'a> {
    /// `yyyy-MM-dd_HH-mm-ss`; sorts by time.
    pub stamp: &'a str,
    pub replay: bool,
}

/// `None` for files Latch did not name, including ones the user renamed.
pub fn latch_name<'a>(folder: &str, stem: &'a str) -> Option<LatchName<'a>> {
    let rest = stem.strip_prefix(folder)?.strip_prefix('_')?;
    let stamp = rest.get(..19)?;
    let is_stamp = stamp
        .bytes()
        .zip(*b"0000-00-00_00-00-00")
        .all(|(got, want)| {
            if want == b'0' {
                got.is_ascii_digit()
            } else {
                got == want
            }
        });
    let suffix = &rest[19..];
    let (replay, counter) = match suffix.strip_prefix("_Replay") {
        Some(counter) => (true, counter),
        None => (false, suffix),
    };
    let known = counter.is_empty()
        || counter.strip_prefix('_').is_some_and(|digits| {
            !digits.is_empty() && digits.bytes().all(|digit| digit.is_ascii_digit())
        });
    (is_stamp && known).then_some(LatchName { stamp, replay })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_names_written_by_latch_are_recognised() {
        let stamp = "2026-12-22_15-12-13";
        for (suffix, replay) in [
            ("", false),
            ("_Replay", true),
            ("_Replay_01", true),
            ("_01", false),
        ] {
            let stem = format!("my_game_{stamp}{suffix}");
            assert_eq!(
                latch_name("my_game", &stem),
                Some(LatchName { stamp, replay }),
                "{stem}"
            );
        }
        for other in [
            "holiday",
            "my_game_holiday",
            "my_game_ééééééééééééé",
            "my_game_2026-12-22_15-12-13_best",
            "my_game_2026-12-22_15-12-13_",
            "other_2026-12-22_15-12-13",
        ] {
            assert_eq!(latch_name("my_game", other), None, "{other}");
        }
    }
}
