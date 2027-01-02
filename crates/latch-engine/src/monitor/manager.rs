//! The monitor's thread: decides which game gets the monitor and the status indicators, collects
//! the values and draws them, in the game where the hook can and in a window otherwise.
//!
//! It sleeps without a timer while the monitor and the indicators are off, and after a few looks
//! when no game is in front.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use latch_hook::{WANTED_DLSS, WANTED_FRAMES, monitor_event_name, qpc_100ns};
use latch_shared::{
    EngineConfig, MonitorConfig, MonitorDetail, MonitorView, StatusIndicators, Theme, program_key,
};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{MONITOR_DEFAULTTONEAREST, MonitorFromWindow};
use windows::Win32::System::Threading::{EVENT_MODIFY_STATE, GetCurrentThreadId, OpenEventW};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetClientRect, GetForegroundWindow, GetMessageW, KillTimer, MSG, PM_NOREMOVE,
    PeekMessageW, PostThreadMessageW, SetTimer, TranslateMessage, WM_APP, WM_QUIT, WM_TIMER,
};
use windows::core::HSTRING;

use super::dlss::{Libraries, Reader as DlssReader};
use super::draw::{Drawing, Renderer, Scene};
use super::etw::EtwFrames;
use super::feed::{Feed, FeedState};
use super::frames::{FrameReader, FrameStats};
use super::sample::{Sampler, Wanted};
use super::values::{Indicators, Values};
use super::window::{Screen, Windows};
use crate::session::Shared;
use crate::targets::Source;

const WM_CHANGED: u32 = WM_APP + 1;
const WM_FOREGROUND: u32 = WM_APP + 2;

/// After `leave_game`; by then the running capture tells that it is Windows'.
const LEFT_FOR: Duration = Duration::from_secs(5);

/// Between two drawings, in ms.
const DRAW_MS: u32 = 500;
/// Between looks for a game after something else came to the front, and how many: games take a
/// while to become fullscreen and to load their graphics.
const LOOK_MS: u32 = 2_000;
const LOOKS: u32 = 10;
/// How long the hook may take to draw before the window comes instead.
const PATIENCE: Duration = Duration::from_secs(3);
/// Until the hook is asked again after it did not draw, and how often per game.
const RETRY: Duration = Duration::from_secs(10);
const RETRIES: u32 = 3;
/// Text in a picture that the game stretches to its window stays readable.
const MIN_SCALE: f32 = 0.8;
/// A recording whose picture stands still for this long in front of the user has lost it.
const LOST: Duration = Duration::from_secs(5);
/// Between looks at whether the display is in HDR.
const LIGHT: Duration = Duration::from_secs(2);
const LIBRARIES: Duration = Duration::from_secs(5);

#[derive(Clone, Default)]
struct Settings {
    monitor: MonitorConfig,
    indicators: StatusIndicators,
    theme: Theme,
    ignore: Vec<String>,
    /// Programs whose anti-cheat the user accepted for the hook.
    accepted: HashSet<String>,
}

impl Settings {
    fn anything(&self) -> bool {
        self.monitor.view != MonitorView::Off || self.indicators.any()
    }
}

#[derive(Clone, Default)]
struct Capture {
    shared: Weak<Shared>,
    recording_since: Option<Instant>,
}

#[derive(Default)]
struct Input {
    settings: Settings,
    capture: Option<Capture>,
}

static INPUT: Mutex<Option<Input>> = Mutex::new(None);
static THREAD: AtomicU32 = AtomicU32::new(0);
static JOIN: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);
static ACTIVE: AtomicBool = AtomicBool::new(false);
/// Drawn in the game, or asked to be.
static IN_GAME: AtomicBool = AtomicBool::new(false);
static LEFT: Mutex<Option<Instant>> = Mutex::new(None);

fn input() -> MutexGuard<'static, Option<Input>> {
    INPUT.lock().unwrap_or_else(PoisonError::into_inner)
}

