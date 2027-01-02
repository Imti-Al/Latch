//! What a session records from: the live feed and, while the source changes, the one that takes over.
//!
//! A new feed takes over under the video lock with its first frame; only then is the old one closed, so
//! the recording has no gap. The lock is never held while waiting for the hook: std mutexes are unfair,
//! and a callback of Windows' capture would starve.

use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D11::ID3D11Multithread;
use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, HMONITOR, MONITORINFO};
use windows::Win32::System::Threading::{OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, IsWindow};
use windows::core::Interface;

use latch_shared::{FramePacer, NotificationGroup, NotificationKind};

use super::*;
use crate::hdr::Display;
use crate::hook_policy::GameBackend;
use crate::tray;

/// Number of the feed a session starts with.
pub(super) const FIRST: u32 = 1;
/// For attaching to the game, and for the first picture of a new feed.
const PATIENCE: Duration = Duration::from_secs(5);
const RETRY: Duration = Duration::from_secs(1);
/// How long a game may take until it presents.
const LOADING: Duration = Duration::from_secs(300);

/// The hook is in the game, which has presented nothing so far; Windows' capture runs meanwhile.
pub(super) struct LateHook {
    until: Instant,
    /// As decided when the capture was armed: the risk of anti-cheat is accepted for this game.
    despite: bool,
}

impl LateHook {
    pub(super) fn new(despite: bool) -> Self {
        Self {
            until: Instant::now() + LOADING,
            despite,
        }
    }
}

/// Tells a producer that can no longer capture the game from one that only rebuilds its slots.
pub(super) struct FaultWatch {
    count: u32,
    /// Polls that found new faults since the last frame. Not the faults themselves: an engine that
    /// was held up for seconds finds several at once and may still get a frame next.
    strikes: u32,
    since: Instant,
}

impl FaultWatch {
    const SILENCE: Duration = Duration::from_secs(1);

    fn new(count: u32, now: Instant) -> Self {
        Self {
            count,
            strikes: 0,
            since: now,
        }
    }

    /// Called after every poll. A lasting fault is repeated by every producer (the hook every second,
    /// the Vulkan layer four times a second); a game that only pauses has none. Starts anew when true.
    fn lost(&mut self, frame: bool, count: u32, now: Instant) -> bool {
        if frame {
            *self = Self::new(count, now);
            return false;
        }
        if count != self.count {
            self.count = count;
            self.strikes += 1;
        }
        let lost = self.strikes >= 2 && now.duration_since(self.since) >= Self::SILENCE;
        if lost {
            *self = Self::new(count, now);
        }
        lost
    }
}

/// Sees the game come back to the front after another application was there.
#[derive(Default)]
struct ReturnWatch {
    left: bool,
}

impl ReturnWatch {
    /// `front`: whether the game is in front; `None` for Latch and the shell, which say nothing (the
    /// button that switched is one of Latch's).
    fn returned(&mut self, front: Option<bool>) -> bool {
        match front {
            Some(true) => self.left,
            Some(false) => {
                self.left = true;
                false
            }
            None => false,
        }
    }
}

/// What to do about a game source that did not come up.
#[derive(Debug, PartialEq, Eq)]
enum Next {
    /// The game is minimised, or there is nothing else to show.
    Retry,
    TryWgc,
    GiveUp,
}

fn after_failure(shown: bool, by_hook: bool, auto: bool, must: bool) -> Next {
    match (shown, by_hook && auto, must) {
        (false, ..) => Next::Retry,
        (true, true, _) => Next::TryWgc,
        (true, false, true) => Next::Retry,
        (true, false, false) => Next::GiveUp,
    }
}

/// The session's own source, to go back to.
pub(super) struct Game {
    pid: u32,
    source: Source,
    backend: Backend,
    /// How it is captured directly; `None` for Windows' capture.
    hook: Option<GameBackend>,
    process: Option<HANDLE>,
    /// Checks in a row that found no window.
    missing: u32,
    closed: bool,
}

