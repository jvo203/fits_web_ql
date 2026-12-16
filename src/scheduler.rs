//! A minimal single-threaded task scheduler (a replacement for the unmaintained `timer` crate).
//!
//! All the tasks run sequentially on one dedicated scheduler thread, just like with `timer::Timer`.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{self, AtomicBool, AtomicU64};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

type Task = Box<dyn FnMut() + Send>;

struct Entry {
    due: Instant,
    seq: u64,
    interval: Option<Duration>,
    cancelled: Option<Arc<AtomicBool>>,
    task: Task,
}

// BinaryHeap is a max-heap: reverse the ordering so that the earliest (due, seq) comes first
impl Ord for Entry {
    fn cmp(&self, other: &Self) -> Ordering {
        (other.due, other.seq).cmp(&(self.due, self.seq))
    }
}

impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Entry {
    fn eq(&self, other: &Self) -> bool {
        self.due == other.due && self.seq == other.seq
    }
}

impl Eq for Entry {}

/// Cancels a repeating task when dropped.
pub struct Guard {
    cancelled: Arc<AtomicBool>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.cancelled.store(true, atomic::Ordering::SeqCst);
    }
}

/// Dropping the scheduler stops its thread; any pending tasks are discarded.
pub struct Scheduler {
    tx: Sender<Entry>,
    seq: AtomicU64,
}

impl Scheduler {
    pub fn new() -> Scheduler {
        let (tx, rx) = mpsc::channel::<Entry>();

        thread::Builder::new()
            .name("scheduler".to_owned())
            .spawn(move || {
                let mut queue: BinaryHeap<Entry> = BinaryHeap::new();

                loop {
                    // wait for a new task or until the earliest task is due
                    let received = match queue.peek() {
                        Some(next) => {
                            let timeout = next.due.saturating_duration_since(Instant::now());
                            rx.recv_timeout(timeout)
                        }
                        None => rx.recv().map_err(|_| RecvTimeoutError::Disconnected),
                    };

                    match received {
                        Ok(entry) => {
                            queue.push(entry);
                            continue;
                        }
                        Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => break,
                    }

                    // run all the tasks that are due
                    let now = Instant::now();

                    while queue.peek().map_or(false, |next| next.due <= now) {
                        let mut entry = queue.pop().unwrap();

                        let is_cancelled = |entry: &Entry| {
                            entry
                                .cancelled
                                .as_ref()
                                .map_or(false, |c| c.load(atomic::Ordering::SeqCst))
                        };

                        if is_cancelled(&entry) {
                            continue;
                        }

                        // do not let a panicking task bring down the scheduler thread
                        if panic::catch_unwind(AssertUnwindSafe(|| (entry.task)())).is_err() {
                            println!("[scheduler]: a scheduled task has panicked");
                        }

                        if let Some(interval) = entry.interval {
                            if !is_cancelled(&entry) {
                                // keep a fixed cadence, but never try to catch up on missed runs
                                entry.due = (entry.due + interval).max(Instant::now());
                                queue.push(entry);
                            }
                        }
                    }
                }
            })
            .expect("failed to spawn the scheduler thread");

        Scheduler {
            tx,
            seq: AtomicU64::new(0),
        }
    }

    fn submit(&self, entry: Entry) {
        if self.tx.send(entry).is_err() {
            println!("[scheduler]: the scheduler thread is not running, a task has been dropped");
        }
    }

    fn next_seq(&self) -> u64 {
        self.seq.fetch_add(1, atomic::Ordering::Relaxed)
    }

    /// Runs `task` once, after `delay`.
    pub fn schedule_with_delay<F>(&self, delay: Duration, task: F)
    where
        F: FnOnce() + Send + 'static,
    {
        let mut task = Some(task);

        self.submit(Entry {
            due: Instant::now() + delay,
            seq: self.next_seq(),
            interval: None,
            cancelled: None,
            task: Box::new(move || {
                if let Some(task) = task.take() {
                    task();
                }
            }),
        });
    }

    /// Runs `task` every `interval` (the first run is after one `interval`) until the returned guard is dropped.
    pub fn schedule_repeating<F>(&self, interval: Duration, task: F) -> Guard
    where
        F: FnMut() + Send + 'static,
    {
        let cancelled = Arc::new(AtomicBool::new(false));

        self.submit(Entry {
            due: Instant::now() + interval,
            seq: self.next_seq(),
            interval: Some(interval),
            cancelled: Some(cancelled.clone()),
            task: Box::new(task),
        });

        Guard { cancelled }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn delayed_tasks_run_in_order() {
        let scheduler = Scheduler::new();
        let (tx, rx) = mpsc::channel();

        for (i, ms) in [(2, 60u64), (0, 20), (1, 40)] {
            let tx = tx.clone();
            scheduler.schedule_with_delay(Duration::from_millis(ms), move || tx.send(i).unwrap());
        }

        let order: Vec<i32> = (0..3)
            .map(|_| rx.recv_timeout(Duration::from_secs(2)).unwrap())
            .collect();
        assert_eq!(order, vec![0, 1, 2]);
    }

    #[test]
    fn repeating_task_stops_when_guard_is_dropped() {
        let scheduler = Scheduler::new();
        let count = Arc::new(AtomicUsize::new(0));
        let c = count.clone();

        let guard = scheduler.schedule_repeating(Duration::from_millis(10), move || {
            c.fetch_add(1, atomic::Ordering::SeqCst);
        });

        thread::sleep(Duration::from_millis(100));
        drop(guard);
        let after_drop = count.load(atomic::Ordering::SeqCst);
        assert!(after_drop >= 3, "ran only {} times", after_drop);

        thread::sleep(Duration::from_millis(60));
        assert!(count.load(atomic::Ordering::SeqCst) <= after_drop + 1);
    }

    #[test]
    fn a_panicking_task_does_not_stop_the_scheduler() {
        let scheduler = Scheduler::new();
        let (tx, rx) = mpsc::channel();

        scheduler.schedule_with_delay(Duration::from_millis(5), || panic!("boom"));
        scheduler.schedule_with_delay(Duration::from_millis(20), move || tx.send(()).unwrap());

        assert!(rx.recv_timeout(Duration::from_secs(2)).is_ok());
    }
}