fn post(message: u32) {
    let thread = THREAD.load(Ordering::Acquire);
    if thread != 0 {
        unsafe {
            let _ = PostThreadMessageW(thread, message, WPARAM(0), LPARAM(0));
        }
    }
}

/// Once, when this engine owns the control pipe.
pub fn start() {
    let started = std::thread::Builder::new()
        .name("latch-monitor".into())
        .spawn(|| match Monitor::new() {
            Ok(monitor) => monitor.run(),
            Err(error) => eprintln!("performance monitor unavailable: {error}"),
        });
    match started {
        Ok(handle) => *JOIN.lock().unwrap_or_else(PoisonError::into_inner) = Some(handle),
        Err(error) => eprintln!("performance monitor unavailable: {error}"),
    }
}

/// Before the engine ends: Windows keeps an event trace session that nobody stops.
pub fn stop() {
    post(WM_QUIT);
    let handle = JOIN.lock().unwrap_or_else(PoisonError::into_inner).take();
    let deadline = Instant::now() + Duration::from_secs(2);
    while handle.as_ref().is_some_and(|handle| !handle.is_finished()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub fn configure(config: &EngineConfig) {
    input().get_or_insert_default().settings = Settings {
        monitor: config.monitor.clone(),
        indicators: config.status_indicators.clone(),
        theme: config.appearance.theme,
        ignore: config
            .auto_capture_ignore
            .iter()
            .map(|name| program_key(name))
            .collect(),
        accepted: config
            .game_profiles
            .iter()
            .filter(|profile| config.hooks_despite_anti_cheat(&profile.exe))
            .map(|profile| program_key(&profile.exe))
            .collect(),
    };
    post(WM_CHANGED);
}

/// The running capture, after each change that a request made.
pub fn capture(shared: Option<Weak<Shared>>, recording_since: Option<Instant>) {
    let capture = shared.map(|shared| Capture {
        shared,
        recording_since,
    });
    let changed = {
        let mut input = input();
        let current = &mut input.get_or_insert_default().capture;
        let same = match (&*current, &capture) {
            (None, None) => true,
            (Some(a), Some(b)) => {
                a.shared.ptr_eq(&b.shared) && a.recording_since == b.recording_since
            }
            _ => false,
        };
        *current = capture;
        !same
    };
    if changed {
        post(WM_CHANGED);
    }
}

/// Windows' capture is about to start and would record what is drawn in the game: waits until it is
/// drawn no more, for a moment at most.
pub fn leave_game() {
    *LEFT.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
    if !IN_GAME.load(Ordering::Acquire) {
        return;
    }
    post(WM_CHANGED);
    let deadline = Instant::now() + Duration::from_millis(150);
    while IN_GAME.load(Ordering::Acquire) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    // The frame that had it already.
    std::thread::sleep(Duration::from_millis(30));
}

fn left_just_now() -> bool {
    LEFT.lock()
        .unwrap_or_else(PoisonError::into_inner)
        .is_some_and(|left| left.elapsed() < LEFT_FOR)
}

/// Something outside the settings changed, such as the right to read FPS.
pub fn refresh() {
    post(WM_CHANGED);
}

/// Called from the foreground event; must return at once.
pub fn foreground_changed() {
    post(WM_FOREGROUND);
}

/// Whether there is a game the monitor would be shown over.
pub fn has_game() -> bool {
    ACTIVE.load(Ordering::Relaxed)
}

/// Where the picture goes.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Way {
    /// Into the game, but the hook has not drawn yet. A window from before stays until it does.
    Asked {
        since: Instant,
    },
    InGame,
    Window {
        since: Instant,
    },
}

/// The hook's answer, as far as it matters here.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Answer {
    Draws,
    Waiting,
    Refuses,
}