impl Game {
    pub(super) fn new(
        pid: u32,
        source: Source,
        backend: Backend,
        hook: Option<GameBackend>,
    ) -> Self {
        // Protected games may refuse; their window tells then.
        let process = (pid != 0)
            .then(|| unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, pid) }.ok())
            .flatten();
        Self {
            pid,
            source,
            backend,
            hook,
            process,
            missing: 0,
            closed: false,
        }
    }

    /// Its window, unless it is minimised.
    fn window(&self) -> Option<isize> {
        let known = match self.source {
            Source::Window(window) => Some(window),
            Source::Monitor(_) => None,
        };
        crate::targets::shown_window(self.pid, known)
    }

    fn in_front(&self) -> bool {
        crate::profiles::application(unsafe { GetForegroundWindow() })
            .is_some_and(|(_, pid, _)| pid == self.pid)
    }

    /// Asked about once a second. A game may replace its window, so one look is not enough.
    fn has_closed(&mut self) -> bool {
        if let Some(process) = self.process {
            let exited = unsafe { WaitForSingleObject(process, 0) } == WAIT_OBJECT_0;
            // A hooked game goes on without a window, as when it is captured itself.
            if exited || self.hook.is_some() {
                return exited;
            }
        }
        let Source::Window(known) = self.source else {
            return false;
        };
        if is_window(known) {
            self.missing = 0;
        } else if let Some(window) = self.window() {
            self.source = Source::Window(window);
            self.missing = 0;
        } else if crate::targets::has_window(self.pid) {
            self.missing = 0;
        } else {
            self.missing += 1;
        }
        self.missing >= 3
    }
}

impl Drop for Game {
    fn drop(&mut self) {
        if let Some(process) = self.process {
            let _ = unsafe { CloseHandle(process) };
        }
    }
}

fn is_window(window: isize) -> bool {
    unsafe { IsWindow(Some(HWND(window as *mut _))) }.as_bool()
}

/// WGC just stops delivering frames when its window or display goes away.
fn is_there(source: Source, window: Option<isize>) -> bool {
    let connected = match source {
        Source::Window(_) => true,
        Source::Monitor(monitor) => {
            let mut info = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            unsafe { GetMonitorInfoW(HMONITOR(monitor as *mut _), &mut info) }.as_bool()
        }
    };
    connected && window.is_none_or(is_window)
}

#[allow(clippy::large_enum_variant)]
pub(super) enum Feed {
    Hook {
        source: HookSource,
        faults: FaultWatch,
        /// Windows could not take over from it either; said once.
        fallback_failed: bool,
    },
    Wgc {
        wgc: WgcSource,
        source: Source,
        /// The feed ends with this window.
        window: Option<isize>,
        display: Display,
        checked: Instant,
    },
}

impl Feed {
    pub(super) fn hook(source: HookSource) -> Self {
        Self::Hook {
            faults: FaultWatch::new(source.producer_faults().0, Instant::now()),
            source,
            fallback_failed: false,
        }
    }

    pub(super) fn wgc(
        wgc: WgcSource,
        source: Source,
        window: Option<isize>,
        display: Display,
    ) -> Self {
        Self::Wgc {
            wgc,
            source,
            window,
            display,
            checked: Instant::now(),
        }
    }
}

/// Sends the frames of `wgc` to the session as those of `feed`.
pub(super) fn start_wgc(
    wgc: &mut WgcSource,
    video: &Arc<Mutex<Video>>,
    feed: u32,
) -> Result<(), String> {
    let video = video.clone();
    let mut pacer: Option<FramePacer> = None;
    wgc.start(move |texture, width, height, timestamp| {
        let paced = match &mut pacer {
            Some(pacer) => match pacer.select_grid(timestamp) {
                Some(stamp) => Some(stamp),
                None => return,
            },
            None => None,
        };
        let Ok(mut video) = video.lock() else {
            return;
        };
        if !video.admit(feed) {
            return;
        }
        let stamp = match paced {
            Some(stamp) if video.clock.later(stamp) => stamp,
            Some(_) => return,
            None => {
                let stamp = video.clock.first(timestamp);
                let _ = pacer.insert(FramePacer::new(FPS, stamp)).select_grid(stamp);
                stamp
            }
        };
        if let Err(error) = video.submit(texture, width, height, stamp) {
            video.error.get_or_insert(error);
        }
    })
}

#[derive(Clone)]
enum Side {
    Game,
    Second(SecondView),
}

