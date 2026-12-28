//! Sends files one after the other on a thread of its own.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::{Provider, Refusal};

/// One file for one destination.
#[derive(Clone)]
pub struct Task {
    pub file: PathBuf,
    /// Its id.
    pub destination: String,
    pub name: String,
    pub provider: String,
    pub credential: String,
}

pub struct Outcome {
    pub task: Task,
    /// Of the file in bytes, 0 if it is not there.
    pub size: u64,
    pub result: Result<(), Refusal>,
}

pub enum Event {
    Progress {
        file: String,
        /// Of the destination.
        name: String,
        number: usize,
        count: usize,
        /// Of all tasks added since the queue was idle.
        share: f32,
    },
    Done(Outcome),
    Idle,
}

type Find = fn(&str) -> Option<&'static dyn Provider>;

#[derive(Default)]
struct State {
    /// Tasks added and done since the queue was idle.
    count: usize,
    done: usize,
    /// Those that were neither done nor cancelled.
    left: usize,
    /// Set to cancel the tasks that were added with it.
    cancelled: Arc<AtomicBool>,
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

type Waiting = (Task, Arc<AtomicBool>);

pub struct Queue {
    state: Arc<Mutex<State>>,
    tasks: Sender<Waiting>,
}

impl Queue {
    /// `report` is called on the thread of the queue.
    pub fn start(report: impl Fn(Event) + Send + 'static) -> Queue {
        Self::with(super::provider, report)
    }

    fn with(find: Find, report: impl Fn(Event) + Send + 'static) -> Queue {
        let state = Arc::<Mutex<State>>::default();
        let (tasks, waiting) = mpsc::channel();
        let shared = state.clone();
        std::thread::spawn(move || work(&shared, &waiting, find, &report));
        Queue { state, tasks }
    }

    pub fn add(&self, tasks: Vec<Task>) {
        let mut state = lock(&self.state);
        for task in tasks {
            if self.tasks.send((task, state.cancelled.clone())).is_ok() {
                state.count += 1;
                state.left += 1;
            }
        }
    }

    /// The running task and all that wait.
    pub fn cancel(&self) {
        let mut state = lock(&self.state);
        std::mem::take(&mut state.cancelled).store(true, Ordering::Relaxed);
        state.left = 0;
    }

    /// Something is still to be sent. A cancelled task can need a while until its connection ends.
    pub fn sending(&self) -> bool {
        lock(&self.state).left > 0
    }

    pub fn busy(&self) -> bool {
        lock(&self.state).count > 0
    }
}

fn work(state: &Mutex<State>, waiting: &Receiver<Waiting>, find: Find, report: &dyn Fn(Event)) {
    // Ends when the queue is dropped.
    for (task, cancelled) in waiting {
        let size = task.file.metadata().map(|file| file.len());
        let result = if cancelled.load(Ordering::Relaxed) {
            Err(Refusal::Cancelled)
        } else if size.is_err() {
            Err(Refusal::Failed("The file no longer exists.".into()))
        } else {
            send(state, &task, &cancelled, find, report)
        };
        let size = size.unwrap_or(0);
        report(Event::Done(Outcome { task, size, result }));
        let idle = {
            let mut state = lock(state);
            state.done += 1;
            if !cancelled.load(Ordering::Relaxed) {
                state.left -= 1;
            }
            let idle = state.done == state.count;
            if idle {
                (state.done, state.count) = (0, 0);
            }
            idle
        };
        if idle {
            report(Event::Idle);
        }
    }
}

fn send(
    state: &Mutex<State>,
    task: &Task,
    cancelled: &AtomicBool,
    find: Find,
    report: &dyn Fn(Event),
) -> Result<(), Refusal> {
    let Some(provider) = find(&task.provider) else {
        return Err(Refusal::Failed(
            "This version of Latch cannot send to this kind of destination.".into(),
        ));
    };
    let file = task.file.file_name().unwrap_or_default().to_string_lossy();
    let mut shown = None;
    let mut progress = |part: f32| {
        let (done, count) = {
            let state = lock(state);
            (state.done, state.count)
        };
        let share = (done as f32 + part.clamp(0.0, 1.0)) / count as f32;
        let now = Some((count, (share * 100.0) as u32));
        if now != shown {
            shown = now;
            report(Event::Progress {
                file: file.clone().into_owned(),
                name: task.name.clone(),
                number: done + 1,
                count,
                share,
            });
        }
    };
    progress(0.0);
    provider.send(&task.credential, &task.file, &mut progress, cancelled)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use super::super::Connected;
    use super::*;

    /// The credential says what happens: "ok", "fail", or "wait" until cancelled.
    struct Fake;

    impl Provider for Fake {
        fn id(&self) -> &'static str {
            "fake"
        }
        fn name(&self) -> &'static str {
            "Fake"
        }
        fn limit(&self) -> u64 {
            1 << 20
        }
        fn can_connect(&self) -> bool {
            false
        }
        fn connect(&self, _: &AtomicBool) -> Result<Connected, String> {
            Err(String::new())
        }
        fn from_link(&self, _: &str) -> Option<Connected> {
            None
        }
        fn send(
            &self,
            credential: &str,
            _: &Path,
            progress: &mut dyn FnMut(f32),
            cancelled: &AtomicBool,
        ) -> Result<(), Refusal> {
            match credential {
                "fail" => Err(Refusal::Gone),
                "wait" => {
                    while !cancelled.load(Ordering::Relaxed) {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(Refusal::Cancelled)
                }
                _ => {
                    for step in 0..=1000 {
                        progress(step as f32 / 1000.0);
                    }
                    Ok(())
                }
            }
        }
        fn check(&self, _: &str) -> Result<(), Refusal> {
            Ok(())
        }
        fn delete(&self, _: &str) -> Result<(), String> {
            Ok(())
        }
    }