/// `front`: the game is in front, so it should be presenting.
fn next_way(way: Way, answer: Answer, front: bool, attempts: u32, now: Instant) -> Way {
    match (way, answer) {
        (Way::Asked { .. }, Answer::Draws) => Way::InGame,
        (Way::Asked { .. }, Answer::Refuses) => Way::Window { since: now },
        (Way::Asked { since }, Answer::Waiting) if front && now - since > PATIENCE => {
            Way::Window { since: now }
        }
        (Way::InGame, Answer::Refuses) => Way::Window { since: now },
        (Way::InGame, Answer::Waiting) if front => Way::Window { since: now },
        (Way::Window { since }, _) if attempts < RETRIES && now - since > RETRY => {
            Way::Asked { since: now }
        }
        (way, _) => way,
    }
}

struct Game {
    pid: u32,
    window: isize,
    /// Whether the policy lets Latch use the hook here; asked again when the user's choice changes.
    permitted: Option<bool>,
    /// Not drawn in the game, because the running capture would record it.
    window_only: bool,
    hooked: bool,
    feed: Option<Feed>,
    way: Way,
    attempts: u32,
    reader: Option<FrameReader>,
    stats: FrameStats,
    dlss: DlssReader,
    libraries: Libraries,
    libraries_at: Option<Instant>,
    front: bool,
    place: (i32, i32),
    light_at: Option<Instant>,
    /// Kept after the capture ends; the hook alone cannot find out.
    hdr10: bool,
}

impl Game {
    fn new(pid: u32, window: isize) -> Self {
        Self {
            pid,
            window,
            permitted: None,
            window_only: false,
            hooked: false,
            feed: None,
            way: Way::Window {
                since: Instant::now(),
            },
            attempts: 0,
            reader: None,
            stats: FrameStats::default(),
            dlss: DlssReader::default(),
            libraries: Libraries::default(),
            libraries_at: None,
            front: false,
            place: (0, 0),
            light_at: None,
            hdr10: false,
        }
    }

    /// Looks for the hook anew.
    fn start_again(&mut self) {
        self.permitted = None;
        self.hooked = false;
        self.feed = None;
        self.reader = None;
        self.attempts = 0;
        self.way = Way::Window {
            since: Instant::now(),
        };
    }
}

/// Whether Latch's hook or layer is in the process: it makes this event.
fn hook_present(pid: u32) -> bool {
    let name = HSTRING::from(monitor_event_name(pid));
    match unsafe { OpenEventW(EVENT_MODIFY_STATE, false, &name) } {
        Ok(event) => {
            unsafe {
                let _ = CloseHandle(event);
            }
            true
        }
        Err(_) => false,
    }
}

/// Notices a recording that goes on without new pictures.
#[derive(Default)]
struct Progress {
    frames: u64,
    since: Option<Instant>,
}

impl Progress {
    fn lost(&mut self, frames: u64, front: bool, now: Instant) -> bool {
        if frames != self.frames || !front || self.since.is_none() {
            self.frames = frames;
            self.since = Some(now);
        }
        self.since.is_some_and(|since| now - since > LOST)
    }
}

struct Monitor {
    settings: Settings,
    capture: Option<Capture>,
    renderer: Renderer,
    windows: Windows,
    sampler: Sampler,
    etw: Option<EtwFrames>,
    game: Option<Game>,
    progress: Progress,
    timer: usize,
    interval: u32,
    looks: u32,
    leftover_checked: bool,
}

impl Monitor {
    fn new() -> Result<Self, String> {
        Ok(Self {
            settings: Settings::default(),
            capture: None,
            renderer: Renderer::new().map_err(|error| error.to_string())?,
            windows: Windows::default(),
            sampler: Sampler::default(),
            etw: None,
            game: None,
            progress: Progress::default(),
            timer: 0,
            interval: 0,
            looks: 0,
            leftover_checked: false,
        })
    }