/// Opens a feed on a thread of its own, so that the live one never waits for it.
struct Job {
    wanted: Arc<AtomicBool>,
    hook: bool,
    worker: JoinHandle<Result<Feed, String>>,
}

struct Pending {
    id: u32,
    side: Side,
    by_hook: bool,
    job: Option<Job>,
    feed: Option<Feed>,
    /// The colour stage of a hook feed; one of WGC is handed over by its job.
    input: Option<Input>,
    since: Instant,
    /// Opens (again) at this time.
    open_at: Option<Instant>,
    /// Why the game's hook is given up; the user asked for nothing then.
    lost_hook: Option<String>,
    /// Waits for the first picture of a hook (`Stage::late`); the user asked for nothing.
    late: bool,
    /// The second source is gone, so there is nothing to stay on.
    must: bool,
}

struct Live {
    id: u32,
    side: Side,
    feed: Feed,
}

pub(super) struct Stage<'a> {
    shared: &'a Arc<Shared>,
    video: Arc<Mutex<Video>>,
    live: Live,
    pending: Option<Pending>,
    /// Given up while they were opening; what they still open is closed again.
    abandoned: Vec<Job>,
    late: Option<LateHook>,
    game: Game,
    last_id: u32,
    front: ReturnWatch,
    front_checked: Instant,
    game_checked: Instant,
}

impl<'a> Stage<'a> {
    pub(super) fn new(
        shared: &'a Arc<Shared>,
        video: Arc<Mutex<Video>>,
        feed: Feed,
        game: Game,
    ) -> Self {
        let now = Instant::now();
        Self {
            shared,
            video,
            live: Live {
                id: FIRST,
                side: Side::Game,
                feed,
            },
            pending: None,
            abandoned: Vec::new(),
            late: None,
            game,
            last_id: FIRST,
            front: ReturnWatch::default(),
            front_checked: now,
            game_checked: now,
        }
    }

    /// Changes to the hook as soon as it delivers.
    pub(super) fn wait_for_hook(mut self, late: Option<LateHook>) -> Self {
        if late.is_some() {
            self.late = late;
            self.try_late_hook();
        }
        self
    }

    fn try_late_hook(&mut self) {
        let mut pending = self.pending(Side::Game, true);
        pending.late = true;
        pending.open_at = Some(Instant::now() + RETRY);
        self.pending = Some(pending);
    }

    /// Anti-cheat may have been loaded since the capture was armed, so the checks are made again.
    fn hook_may_come(&self) -> bool {
        self.late.as_ref().is_some_and(|late| {
            Instant::now() < late.until
                && crate::hook_capture::is_waiting(self.game.pid)
                && crate::hook_policy::may_stay(
                    self.game.pid,
                    &self.shared.executable,
                    late.despite,
                )
        })
    }

    /// Records until the session ends.
    pub(super) fn run(mut self, audio: AudioWorkers) -> Result<(), String> {
        let mut result = Ok(());
        while result.is_ok() && !self.shared.stop.load(Ordering::Acquire) {
            match self.turn() {
                Ok(true) => {}
                Ok(false) => break,
                Err(error) => result = Err(error),
            }
        }
        // Nothing may be delivered after the encoder is drained; feeds close without the lock.
        if let Ok(mut video) = self.video.lock() {
            video.live = 0;
            video.next = None;
            let opening = self
                .pending
                .iter()
                .filter_map(|pending| pending.job.as_ref());
            for job in opening.chain(&self.abandoned) {
                job.wanted.store(false, Ordering::Release);
            }
        }
        let Self {
            live,
            pending,
            mut abandoned,
            video,
            ..
        } = self;
        drop(live);
        if let Some(pending) = pending {
            abandoned.extend(pending.job);
        }
        for job in abandoned {
            let _ = job.worker.join();
        }
        let flushed = lock(&video).and_then(|mut video| video.finish());
        let audio = audio.finish();
        result?;
        flushed?;
        audio
    }

    /// One round, at most about 0.1 s; false when the capture has ended.
    fn turn(&mut self) -> Result<bool, String> {
        self.abandoned.retain(|job| !job.worker.is_finished());
        if self.shared.switch_wanted.load(Ordering::Acquire) {
            self.take_request()?;
        }
        if self.pending.is_some() {
            self.advance()?;
        }
        if matches!(self.live.side, Side::Second(_)) && !self.watch_game()? {
            return Ok(false);
        }
        match self.live.feed {
            Feed::Hook { .. } => self.turn_hook(),
            Feed::Wgc { .. } => self.turn_wgc(),
        }
    }

