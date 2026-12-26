//! Arms by itself when a game comes to the front (`auto_capture`, on by default, or a game profile).
//!
//! Driven by the existing foreground event. A game often becomes a fullscreen, rendering window only
//! seconds after it came to the front, so each event is followed by a few checks and then nothing: no
//! polling, no process monitoring. Arming goes through the normal `StartCapture` and injection policy.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use latch_shared::{CaptureTarget, ControlCommand, ControlRequest, EngineConfig, program_key};
use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

const CHECKS: [u64; 5] = [1, 2, 4, 8, 15];

struct Rule {
    /// `auto_capture`; off = only programs whose profile asks for it.
    all: bool,
    /// With a `Window` target: that program, at any size.
    only: Option<String>,
    ignore: Vec<String>,
    /// Programs whose profile says yes or no. That is the more specific choice, so it wins.
    profiles: HashMap<String, bool>,
}

static RULE: Mutex<Option<Rule>> = Mutex::new(None);
/// Counts foreground changes; an older check gives up when it moved on.
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// Processes the user disarmed or that could not be captured: never armed again by themselves.
static LEFT_ALONE: Mutex<Option<HashSet<u32>>> = Mutex::new(None);

fn rule(config: &EngineConfig) -> Option<Rule> {
    let profiles: HashMap<_, _> = config
        .game_profiles
        .iter()
        .filter_map(|profile| Some((program_key(&profile.exe), profile.auto_capture?)))
        .collect();
    let wanted = config.auto_capture || profiles.values().any(|&wanted| wanted);
    wanted.then(|| Rule {
        all: config.auto_capture,
        only: match &config.capture_target {
            CaptureTarget::Window { exe } => Some(program_key(exe)),
            _ => None,
        },
        ignore: config
            .auto_capture_ignore
            .iter()
            .map(|name| program_key(name))
            .collect(),
        profiles,
    })
}

pub fn configure(config: &EngineConfig) {
    let rule = rule(config);
    let enabled = rule.is_some();
    if let Ok(mut current) = RULE.lock() {
        *current = rule;
    }
    if enabled {
        // A game may already be in front.
        foreground_changed();
    }
}

/// The user stopped capturing `pid`, or it failed: respect that until the program restarts.
pub fn leave_alone(pid: u32) {
    if let Ok(mut left) = LEFT_ALONE.lock() {
        left.get_or_insert_default().insert(pid);
    }
}

/// Called from the foreground event; must return at once.
pub fn foreground_changed() {
    let generation = GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
    if !RULE.lock().is_ok_and(|rule| rule.is_some()) {
        return;
    }
    std::thread::spawn(move || {
        for seconds in CHECKS {
            std::thread::sleep(Duration::from_secs(seconds));
            if GENERATION.load(Ordering::Relaxed) != generation {
                return;
            }
            if let Some(pid) = candidate() {
                return arm(pid);
            }
        }
    });
}

fn candidate() -> Option<u32> {
    let (window, pid, name) = crate::profiles::application(unsafe { GetForegroundWindow() })?;
    if LEFT_ALONE
        .lock()
        .ok()?
        .as_ref()
        .is_some_and(|left| left.contains(&pid))
    {
        return None;
    }
    let wanted = RULE.lock().ok()?.as_ref()?.wants(&name)?;
    let matches = match wanted {
        Wanted::ThisProgram => true,
        Wanted::FullscreenGame => {
            crate::targets::covers_monitor(window) && crate::hook_policy::renders(pid, &name)
        }
    };
    matches.then_some(pid)
}

#[derive(Debug, PartialEq)]
enum Wanted {
    ThisProgram,
    FullscreenGame,
}

impl Rule {
    fn wants(&self, name: &str) -> Option<Wanted> {
        let name = program_key(name);
        if let Some(&wanted) = self.profiles.get(&name) {
            return wanted.then_some(Wanted::ThisProgram);
        }
        if !self.all || self.ignore.contains(&name) {
            return None;
        }
        match &self.only {
            Some(only) => (*only == name).then_some(Wanted::ThisProgram),
            None => (!crate::hook_policy::excluded(&name)).then_some(Wanted::FullscreenGame),
        }
    }
}

fn arm(pid: u32) {
    let status = crate::control::request(&ControlRequest::new(120, ControlCommand::QueryStatus));
    if !status.is_ok_and(|response| response.status.is_some_and(|status| !status.capturing)) {
        return;
    }
    eprintln!("auto capture: arming process {pid}");
    let started = crate::control::request(&ControlRequest::new(
        121,
        ControlCommand::StartCapture {
            pid: Some(pid),
            backend: None,
        },
    ));
    if !started.is_ok_and(|response| response.ok) {
        leave_alone(pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use latch_shared::GameProfile;

    #[test]
    fn rules_follow_the_target_the_exclusions_and_the_ignore_list() {
        let mut config = EngineConfig {
            auto_capture: false,
            ..Default::default()
        };
        assert!(rule(&config).is_none());
        config.auto_capture = true;
        config.auto_capture_ignore = vec!["Photoshop.exe".into()];
        let any = rule(&config).unwrap();
        assert_eq!(any.wants("valheim"), Some(Wanted::FullscreenGame));
        assert_eq!(any.wants("chrome"), None);
        assert_eq!(any.wants("photoshop"), None);
        config.capture_target = CaptureTarget::Window {
            exe: "Valheim.exe".into(),
        };
        let one = rule(&config).unwrap();
        assert_eq!(one.wants("valheim"), Some(Wanted::ThisProgram));
        assert_eq!(one.wants("other"), None);
    }

    #[test]
    fn a_profile_decides_for_its_program_whatever_the_general_setting() {
        let profile = |exe: &str, auto_capture| GameProfile {
            exe: exe.into(),
            auto_capture,
            ..Default::default()
        };
        let mut config = EngineConfig {
            auto_capture: false,
            game_profiles: vec![profile("Valheim.exe", None), profile("other", Some(false))],
            ..Default::default()
        };
        assert!(rule(&config).is_none());
        config.game_profiles[0].auto_capture = Some(true);
        let off = rule(&config).unwrap();
        assert_eq!(off.wants("valheim"), Some(Wanted::ThisProgram));
        assert_eq!(off.wants("third"), None);
        config.auto_capture = true;
        let on = rule(&config).unwrap();
        assert_eq!(on.wants("other"), None);
        assert_eq!(on.wants("third"), Some(Wanted::FullscreenGame));
    }
}