    fn run(mut self) {
        let mut message = MSG::default();
        unsafe {
            // Makes the queue, so that nothing posted from now on is lost.
            let _ = PeekMessageW(&mut message, None, 0, 0, PM_NOREMOVE);
            THREAD.store(GetCurrentThreadId(), Ordering::Release);
        }
        self.changed();
        while unsafe { GetMessageW(&mut message, None, 0, 0) }.0 > 0 {
            if !message.hwnd.is_invalid() {
                unsafe {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
                continue;
            }
            match message.message {
                WM_CHANGED => self.changed(),
                WM_FOREGROUND if self.settings.anything() => {
                    self.looks = LOOKS;
                    self.tick();
                }
                WM_TIMER => {
                    self.looks = self.looks.saturating_sub(1);
                    self.tick();
                }
                _ => {}
            }
        }
    }

    fn changed(&mut self) {
        let before = (
            self.settings.monitor.draw_in_game,
            self.settings.accepted.clone(),
        );
        {
            let input = input();
            let Some(input) = &*input else { return };
            self.settings = input.settings.clone();
            self.capture = input.capture.clone();
        }
        if self.settings.monitor.fps_without_hook {
            if self.etw.is_none() {
                // Open before a game starts: some anti-cheats refuse sessions that are opened later.
                self.etw = EtwFrames::open()
                    .inspect_err(|error| eprintln!("FPS without the hook unavailable: {error}"))
                    .ok();
            }
        } else if self.etw.take().is_none() && !self.leftover_checked {
            EtwFrames::stop_leftover();
        }
        self.leftover_checked = true;
        if before
            != (
                self.settings.monitor.draw_in_game,
                self.settings.accepted.clone(),
            )
            && let Some(game) = &mut self.game
        {
            game.start_again();
        }
        self.renderer.forget();
        self.looks = LOOKS;
        self.tick();
    }

    fn pace(&mut self, interval: u32) {
        if self.interval == interval {
            return;
        }
        self.interval = interval;
        unsafe {
            if self.timer != 0 {
                let _ = KillTimer(None, self.timer);
                self.timer = 0;
            }
            if interval != 0 {
                self.timer = SetTimer(None, 0, interval, None);
            }
        }
    }

    fn tick(&mut self) {
        self.look();
        let in_game = self
            .game
            .as_ref()
            .is_some_and(|game| game.feed.is_some() && !matches!(game.way, Way::Window { .. }));
        IN_GAME.store(in_game, Ordering::Release);
    }

    fn look(&mut self) {
        if !self.settings.anything() {
            self.leave();
            return self.pace(0);
        }
        let shown = self.find_game();
        if self.game.is_none() {
            self.leave();
            return self.pace(if self.looks > 0 { LOOK_MS } else { 0 });
        }
        self.pace(DRAW_MS);
        let drawn = if shown { self.draw() } else { Ok(false) };
        match drawn {
            Ok(true) => {}
            Ok(false) => self.pause(),
            Err(error) => {
                eprintln!("performance monitor: {error}");
                self.leave();
                self.renderer.forget();
            }
        }
    }

    /// The game is minimised or covered: measures nothing until it is seen again.
    fn pause(&mut self) {
        self.windows.hide();
        self.renderer.forget();
        self.sampler.set(None);
        if let Some(etw) = &mut self.etw {
            etw.watch(None);
        }
        if let Some(game) = &mut self.game {
            game.reader = None;
            game.front = false;
            // It would stay on the picture with old values.
            if let Some(feed) = &mut game.feed {
                feed.hide();
            }
        }
        self.pace(LOOK_MS);
    }

    /// Stops showing and measuring.
    fn leave(&mut self) {
        self.game = None;
        self.windows.hide();
        self.sampler.set(None);
        if let Some(etw) = &mut self.etw {
            etw.watch(None);
        }
        ACTIVE.store(false, Ordering::Relaxed);
    }

    /// The captured game, else a fullscreen one in front, else the one found before. `false` while it
    /// is minimised.
    fn find_game(&mut self) -> bool {
        let captured = self
            .capture
            .as_ref()
            .and_then(|capture| capture.shared.upgrade())
            .and_then(|shared| match shared.source {
                Source::Window(window) => Some((shared.pid, window)),
                Source::Monitor(_) => None,
            });
        let (pid, window) = if let Some((pid, window)) = captured {
            (pid, Some(window))
        } else if let Some((pid, window)) = self.game_in_front() {
            (pid, Some(window))
        } else if let Some(game) = &self.game {
            (game.pid, Some(game.window))
        } else {
            return false;
        };
        if self.game.as_ref().is_some_and(|game| game.pid != pid) {
            self.game = None;
        }
        if self.game.is_none() {
            // The one before may still be on screen.
            self.windows.hide();
            self.renderer.forget();
        }
        match crate::targets::shown_window(pid, window) {
            Some(window) => {
                let game = self.game.get_or_insert_with(|| Game::new(pid, window));
                game.window = window;
                ACTIVE.store(true, Ordering::Relaxed);
                return true;
            }
            None if !crate::targets::has_window(pid) => self.game = None,
            None => {}
        }
        false
    }

    fn game_in_front(&self) -> Option<(u32, isize)> {
        let (window, pid, name) = crate::profiles::application(unsafe { GetForegroundWindow() })?;
        if self.game.as_ref().is_some_and(|game| game.pid == pid) {
            return Some((pid, window.0 as isize));
        }
        let wanted = crate::targets::covers_monitor(window)
            && !crate::hook_policy::excluded(&name)
            && !self.settings.ignore.contains(&program_key(&name))
            && crate::hook_policy::renders(pid, &name);
        wanted.then_some((pid, window.0 as isize))
    }

    /// `false` when nobody can see it.
    fn draw(&mut self) -> Result<bool, String> {
        let Some(game) = &mut self.game else {
            return Ok(false);
        };
        let config = &self.settings.monitor;
        let now = Instant::now();
        let window = HWND(game.window as *mut _);
        let foreground = unsafe { GetForegroundWindow() };
        let application = crate::profiles::application(foreground);
        let front = application
            .as_ref()
            .is_some_and(|(_, pid, _)| *pid == game.pid);
        if front && !game.front {
            // Many games slow down in the background; that says nothing about how they run.
            game.stats.clear();
            if let Some(feed) = &mut game.feed {
                feed.wait_again();
            }
            if matches!(game.way, Way::Asked { .. }) {
                game.way = Way::Asked { since: now };
            }
        }
        game.front = front;
        // Latch's own windows and the shell do not hide it, nor does work on another display.
        let visible = front
            || application.is_none()
            || unsafe {
                MonitorFromWindow(foreground, MONITOR_DEFAULTTONEAREST)
                    != MonitorFromWindow(window, MONITOR_DEFAULTTONEAREST)
            };
        if !visible {
            return Ok(false);
        }
        // Windows' capture sees what is drawn in the game, but not the window.
        let window_only = !config.visible_to_capture
            && (left_just_now()
                || self
                    .capture
                    .as_ref()
                    .and_then(|capture| capture.shared.upgrade())
                    .is_some_and(|shared| shared.backend() == Some("wgc")));
        if window_only != game.window_only {
            game.start_again();
            game.window_only = window_only;
            self.renderer.forget();
        }
        let measured = config.view != MonitorView::Off;

        let accepted = &self.settings.accepted;
        let permitted = *game.permitted.get_or_insert_with(|| {
            crate::profiles::process_name(game.pid).is_ok_and(|name| {
                let accepted = accepted.contains(&program_key(&name));
                crate::hook_policy::may_stay(game.pid, &name, accepted)
            })
        });
        if permitted && !game.hooked && hook_present(game.pid) {
            game.hooked = true;
            if config.draw_in_game && !window_only {
                game.feed = Feed::open(game.pid)
                    .inspect_err(|error| eprintln!("performance monitor in the game: {error}"))
                    .ok();
                if game.feed.is_some() {
                    game.way = Way::Asked { since: now };
                    self.renderer.forget();
                }
            }
        }
        if !measured {
            game.reader = None;
        } else if permitted && game.reader.is_none() {
            game.reader = FrameReader::open(game.pid).ok();
        }

        let full = measured && config.detail == MonitorDetail::Full;
        let mut values = Values {
            frames: if let Some(reader) = &mut game.reader {
                reader.want(if full { WANTED_DLSS } else { WANTED_FRAMES });
                reader.read(&mut game.stats);
                game.stats.values(qpc_100ns())
            } else {
                None
            },
            hardware: self.sampler.values(),
            resolution: game.reader.as_ref().and_then(FrameReader::size),
            dlss: None,
        };
        if let Some(etw) = &mut self.etw {
            let without_hook = measured && game.reader.is_none();
            etw.watch(without_hook.then_some(game.pid));
            if without_hook {
                values.frames = etw.values();
            }
        }
        self.sampler.set(measured.then_some(Wanted {
            pid: game.pid,
            view: config.view,
            detail: config.detail,
        }));
        if full {
            if game
                .libraries_at
                .is_none_or(|before| now - before > LIBRARIES)
            {
                game.libraries_at = Some(now);
                game.libraries = Libraries::of(game.pid);
            }
            let snapshot = game.reader.as_ref().map(FrameReader::dlss);
            values.dlss = game.dlss.values(snapshot, qpc_100ns(), &game.libraries);
        }
        let indicators = indicators(
            &self.settings.indicators,
            self.capture.as_ref(),
            &mut self.progress,
            front,
            now,
        );

        if let Some(feed) = &mut game.feed {
            let answer = match (feed.state(), game.way) {
                (FeedState::Drawing, _) => Answer::Draws,
                (FeedState::Failed(_), _) => Answer::Refuses,
                (FeedState::Silent(since), Way::InGame) if since <= PATIENCE => Answer::Draws,
                // Nothing was to be shown, so the hook had no question to answer.
                (FeedState::Hidden, Way::InGame) => Answer::Draws,
                (FeedState::Hidden, Way::Asked { .. }) => {
                    game.way = Way::Asked { since: now };
                    Answer::Waiting
                }
                (FeedState::Silent(_) | FeedState::Hidden, _) => Answer::Waiting,
            };
            let next = next_way(game.way, answer, front, game.attempts, now);
            if next != game.way {
                match next {
                    Way::Window { .. } => {
                        game.attempts += 1;
                        feed.hide();
                    }
                    Way::InGame => {
                        game.attempts = 0;
                        self.windows.hide();
                    }
                    Way::Asked { .. } => {}
                }
                if !matches!((game.way, next), (Way::Asked { .. }, Way::InGame)) {
                    self.renderer.forget();
                }
                game.way = next;
            }
        }

        let Some(mut screen) = Screen::of(window) else {
            return Ok(false);
        };
        if game.place != (screen.x, screen.y) {
            // The same picture on another display.
            game.place = (screen.x, screen.y);
            self.renderer.forget();
        }
        if let Some(feed) = &mut game.feed
            && game.light_at.is_none_or(|before| now - before > LIGHT)
        {
            game.light_at = Some(now);
            let display = crate::hdr::display_of(Source::Window(game.window));
            let white = if display.hdr {
                display.white_nits as u32
            } else {
                0
            };
            if let Some(shared) = self.capture.as_ref().and_then(|c| c.shared.upgrade()) {
                game.hdr10 = shared.pid == game.pid && shared.hdr10_game.load(Ordering::Relaxed);
            }
            feed.set_light(white, game.hdr10);
        }
        let in_game = !matches!(game.way, Way::Window { .. }) && game.feed.is_some();
        if in_game {
            let mut client = RECT::default();
            let _ = unsafe { GetClientRect(window, &mut client) };
            let shown = (client.right.max(1) as u32, client.bottom.max(1) as u32);
            screen.size = values.resolution.unwrap_or(shown);
            screen.scale = (screen.scale * screen.size.1 as f32 / shown.1 as f32).max(MIN_SCALE);
        }
        let drawing = self
            .renderer
            .draw(&Scene {
                config,
                values: &values,
                indicators: &indicators,
                indicators_position: self.settings.indicators.position,
                theme: self.settings.theme,
                scale: screen.scale,
                screen: screen.size,
            })
            .map_err(|error| error.to_string())?;
        match (drawing, &mut game.feed) {
            (Drawing::Unchanged, _) => {}
            (Drawing::Nothing, feed) => {
                self.windows.hide();
                if let Some(feed) = feed {
                    feed.hide();
                }
            }
            (Drawing::Pictures(pictures), Some(feed)) if in_game => {
                feed.show(&pictures).map_err(|error| error.to_string())?;
            }
            (Drawing::Pictures(pictures), _) => self
                .windows
                .show(&screen, &pictures, config.visible_to_capture)
                .map_err(|error| error.to_string())?,
        }
        self.windows.keep_above(window);
        Ok(true)
    }
}

fn indicators(
    wanted: &StatusIndicators,
    capture: Option<&Capture>,
    progress: &mut Progress,
    front: bool,
    now: Instant,
) -> Indicators {
    let Some((capture, shared)) =
        capture.and_then(|capture| Some((capture, capture.shared.upgrade()?)))
    else {
        return Indicators::default();
    };
    let recording = shared.recording();
    let frames = shared.encoded_frames.load(Ordering::Relaxed);
    let lost = progress.lost(frames, front && recording, now);
    let seconds = capture
        .recording_since
        .map_or(0, |since| (now - since).as_secs());
    Indicators {
        recording: (wanted.recording && recording).then_some(seconds),
        capture_lost: wanted.recording && recording && lost,
        replay: wanted.replay && shared.replay_enabled(),
        microphone: wanted.microphone && shared.microphone_open(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_comes_when_the_hook_does_not_draw_and_goes_when_it_does() {
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        let asked = Way::Asked { since: start };
        assert_eq!(next_way(asked, Answer::Waiting, true, 0, after(2)), asked);
        assert_eq!(
            next_way(asked, Answer::Draws, true, 0, after(2)),
            Way::InGame
        );
        let window = Way::Window { since: after(4) };
        assert_eq!(next_way(asked, Answer::Waiting, true, 0, after(4)), window);
        assert_eq!(next_way(asked, Answer::Refuses, true, 0, after(4)), window);
        // In the background a game may present nothing.
        assert_eq!(next_way(asked, Answer::Waiting, false, 0, after(9)), asked);
        assert_eq!(
            next_way(Way::InGame, Answer::Waiting, false, 0, after(9)),
            Way::InGame
        );
    }

    #[test]
    fn the_hook_is_asked_again_a_few_times() {
        let start = Instant::now();
        let window = Way::Window { since: start };
        let later = start + RETRY + Duration::from_secs(1);
        assert_eq!(next_way(window, Answer::Waiting, true, 1, start), window);
        assert_eq!(
            next_way(window, Answer::Waiting, true, 1, later),
            Way::Asked { since: later }
        );
        assert_eq!(
            next_way(window, Answer::Waiting, true, RETRIES, later),
            window
        );
    }

    #[test]
    fn only_a_picture_that_stands_still_in_front_is_lost() {
        let mut progress = Progress::default();
        let start = Instant::now();
        let after = |seconds| start + Duration::from_secs(seconds);
        assert!(!progress.lost(10, true, start));
        assert!(!progress.lost(11, true, after(6)));
        assert!(!progress.lost(11, true, after(8)));
        assert!(progress.lost(11, true, after(12)));
        assert!(!progress.lost(11, false, after(13)));
        assert!(!progress.lost(11, true, after(14)));
        assert!(progress.lost(11, true, after(20)));
    }
}