    fn turn_hook(&mut self) -> Result<bool, String> {
        let Feed::Hook { source, faults, .. } = &mut self.live.feed else {
            return Ok(true);
        };
        if source.process_exited() {
            self.shared.note("the captured process exited");
            return Ok(false);
        }
        source.wait(50);
        let mut video = lock(&self.video)?;
        if let Some(error) = video.error.take() {
            return Err(error);
        }
        // Another feed has just taken over; `advance` closes this one.
        if video.live != self.live.id {
            return Ok(true);
        }
        let frame = source.drain(video.encoder.device(), video.encoder.context())?;
        let (count, code) = source.producer_faults();
        let lost = faults.lost(frame.is_some(), count, Instant::now());
        match frame {
            Some(frame) if video.clock.later(frame.timestamp_100ns) => video.submit(
                &frame.texture,
                frame.width,
                frame.height,
                frame.timestamp_100ns,
            )?,
            _ => video.collect_finished()?,
        }
        drop(video);
        if lost && self.pending.is_none() {
            // The encoder, the replay and a running recording go on with Windows' capture.
            let why =
                format!("the game's new swapchain cannot be captured directly (0x{code:08X})");
            match (self.game.backend, self.game.window()) {
                (Backend::Auto, Some(_)) => {
                    let mut pending = self.pending(Side::Game, false);
                    pending.lost_hook = Some(why);
                    self.pending = Some(pending);
                }
                // Minimised, or between two windows: the next faults try again.
                (Backend::Auto, None) => self.fallback_failed(&why, "the game shows no window"),
                _ => self.fallback_failed(&why, "only the hook was asked for"),
            }
        }
        Ok(true)
    }

    fn turn_wgc(&mut self) -> Result<bool, String> {
        let Feed::Wgc {
            wgc,
            source,
            window,
            display,
            checked,
        } = &mut self.live.feed
        else {
            return Ok(true);
        };
        // A display that sleeps may vanish for a while: only a second source gives way then.
        let there = match self.live.side {
            Side::Game => window.is_none_or(is_window),
            Side::Second(_) => is_there(*source, *window),
        };
        if !there {
            match self.live.side {
                Side::Game => {
                    self.shared.note("the captured window closed");
                    return Ok(false);
                }
                Side::Second(_) if self.game.closed => {
                    self.shared.note("the second source closed after the game");
                    return Ok(false);
                }
                Side::Second(_) => self.return_from_closed()?,
            }
        } else if checked.elapsed() >= Duration::from_secs(2) {
            // Games and users switch HDR while a capture runs, and windows move between displays.
            *checked = Instant::now();
            let now = display_of(*source);
            if now != *display {
                *display = now;
                wgc.set_hdr(now.hdr);
                let mut video = lock(&self.video)?;
                if video.live == self.live.id {
                    video.input.set_display(now);
                }
            }
        }
        {
            let mut video = lock(&self.video)?;
            if let Some(error) = video.error.take() {
                return Err(error);
            }
            video.collect_finished()?;
            video.repeat_if_still()?;
        }
        match &self.pending {
            // Its frames are fetched here (`advance`), not delivered.
            Some(Pending {
                feed: Some(Feed::Hook { source, .. }),
                ..
            }) => source.wait(20),
            Some(_) => std::thread::sleep(Duration::from_millis(20)),
            None => std::thread::sleep(Duration::from_millis(100)),
        }
        Ok(true)
    }