    fn fake(id: &str) -> Option<&'static dyn Provider> {
        (id == "fake").then_some(&Fake)
    }

    fn queue() -> (Queue, Receiver<Event>) {
        let (events, seen) = mpsc::channel();
        let queue = Queue::with(fake, move |event| drop(events.send(event)));
        (queue, seen)
    }

    /// A task for a file that exists, named after what the fake does.
    fn task(credential: &str) -> Task {
        Task {
            file: std::env::current_exe().unwrap(),
            destination: credential.into(),
            name: credential.into(),
            provider: "fake".into(),
            credential: credential.into(),
        }
    }

    fn next(seen: &Receiver<Event>) -> Event {
        seen.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    /// The outcomes until `Idle`.
    fn finish(seen: &Receiver<Event>) -> Vec<Outcome> {
        let mut outcomes = Vec::new();
        loop {
            match next(seen) {
                Event::Done(outcome) => outcomes.push(outcome),
                Event::Idle => return outcomes,
                Event::Progress { .. } => (),
            }
        }
    }

    #[test]
    fn tasks_run_in_order_and_one_that_fails_does_not_stop_the_others() {
        let (queue, seen) = queue();
        let mut missing = task("ok");
        missing.file = "no such file".into();
        let mut unknown = task("ok");
        unknown.provider = "other".into();
        queue.add(vec![task("fail"), missing, unknown, task("ok")]);
        let outcomes = finish(&seen);
        assert!(!queue.busy() && outcomes.len() == 4);
        assert_eq!(outcomes[0].result, Err(Refusal::Gone));
        assert!(matches!(outcomes[1].result, Err(Refusal::Failed(_))));
        assert_eq!(outcomes[1].size, 0);
        assert!(matches!(outcomes[2].result, Err(Refusal::Failed(_))));
        assert_eq!(outcomes[3].result, Ok(()));
        assert!(outcomes[3].size > 0);
    }

    #[test]
    fn progress_covers_all_tasks_once_per_percent() {
        let (queue, seen) = queue();
        queue.add(vec![task("ok"), task("ok")]);
        let (mut shares, mut numbers) = (Vec::new(), Vec::new());
        loop {
            match next(&seen) {
                Event::Progress {
                    number,
                    count,
                    share,
                    ..
                } => {
                    assert_eq!(count, 2);
                    numbers.push(number);
                    shares.push(share);
                }
                Event::Done(_) => (),
                Event::Idle => break,
            }
        }
        assert!(shares.len() <= 102 && shares.is_sorted());
        assert_eq!((shares[0], shares.last()), (0.0, Some(&1.0)));
        assert_eq!((numbers[0], numbers.last()), (1, Some(&2)));
    }

    #[test]
    fn cancel_ends_the_running_and_the_waiting_tasks() {
        let (queue, seen) = queue();
        queue.add(vec![task("wait"), task("ok")]);
        assert!(matches!(next(&seen), Event::Progress { .. }));
        assert!(queue.busy());
        assert!(queue.sending());
        queue.cancel();
        assert!(!queue.sending(), "nothing is lost by closing now");
        let outcomes = finish(&seen);
        assert_eq!(outcomes.len(), 2);
        assert!(
            outcomes
                .iter()
                .all(|one| one.result == Err(Refusal::Cancelled))
        );
        queue.add(vec![task("ok")]);
        assert_eq!(finish(&seen)[0].result, Ok(()));
    }
}
