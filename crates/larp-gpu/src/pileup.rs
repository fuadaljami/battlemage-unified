//! Backpressure for GPU-complete lists awaiting CPU retirement.
//! The relay adds flights before enqueue, the lander subtracts after recycle.

use std::sync::atomic::{AtomicU64, Ordering::{AcqRel, Acquire, Release}};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

const DEFAULT_LISTS: u64 = 1024;
const DEFAULT_LISTS2: u64 = 4096;
const ASK_WAIT: Duration = Duration::from_millis(5);
const FRAME_WAIT: Duration = Duration::from_millis(100);
const EARLY: u64 = 1 << 63;
const WAIT: u64 = 1 << 62;
const COUNT: u64 = WAIT - 1;

#[derive(Default)]
struct Budget {
    frame: u64,
    spent: Duration,
}

pub(crate) struct Guard {
    // One modification order for the count and both hysteresis bits.
    state: AtomicU64,
    epoch: AtomicU64,
    budget: Mutex<Budget>,
    back: Condvar,
}

pub(crate) static GUARD: Guard = Guard::new();

impl Guard {
    const fn new() -> Self {
        Self {
            state: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            budget: Mutex::new(Budget { frame: 0, spent: Duration::ZERO }),
            back: Condvar::new(),
        }
    }

    fn change(&self, n: u64, add: bool) -> (u64, u64) {
        let next = |old: u64| {
            let count = old & COUNT;
            let count = if add { count + n } else { count - n };
            let mut new = count;
            for (bit, high) in [(EARLY, DEFAULT_LISTS), (WAIT, DEFAULT_LISTS2)] {
                if count >= high || (old & bit != 0 && count >= high / 2) {
                    new |= bit;
                }
            }
            new
        };
        let old = self.state.fetch_update(AcqRel, Acquire, |old| Some(next(old))).unwrap();
        (old, next(old))
    }

    pub(crate) fn landed(&self, n: u64) -> bool {
        let (old, new) = self.change(n, true);
        if old & EARLY == 0 && new & EARLY != 0 {
            self.epoch.fetch_add(1, Release);
        }
        new & EARLY != 0
    }

    pub(crate) fn epoch(&self) -> u64 {
        self.epoch.load(Acquire)
    }

    pub(crate) fn reset(&self, n: u64) {
        let (old, _) = self.change(n, false);
        if old & WAIT != 0 {
            // Recycle has released every pool lock. Pair with the predicate
            // check so a return between the check and sleep cannot be lost.
            let _guard = self.budget.lock().unwrap_or_else(|e| e.into_inner());
            self.back.notify_all();
        }
    }

    pub(crate) fn early(&self) -> bool {
        self.state.load(Acquire) & EARLY != 0
    }

    pub(crate) fn waiting(&self) -> bool {
        self.state.load(Acquire) & WAIT != 0
    }

    fn wait(&self, frame: u64, ask: Duration, ready: impl Fn() -> bool) -> bool {
        let start = Instant::now();
        let mut budget = self.budget.lock().unwrap_or_else(|e| e.into_inner());
        if frame > budget.frame {
            *budget = Budget { frame, ..Budget::default() };
        }
        let limit = ask.min(FRAME_WAIT.saturating_sub(budget.spent));
        if limit.is_zero() || frame != budget.frame {
            return false;
        }
        // Reserve before sleeping so concurrent asks share the frame limit.
        budget.spent += limit;
        let met = loop {
            if ready() {
                break true;
            }
            let left = limit.saturating_sub(start.elapsed());
            if left.is_zero() || !self.waiting() {
                break false;
            }
            budget = self.back.wait_timeout(budget, left).unwrap_or_else(|e| e.into_inner()).0;
        };
        if budget.frame == frame {
            budget.spent -= limit.saturating_sub(start.elapsed());
        }
        met
    }
}

/// Enter without any pool or line lock. The predicate only samples the
/// matching idle pool and must release it before returning.
pub(crate) fn list_wait(ready: impl Fn() -> bool) -> bool {
    GUARD.waiting() && GUARD.wait(crate::queue::presented(), ASK_WAIT, ready)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::thread;

    #[test]
    fn hysteresis_and_epoch() {
        let g = Guard::new();
        assert!(!g.landed(1023));
        assert!(g.landed(1));
        assert!(g.landed(3071));
        assert!(!g.waiting());
        assert!(g.landed(1));
        assert!(g.waiting());
        g.reset(2048);
        assert!(g.waiting());
        g.reset(1);
        assert!(!g.waiting());
        g.reset(1535);
        assert!(g.landed(0));
        g.reset(1);
        assert!(!g.landed(0));
        assert!(g.landed(513));
        assert_eq!(g.epoch(), 2);
    }

    #[test]
    fn racing_resets_never_lose_a_threshold_crossing() {
        let g = Guard::new();
        let sync = std::sync::Barrier::new(2);
        thread::scope(|s| {
            s.spawn(|| {
                for _ in 0..2000 {
                    sync.wait();
                    g.reset(4096);
                    sync.wait();
                }
            });
            let mut epoch = 0;
            for _ in 0..2000 {
                g.landed(4096);
                sync.wait();
                g.landed(4096);
                sync.wait();
                assert_eq!(g.state.load(Acquire), EARLY | WAIT | 4096);
                assert!(g.epoch() > epoch);
                epoch = g.epoch();
                g.reset(4096);
            }
        });
    }

    #[test]
    fn wait_times_out_and_obeys_frame_budget() {
        let g = Guard::new();
        g.landed(4096);
        let start = Instant::now();
        assert!(!g.wait(1, ASK_WAIT, || false));
        assert!(start.elapsed() >= ASK_WAIT);
        g.budget.lock().unwrap().spent = FRAME_WAIT;
        assert!(!g.wait(1, ASK_WAIT, || panic!("budget exhausted")));
        assert!(g.wait(2, ASK_WAIT, || true));
    }

    #[test]
    fn recycle_wakes_waiter_and_disables_waiting() {
        let g = Guard::new();
        g.landed(4096);
        let (tx, rx) = std::sync::mpsc::channel();
        thread::scope(|s| {
            let guard = &g;
            s.spawn(move || {
                rx.recv().unwrap();
                guard.reset(4096);
            });
            assert!(g.wait(1, FRAME_WAIT, || {
                tx.send(()).ok();
                !g.waiting()
            }));
            assert!(g.budget.lock().unwrap().spent < FRAME_WAIT);
        });
    }
}