    fn take_request(&mut self) -> Result<(), String> {
        // A feed that has just taken over is put in place first (`advance`).
        if lock(&self.video)?.live != self.live.id {
            return Ok(());
        }
        let wanted = {
            let mut switch = self.shared.switch.lock().map_err(|_| "switch lock")?;
            self.shared.switch_wanted.store(false, Ordering::Release);
            switch.wanted.take()
        };
        if self.game.closed {
            // Asked for just before it was known.
            self.publish();
            return Ok(());
        }
        // The change after a lost hook goes on when the game is asked for: it leads there.
        let ours = |pending: &Option<Pending>| {
            pending
                .as_ref()
                .is_some_and(|p| p.lost_hook.is_some() || p.late)
        };
        let next = match (wanted, &self.live.side) {
            (None, _) => return Ok(()),
            (Some(Wanted::Game), Side::Game) if ours(&self.pending) => return Ok(()),
            (Some(Wanted::Game), Side::Game) => None,
            (Some(Wanted::Game), Side::Second(_)) => Some(Side::Game),
            (Some(Wanted::Shown), _) => None,
            (Some(Wanted::Second(view)), Side::Second(live))
                if same_source(view.source, live.source) =>
            {
                None
            }
            (Some(Wanted::Second(view)), _) => Some(Side::Second(view)),
        };
        if !self.cancel()? {
            // It took over in the meantime. Rare; the user sees it and can ask again.
            return Ok(());
        }
        if let Some(side) = next {
            let by_hook = matches!(side, Side::Game) && self.game.hook.is_some();
            self.pending = Some(self.pending(side, by_hook));
        }
        self.publish();
        Ok(())
    }

    fn pending(&mut self, side: Side, by_hook: bool) -> Pending {
        self.last_id += 1;
        Pending {
            id: self.last_id,
            side,
            by_hook,
            job: None,
            feed: None,
            input: None,
            since: Instant::now(),
            open_at: Some(Instant::now()),
            lost_hook: None,
            late: false,
            must: false,
        }
    }

    /// Gives up a change that is under way. False if its feed has taken over already.
    fn cancel(&mut self) -> Result<bool, String> {
        let Some(id) = self.pending.as_ref().map(|pending| pending.id) else {
            return Ok(true);
        };
        let mut video = lock(&self.video)?;
        if video.live == id {
            return Ok(false);
        }
        video.next = None;
        let pending = self.pending.take();
        if let Some(job) = pending.as_ref().and_then(|pending| pending.job.as_ref()) {
            // Under the lock: the job looks at it there before it offers its feed.
            job.wanted.store(false, Ordering::Release);
        }
        drop(video);
        if let Some(pending) = pending {
            self.abandoned.extend(pending.job);
        }
        Ok(true)
    }

    fn open(&self, pending: &Pending) -> Result<Job, String> {
        {
            // Two threads use the device from now on, besides Windows' own.
            let video = lock(&self.video)?;
            if let Ok(shared) = video.encoder.context().cast::<ID3D11Multithread>() {
                let _ = unsafe { shared.SetMultithreadProtected(true) };
            }
        }
        if pending.late && !self.hook_may_come() {
            return Err("the hook has nothing to capture".into());
        }
        let wanted = Arc::new(AtomicBool::new(true));
        let still = wanted.clone();
        let pid = self.game.pid;
        let worker = if pending.by_hook {
            // The policy decided when the capture was armed, and the hook has been in the game since then.
            let vulkan = self.game.hook == Some(GameBackend::VulkanLayer);
            std::thread::spawn(move || {
                let dll = match vulkan {
                    true => None,
                    false => Some(crate::hook_spike::hook_dll_path()?),
                };
                HookSource::attach_while(&still, pid, dll.as_deref(), PATIENCE).map(Feed::hook)
            })
        } else {
            let (source, window) = match &pending.side {
                Side::Second(view) => (view.source, view.window),
                Side::Game => {
                    let window = self.game.window().ok_or("the game shows no window")?;
                    (Source::Window(window), Some(window))
                }
            };
            let (video, id) = (self.video.clone(), pending.id);
            std::thread::spawn(move || {
                with_winrt(|| {
                    crate::monitor::leave_game();
                    let d3d = lock(&video)?.encoder.d3d().clone();
                    let display = display_of(source);
                    let mut wgc = WgcSource::open(&d3d, source, display.hdr)?;
                    {
                        let mut video = lock(&video)?;
                        if !still.load(Ordering::Acquire) {
                            return Err("no longer wanted".into());
                        }
                        video.next = Some((id, Input::new(source, Origin::Wgc, display)));
                    }
                    start_wgc(&mut wgc, &video, id)?;
                    Ok(Feed::wgc(wgc, source, window, display))
                })
            })
        };
        Ok(Job {
            wanted,
            hook: pending.by_hook,
            worker,
        })
    }

