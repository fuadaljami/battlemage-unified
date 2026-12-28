//! One FIFO for synchronous access and accepted background commits.
//! The mutex protects admission and turn changes only, never disk I/O.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use super::super::xasync::{self, Background as Task};
use super::{HRESULT, S_OK};

struct Job {
    ticket: u64,
    // Publishes status and returns any work that can run title code.
    run: Box<dyn FnOnce(Turn<'_>) -> Option<Task> + Send>,
}

#[derive(Default)]
struct State {
    issued: u64,
    finished: u64,
    last_save: u64,
    deadline: Option<Instant>,
    pending: VecDeque<Job>,
    draining: bool,
}

pub(super) struct Order {
    state: Mutex<State>,
    changed: Condvar,
    // Host dispatch is never inline. Tests can inject launch failures.
    launch: fn(Task) -> Result<(), Task>,
}

impl Default for Order {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            changed: Condvar::new(),
            launch: xasync::background,
        }
    }
}

pub(super) struct Turn<'a>(&'a Order);

impl Order {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait(&self, ticket: u64) -> Turn<'_> {
        let _ready = self
            .changed
            .wait_while(self.lock(), |s| s.finished != ticket)
            .unwrap_or_else(|e| e.into_inner());
        Turn(self)
    }

    pub(super) fn enter(&self) -> Turn<'_> {
        let mut state = self.lock();
        let ticket = state.issued;
        state.issued += 1;
        drop(state);
        self.wait(ticket)
    }

    /// Register under the ticket lock. As soon as registration publishes
    /// E_PENDING, cancellation may run a callback that reads or deletes.
    /// It cannot acquire a ticket ahead of this save. Registration itself
    /// must only register the call, never run a completion.
    pub(super) fn schedule<F>(
        self: &Arc<Self>,
        register: impl FnOnce() -> Result<F, HRESULT>,
        apply: impl FnOnce(Turn<'_>) -> HRESULT + Send + 'static,
    ) -> HRESULT
    where
        F: FnOnce(HRESULT) -> Option<Task> + Send + 'static,
    {
        let mut state = self.lock();
        let publish = match register() {
            Ok(publish) => publish,
            Err(hr) => return hr,
        };
        let start_drainer = || {
            let order = self.clone();
            (self.launch)(Box::new(move || order.drain()))
        };
        if state.deadline.is_some() || (!state.draining && start_drainer().is_err()) {
            // No ticket was issued. The block is registered, so report
            // failure through the exact call, even if it was already canceled.
            drop(state);
            if let Some(deliver) = publish(xasync::E_ABORT) {
                deliver();
            }
            return S_OK;
        }

        let ticket = state.issued;
        state.issued += 1;
        state.last_save = state.issued;
        state.draining = true;
        state.pending.push_back(Job {
            ticket,
            run: Box::new(move |turn| publish(apply(turn))),
        });
        S_OK
    }

    fn drain(&self) {
        let mut deferred = Vec::new();
        loop {
            let mut state = self.lock();
            let Some(job) = state.pending.pop_front() else {
                // Retire atomically with the empty check. The next submission
                // will start its own drainer even if a fallback blocks here.
                state.draining = false;
                break;
            };
            drop(state);
            if let Some(deliver) = (job.run)(self.wait(job.ticket))
                && let Err(deliver) = (self.launch)(deliver)
            {
                deferred.push(deliver);
            }
        }
        // Every result is published and the drainer has retired. A refused
        // callback can now wait for a later status or reenter the FIFO.
        for deliver in deferred {
            deliver();
        }
    }

    /// Wait only for the saves accepted so far and leave admission open.
    #[allow(dead_code)]
    pub(super) fn flush(&self, grace: Duration) -> bool {
        let state = self.lock();
        let through = state.last_save;
        let (state, _) = self
            .changed
            .wait_timeout_while(state, grace, |s| s.finished < through)
            .unwrap_or_else(|e| e.into_inner());
        state.finished >= through
    }

    /// Seal admission and wait only through the last accepted commit.
    #[allow(dead_code)]
    pub(super) fn shutdown(&self, grace: Duration) -> bool {
        let mut state = self.lock();
        let deadline = *state.deadline.get_or_insert_with(|| Instant::now() + grace);
        let (state, _) = self
            .changed
            .wait_timeout_while(
                state,
                deadline.saturating_duration_since(Instant::now()),
                |s| s.finished < s.last_save,
            )
            .unwrap_or_else(|e| e.into_inner());
        state.finished >= state.last_save
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.lock().finished += 1;
        self.0.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(10);

    fn callback(f: impl FnOnce(HRESULT) + Send + 'static) -> impl FnOnce(HRESULT) -> Option<Task> {
        move |hr| -> Option<Task> { Some(Box::new(move || f(hr))) }
    }

    #[test]
    fn a_console_signal_waits_only_for_accepted_writes_and_does_not_seal_admission() {
        let order = Order::default();
        let turn = order.enter();
        assert!(order.flush(Duration::ZERO));
        order.lock().last_save = 1;
        assert!(!order.flush(Duration::ZERO));
        drop(turn);
        assert!(order.flush(Duration::ZERO));
        assert!(order.lock().deadline.is_none());
    }

    #[test]
    fn rejected_launch_completes_outside_the_lock_without_a_ticket() {
        let order = Arc::new(Order {
            launch: Err,
            ..Order::default()
        });
        let (send, received) = mpsc::channel();
        let check = order.clone();
        assert_eq!(
            order.schedule(
                || Ok(callback(move |hr| {
                    assert!(check.state.try_lock().is_ok());
                    send.send(hr).unwrap();
                })),
                |_| unreachable!(),
            ),
            S_OK
        );
        assert_eq!(received.recv_timeout(TIMEOUT).unwrap(), xasync::E_ABORT);
        assert_eq!(order.lock().issued, 0);
        let _reader = order.enter();
        assert!(order.shutdown(Duration::ZERO));
    }
}