    /// Takes the change one step further.
    fn advance(&mut self) -> Result<(), String> {
        let Some(mut pending) = self.pending.take() else {
            return Ok(());
        };
        if pending.open_at.is_some_and(|at| at <= Instant::now()) {
            // Closing a hook capture pauses the hook in the game, also one that was attached since.
            if pending.by_hook && self.abandoned.iter().any(|job| job.hook) {
                self.pending = Some(pending);
                return Ok(());
            }
            pending.open_at = None;
            match self.open(&pending) {
                Ok(job) => pending.job = Some(job),
                Err(error) => return self.failed(pending, error),
            }
        }
        if let Some(job) = pending.job.take_if(|job| job.worker.is_finished()) {
            match job.worker.join() {
                Ok(Ok(feed)) => {
                    if matches!(feed, Feed::Hook { .. }) {
                        let source = self.game.source;
                        let input = Input::new(source, Origin::Hook, display_of(source));
                        pending.input = Some(input);
                    }
                    pending.feed = Some(feed);
                    pending.since = Instant::now();
                }
                Ok(Err(error)) => return self.failed(pending, error),
                Err(_) => return self.failed(pending, "opening it panicked".into()),
            }
        }
        let Some(feed) = &mut pending.feed else {
            self.pending = Some(pending);
            return Ok(());
        };
        let mut video = lock(&self.video)?;
        let mut broken = None;
        if let Feed::Hook { source, faults, .. } = feed {
            match source.drain(video.encoder.device(), video.encoder.context()) {
                Ok(Some(frame)) => {
                    if let Some(mut input) = pending.input.take() {
                        if let Some(mut known) = video.hook_input.take() {
                            known.set_display(display_of(self.game.source));
                            input = known;
                        }
                        video.take_over(pending.id, input);
                    }
                    let stamp = video.clock.first(frame.timestamp_100ns);
                    video.submit(&frame.texture, frame.width, frame.height, stamp)?;
                }
                Ok(None) => {
                    let (count, code) = source.producer_faults();
                    if faults.lost(false, count, Instant::now()) {
                        broken = Some(format!(
                            "the game cannot be captured directly (0x{code:08X})"
                        ));
                    }
                }
                Err(error) => broken = Some(error),
            }
        }
        let live = video.live;
        drop(video);
        let attached = matches!(pending.feed, Some(Feed::Hook { .. }));
        if live == pending.id {
            self.promote(pending);
        } else if let Some(error) = broken {
            return self.failed(pending, error);
        } else if pending.since.elapsed() < PATIENCE {
            self.pending = Some(pending);
        } else if matches!(pending.side, Side::Game)
            && (self.game.window().is_none() || (attached && !self.game.in_front()))
        {
            // A minimised game draws nothing, and some pause in the background; wait as long as it takes.
            pending.since = Instant::now();
            self.pending = Some(pending);
        } else {
            return self.failed(pending, "no picture arrived".into());
        }
        Ok(())
    }

    /// The feed of `pending` delivers: closes the old one.
    fn promote(&mut self, pending: Pending) {
        let Some(feed) = pending.feed else { return };
        let backend = match &feed {
            Feed::Hook { .. } if self.game.hook == Some(GameBackend::VulkanLayer) => "vulkan-layer",
            Feed::Hook { source, .. } => source.label(),
            Feed::Wgc { .. } => "wgc",
        };
        let source = match &feed {
            Feed::Hook { .. } => self.game.source,
            Feed::Wgc { source, .. } => *source,
        };
        self.shared.set_backend(backend);
        self.live = Live {
            id: pending.id,
            side: pending.side,
            feed,
        };
        if let Ok(mut switch) = self.shared.switch.lock() {
            switch.live = source;
        }
        self.publish();
        if let Some(why) = pending.lost_hook {
            // shortcut: Windows' capture then stays until the capture ends, also when the game returns to
            // a swapchain that the hook could take.
            self.game.hook = None;
            self.shared.report(format!("{why}; using WGC"));
            self.notify_switched("Windows capture");
            return;
        }
        if pending.late {
            self.late = None;
            self.game.hook = Some(GameBackend::Hook);
            self.shared
                .note(format_args!("the game presents now; using {backend}"));
            self.notify_switched("the game hook");
            return;
        }
        let (name, text) = match &self.live.side {
            Side::Game => (
                self.shared.executable.as_str(),
                "The game is captured again",
            ),
            Side::Second(view) => {
                self.front = ReturnWatch::default();
                self.game.missing = 0;
                (view.label.as_str(), "Captured instead of the game")
            }
        };
        self.shared
            .note(format_args!("now capturing {name} ({backend})"));
        tray::notify_about(
            Some(NotificationGroup::CaptureSwitched),
            NotificationKind::Info,
            &format!("Now capturing {name}"),
            text,
        );
    }

    /// The game is captured in another way; nobody asked for it.
    fn notify_switched(&self, way: &str) {
        tray::notify_about(
            Some(NotificationGroup::CaptureSwitched),
            NotificationKind::Info,
            "Capture switched",
            &format!("{} is now captured through {way}.", self.shared.executable),
        );
    }

    fn failed(&mut self, mut pending: Pending, error: String) -> Result<(), String> {
        {
            let mut video = lock(&self.video)?;
            if video.live == pending.id {
                return Err(format!("the new source failed: {error}"));
            }
            video.next = None;
        }
        pending.feed = None;
        pending.input = None;
        if let Some(why) = pending.lost_hook {
            self.fallback_failed(&why, &error);
            return Ok(());
        }
        if pending.late {
            if self.hook_may_come() {
                self.try_late_hook();
            } else {
                self.late = None;
                self.shared
                    .report(format!("game hook unavailable ({error}); using WGC"));
            }
            return Ok(());
        }
        let next = match pending.side {
            Side::Second(_) => Next::GiveUp,
            Side::Game => after_failure(
                self.game.window().is_some(),
                pending.by_hook,
                self.game.backend == Backend::Auto,
                pending.must,
            ),
        };
        let name = match &pending.side {
            Side::Game => &self.shared.executable,
            Side::Second(view) => &view.label,
        };
        match next {
            Next::GiveUp => {
                self.shared
                    .report(format!("{name} cannot be captured: {error}"));
                tray::notify_about(
                    Some(NotificationGroup::Problems),
                    NotificationKind::Error,
                    "Source not changed",
                    &format!("{name}: {error}"),
                );
                self.publish();
            }
            next => {
                self.shared
                    .note(format_args!("{name}: {error}; trying again"));
                // A new number: nothing late of the old feed may count as this one's.
                let mut again = self.pending(
                    pending.side,
                    next == Next::Retry && self.game.hook.is_some(),
                );
                again.must = pending.must;
                if next == Next::Retry {
                    again.open_at = Some(Instant::now() + RETRY);
                }
                self.pending = Some(again);
            }
        }
        Ok(())
    }

    fn fallback_failed(&mut self, why: &str, error: &str) {
        if let Feed::Hook {
            fallback_failed, ..
        } = &mut self.live.feed
            && !std::mem::replace(fallback_failed, true)
        {
            self.shared
                .report(format!("{why}, nor by Windows yet ({error})"));
        }
    }

    /// While the second source is captured: its rules. False when the capture ends with the game.
    fn watch_game(&mut self) -> Result<bool, String> {
        if self.game.closed {
            return Ok(true);
        }
        if self.game_checked.elapsed() >= Duration::from_secs(1) {
            self.game_checked = Instant::now();
            if self.game.has_closed() {
                let view_open = match &self.live.side {
                    Side::Second(view) => is_there(view.source, view.window),
                    Side::Game => false,
                };
                if !self.shared.keep_after_game.load(Ordering::Relaxed) || !view_open {
                    self.shared.note("the game closed");
                    return Ok(false);
                }
                self.shared.note("the game closed; the second source stays");
                if let Side::Second(view) = &self.live.side {
                    tray::notify_about(
                        Some(NotificationGroup::Capture),
                        NotificationKind::Info,
                        &format!("Still capturing {}", view.label),
                        "The game has closed",
                    );
                }
                self.game.closed = true;
                self.cancel()?;
                self.publish();
                return Ok(true);
            }
        }
        if self.front_checked.elapsed() >= Duration::from_millis(250) {
            self.front_checked = Instant::now();
            let front = crate::profiles::application(unsafe { GetForegroundWindow() });
            let returned = self
                .front
                .returned(front.map(|(_, pid, _)| pid == self.game.pid));
            if returned
                && self.pending.is_none()
                && self.shared.return_with_game.load(Ordering::Relaxed)
            {
                // Once per return: a failure or a cancelled change is not repeated by itself.
                self.front = ReturnWatch::default();
                self.pending = Some(self.pending(Side::Game, self.game.hook.is_some()));
                self.publish();
            }
        }
        Ok(true)
    }

    /// The chosen window or display is gone: only the game is left to show.
    fn return_from_closed(&mut self) -> Result<(), String> {
        match &mut self.pending {
            Some(Pending {
                side: Side::Game,
                must,
                ..
            }) => *must = true,
            // Another second source is on its way.
            Some(_) => {}
            None => {
                self.shared
                    .note("the second source closed; back to the game");
                let mut pending = self.pending(Side::Game, self.game.hook.is_some());
                pending.must = true;
                self.pending = Some(pending);
                self.publish();
            }
        }
        Ok(())
    }

    /// Tells commands and status what is captured.
    fn publish(&self) {
        if let Ok(mut switch) = self.shared.switch.lock() {
            switch.second = match &self.live.side {
                Side::Game => None,
                Side::Second(view) => Some(view.label.clone()),
            };
            switch.game_closed = self.game.closed;
            // A request that was not taken yet has said it already.
            if switch.wanted.is_none() {
                switch.switching = self
                    .pending
                    .as_ref()
                    .is_some_and(|pending| pending.lost_hook.is_none() && !pending.late);
            }
        }
    }
}

fn lock(video: &Mutex<Video>) -> Result<std::sync::MutexGuard<'_, Video>, String> {
    video.lock().map_err(|_| "video lock poisoned".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_repeated_faults_without_a_frame_end_the_hook() {
        let start = Instant::now();
        let at = |ms| start + Duration::from_millis(ms);
        // A game that pauses has no faults, however long it takes.
        let mut watch = FaultWatch::new(3, start);
        assert!(!watch.lost(false, 3, at(60_000)));
        // One rebuild: a fault, then frames again. The next rebuild starts from nothing.
        assert!(!watch.lost(false, 4, at(60_050)));
        assert!(!watch.lost(true, 4, at(61_000)));
        assert!(!watch.lost(false, 5, at(63_000)));
        // Several faults found at once are one sighting; the same count again is none.
        let mut watch = FaultWatch::new(0, start);
        assert!(!watch.lost(false, 7, at(5_000)));
        assert!(!watch.lost(false, 7, at(6_000)));
        // Lasting faults, but never within the first second.
        let mut watch = FaultWatch::new(0, start);
        assert!(!watch.lost(false, 1, at(250)));
        assert!(!watch.lost(false, 2, at(500)));
        assert!(watch.lost(false, 2, at(1_000)));
        // If nothing could take over, it asks again only after new faults.
        assert!(!watch.lost(false, 2, at(9_000)));
        assert!(!watch.lost(false, 3, at(9_250)));
        assert!(watch.lost(false, 4, at(9_500)));
    }

    #[test]
    fn the_game_returns_only_after_another_application_was_in_front() {
        let mut watch = ReturnWatch::default();
        // Switched with the shortcut in the game, or with a button of Latch.
        assert!(
            !watch.returned(Some(true)) && !watch.returned(None) && !watch.returned(Some(true))
        );
        assert!(!watch.returned(Some(false)) && !watch.returned(None));
        assert!(watch.returned(Some(true)));
    }

    #[test]
    fn a_failed_return_waits_falls_back_or_ends() {
        // A minimised game is waited for, whatever failed.
        assert_eq!(after_failure(false, true, true, false), Next::Retry);
        assert_eq!(after_failure(false, false, true, false), Next::Retry);
        assert_eq!(after_failure(true, true, true, false), Next::TryWgc);
        // Only the hook was asked for.
        assert_eq!(after_failure(true, true, false, false), Next::GiveUp);
        assert_eq!(after_failure(true, false, true, false), Next::GiveUp);
        // Nothing to stay on.
        assert_eq!(after_failure(true, false, true, true), Next::Retry);
        assert_eq!(after_failure(true, true, false, true), Next::Retry);
    }
}
