//! How the run ends on a host GPU failure, and how waits for the card stay
//! bounded on the way there.
//!
//! * [`raise`]: a one-way fatal latch, readable without any lock, plus a
//!   manual-reset event set with it, so an OS wait anywhere wakes at once
//!   ([`wait_for_card`] waits on the card's event *and* this one).
//! * [`claim`]: the first failing thread reports; after a confirmed removal
//!   any other stays where it is, with what it holds (`#2246`: no command
//!   memory let go), until the process ends. A thread started before the device ([`prepare`]) ends the
//!   process if a report after a confirmed removal stands too long, and does
//!   nothing else (no log, no lock). The vkd3d-proton report wait and
//!   Aftermath's dump extend that limit.
//! * [`wait_for_card`]: a wait for a fence value in slices of at most
//!   [`SLICE_MS`]. Only `completed >= target`, with `completed != u64::MAX`
//!   and a device that still answers `S_OK`, is success; the latch, a MAX
//!   fence, a removal or a failed OS wait each end it. A healthy slow wait
//!   is said at 10 s and again every 60 s, and goes on: there is no hard
//!   timeout for a live GPU.
//! * [`wait_live`]: the same rule for condition-variable waits on the line
//!   of flights: wait only while live and incomplete; failure wins over
//!   success when both hold.
//! * [`dred_retry_due`]: the paired 25 ms DRED retry rule.
//!
//! Donors: ref-vodka-latest `b97d1a9` `host/ending.rs` (election, deadline
//! thread), `host.rs:18200-18220` (DRED retry); ref-larpcity-latest
//! `27ca307` `host.rs:25973-26101` (1 s slices, 10 s / 60 s warnings).

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Condvar, MutexGuard, OnceLock};
use std::thread::Thread;
use std::time::{Duration, Instant};

/// The longest single OS or condition-variable wait.
pub(super) const SLICE_MS: u32 = 1000;
/// A healthy wait for the card is first said after this long...
pub(super) const FIRST_WARN: Duration = Duration::from_secs(10);
/// ...and again after each further stretch of this long.
pub(super) const REPEAT_WARN: Duration = Duration::from_secs(60);
/// The pause before the one retry of an empty DRED pair.
pub(super) const DRED_RETRY: Duration = Duration::from_millis(25);

// ---------------------------------------------------------------------------
// The fatal latch.

static FATAL: AtomicBool = AtomicBool::new(false);
/// The manual-reset shutdown event (0: not made yet / could not be made).
static SHUTDOWN: AtomicUsize = AtomicUsize::new(0);
static SHUTDOWN_ONCE: std::sync::Once = std::sync::Once::new();

/// Whether the run is failing: no flight lands, no fence is signalled for
/// the title, nothing is recycled from here on.
pub(super) fn latched() -> bool {
    FATAL.load(Ordering::SeqCst)
}

/// The manual-reset event set with the latch, made on first use (before any
/// failure: [`prepare`] makes it). `None` where it could not be made: waits
/// then fall back to polling the latch each slice.
pub(super) fn shutdown_event() -> Option<windows::Win32::Foundation::HANDLE> {
    SHUTDOWN_ONCE.call_once(|| {
        // SAFETY: a plain unnamed manual-reset event, never closed.
        if let Ok(event) = unsafe { windows::Win32::System::Threading::CreateEventW(None, true, false, None) } {
            SHUTDOWN.store(event.0 as usize, Ordering::SeqCst);
        }
    });
    match SHUTDOWN.load(Ordering::SeqCst) {
        0 => None,
        raw => Some(windows::Win32::Foundation::HANDLE(raw as *mut core::ffi::c_void)),
    }
}

/// Sets the latch (once; whether this call set it), signals the shutdown
/// event, and wakes threads waiting on the leaf `IGC_GATE` condvar (with
/// poison recovery). Never panics.
pub(super) fn raise() -> bool {
    crate::mips::seal_compaction_worker();
    let first = !FATAL.swap(true, Ordering::SeqCst);
    if let Some(event) = shutdown_event() {
        // SAFETY: our own event, never closed.
        let _ = unsafe { windows::Win32::System::Threading::SetEvent(event) };
    }
    crate::pipeline::wake_igc_waiters();
    first
}

/// Stays here until the process ends, holding whatever the caller holds.
pub(super) fn park_forever() -> ! {
    loop {
        std::thread::sleep(Duration::from_secs(60));
    }
}

// ---------------------------------------------------------------------------
// Reporter election and the deadline thread (ref-vodka-latest b97d1a9).

/// What the thread that bounds a report may take to run, before the device
/// is made without it.
const START: Duration = Duration::from_secs(2);

/// What a report after a confirmed removal may take: the driver's data, the
/// log and the crash log.
const REPORT: Duration = Duration::from_secs(10);

#[derive(PartialEq, Eq, Debug, Clone, Copy)]
pub(super) enum Turn {
    First,
    /// The reporting thread failed again inside its own report.
    Again,
    Later,
}

impl Turn {
    /// Whether the thread stays here for good: only where `bounded`, so the
    /// end of the process never hangs on the thread that reports.
    pub(super) fn stays(self, bounded: bool) -> bool {
        bounded && self == Turn::Later
    }
}

/// The thread that reports (0: none yet). It never changes again.
pub(super) struct Owner(AtomicU32);

impl Owner {
    pub(super) const fn new() -> Self {
        Self(AtomicU32::new(0))
    }

    pub(super) fn turn(&self, thread: u32) -> Turn {
        match self.0.compare_exchange(0, thread, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => Turn::First,
            Err(owner) if owner == thread => Turn::Again,
            Err(_) => Turn::Later,
        }
    }
}

static OWNER: Owner = Owner::new();
static ARMED: AtomicBool = AtomicBool::new(false);
/// The thread that bounds a report, put here by itself once it runs.
static DEADLINE: OnceLock<Thread> = OnceLock::new();

fn thread_id() -> u32 {
    // SAFETY: a plain query.
    unsafe { windows::Win32::System::Threading::GetCurrentThreadId() }
}

/// Token held by the single elected reporting thread ([`claim`]).
pub(super) struct Claim {
    _private: (),
}

/// Arms the post-removal deadline if removal is discovered inside a report
/// that began without a removal flag.
pub(super) fn arm_removal() {
    ARMED.store(true, Ordering::SeqCst);
    std::sync::atomic::fence(Ordering::SeqCst);
    if let Some(thread) = DEADLINE.get() {
        thread.unpark();
    }
}

/// Makes this thread the one that reports, or keeps it here until the
/// process ends. `removed`: the removal is confirmed (device reason not
/// `S_OK`, or a fence read `u64::MAX`): only then is the deadline armed. A
/// non-removal failure reports without a backstop, as before. Starts
/// nothing: a failure is no time to need a new thread.
#[cold]
pub(super) fn claim(removed: bool) -> Claim {
    raise();
    let turn = OWNER.turn(thread_id());
    if removed {
        arm_removal();
    }
    if turn == Turn::Again {
        terminate();
    }
    // A losing reporter stays only where the end is certain (a removal with
    // the deadline running): elsewhere it reports too, and the first report
    // done ends the run, as before.
    let bounded = DEADLINE.get().is_some() && ARMED.load(Ordering::SeqCst);
    if turn.stays(bounded) {
        park_forever();
    }
    Claim { _private: () }
}

/// Starts the thread that bounds a report, once, asleep, and waits until it
/// runs, [`START`] at most. Done before the device is made: a driver that
/// stands may hold what a new thread needs to begin. Also makes the
/// shutdown event, so no failure path has to.
pub(super) fn prepare(vkd3d_report: Option<Duration>) {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let _ = shutdown_event();
        let mut limit = REPORT;
        // The Wine / vkd3d-proton fault-report wait (`fail`) is preserved.
        if let Some(extra) = vkd3d_report {
            limit += extra;
        }
        // (`crate::aftermath::wait_dump`, at its longest.)
        if cfg!(feature = "aftermath") {
            limit += Duration::from_secs(30);
        }
        let made = std::thread::Builder::new()
            .name("larp-gpu-end".into())
            .stack_size(64 << 10)
            .spawn(move || end_after(&DEADLINE, &ARMED, limit, || terminate()));
        let error = made.err();
        if error.is_some() || !runs_within(&DEADLINE, START) {
            tracing::warn!(?error, "host device: the thread that ends a stuck failure report does not run yet");
        }
    });
}

fn runs_within(running: &OnceLock<Thread>, most: Duration) -> bool {
    let start = Instant::now();
    while running.get().is_none() {
        if start.elapsed() >= most {
            return false;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    true
}

/// `running` first, then `armed`: a claim does the reverse, so either it
/// finds the thread to wake or the thread finds the claim.
fn end_after(running: &OnceLock<Thread>, armed: &AtomicBool, limit: Duration, end: impl FnOnce()) {
    let _ = running.set(std::thread::current());
    std::sync::atomic::fence(Ordering::SeqCst);
    while !armed.load(Ordering::SeqCst) {
        std::thread::park();
    }
    std::thread::sleep(limit);
    end();
}

/// Ends the process at once.
fn terminate() -> ! {
    use windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED;
    use windows::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
    // SAFETY: ends our own process.
    let _ = unsafe { TerminateProcess(GetCurrentProcess(), DXGI_ERROR_DEVICE_REMOVED.0 as u32) };
    std::process::abort()
}

// ---------------------------------------------------------------------------
// Bounded waits for the card.

/// What one bounded OS wait ended with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Woke {
    /// The card's event (possibly stale: a wake is only a hint).
    Signaled,
    /// The shutdown event: another thread raised the latch.
    Shutdown,
    Timeout,
    /// `WAIT_FAILED` (or an unexpected status), with `GetLastError`.
    Failed(u32),
}

/// How a wait for the card ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum CardWait {
    /// The fence reached the target on a healthy device.
    Done,
    /// `GetDeviceRemovedReason` was not `S_OK`.
    Removed,
    /// The fence read `u64::MAX` (removal, even if the reason lags).
    FenceMax,
    /// The OS wait failed and the fence had not reached the target.
    WaitFailed(u32),
    /// Another thread raised the fatal latch.
    Latched,
}

impl CardWait {
    /// Whether the failure is a confirmed removal (arms the deadline).
    pub(super) const fn removal(self) -> bool {
        matches!(self, Self::Removed | Self::FenceMax)
    }
}

/// What [`wait_for_card`] looks at: the real one is the fence, the card's
/// event, the shutdown event and the device; tests script it.
pub(super) trait CardProbe {
    fn latched(&self) -> bool;
    /// The fence's raw completed value.
    fn completed(&mut self) -> u64;
    /// Whether the device answers anything but `S_OK`.
    fn removed(&mut self) -> bool;
    /// One OS wait of at most `ms`.
    fn wait(&mut self, ms: u32) -> Woke;
    /// Time since the wait began.
    fn elapsed(&self) -> Duration;
    /// A healthy wait is still going after `elapsed` (the `nth` time said).
    fn slow(&mut self, elapsed: Duration, nth: u32);
}

/// When the next warning is due after `warned` warnings.
pub(super) fn warn_at(warned: u32) -> Duration {
    FIRST_WARN + REPEAT_WARN * warned
}

/// Waits for the fence to reach `target`, in slices of [`SLICE_MS`].
/// Failure is looked at first each round, so it wins over success.
pub(super) fn wait_for_card(probe: &mut impl CardProbe, target: u64) -> CardWait {
    let mut warned = 0;
    let mut waited = false;
    loop {
        if probe.latched() {
            return CardWait::Latched;
        }
        let raw = probe.completed();
        if raw == u64::MAX {
            return CardWait::FenceMax;
        }
        if probe.removed() {
            return CardWait::Removed;
        }
        if raw >= target {
            return CardWait::Done;
        }
        if waited {
            let elapsed = probe.elapsed();
            if elapsed >= warn_at(warned) {
                warned += 1;
                probe.slow(elapsed, warned);
            }
        }
        waited = true;
        match probe.wait(SLICE_MS) {
            // A hint only: looked at again from the top.
            Woke::Signaled | Woke::Timeout => {}
            Woke::Shutdown => return CardWait::Latched,
            Woke::Failed(code) => {
                // Never retire on an error: only a real value on a healthy
                // device counts, and a removal is told apart from the
                // failed wait.
                if probe.latched() {
                    return CardWait::Latched;
                }
                let raw = probe.completed();
                if raw == u64::MAX {
                    return CardWait::FenceMax;
                }
                if probe.removed() {
                    return CardWait::Removed;
                }
                if raw >= target {
                    return CardWait::Done;
                }
                return CardWait::WaitFailed(code);
            }
        }
    }
}

/// One bounded OS wait on `event` plus the manual-reset shutdown event.
pub(super) fn wait_interruptible(event: windows::Win32::Foundation::HANDLE, ms: u32) -> Woke {
    use windows::Win32::Foundation::{GetLastError, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{WaitForMultipleObjects, WaitForSingleObject};
    let status = match shutdown_event() {
        // SAFETY: our events, both alive for the wait.
        Some(shutdown) => unsafe { WaitForMultipleObjects(&[event, shutdown], false, ms) },
        // SAFETY: as above.
        None => unsafe { WaitForSingleObject(event, ms) },
    };
    if status == WAIT_OBJECT_0 {
        Woke::Signaled
    } else if status.0 == WAIT_OBJECT_0.0 + 1 {
        Woke::Shutdown
    } else if status == WAIT_TIMEOUT {
        Woke::Timeout
    } else {
        // SAFETY: a plain query.
        Woke::Failed(unsafe { GetLastError() }.0)
    }
}

/// The real probe: a D3D12 fence, an event armed on it by
/// `SetEventOnCompletion`, the shutdown event and the device.
pub(super) struct Win32Probe<'a, F: FnMut(Duration, u32)> {
    pub(super) fence: &'a windows::Win32::Graphics::Direct3D12::ID3D12Fence,
    pub(super) event: windows::Win32::Foundation::HANDLE,
    pub(super) device: Option<&'a windows::Win32::Graphics::Direct3D12::ID3D12Device>,
    pub(super) started: Instant,
    pub(super) on_slow: F,
}

impl<F: FnMut(Duration, u32)> CardProbe for Win32Probe<'_, F> {
    fn latched(&self) -> bool {
        latched()
    }

    fn completed(&mut self) -> u64 {
        // SAFETY: a plain query on a live fence.
        unsafe { self.fence.GetCompletedValue() }
    }

    fn removed(&mut self) -> bool {
        // SAFETY: a plain query.
        self.device.is_some_and(|d| unsafe { d.GetDeviceRemovedReason() }.is_err())
    }

    fn wait(&mut self, ms: u32) -> Woke {
        wait_interruptible(self.event, ms)
    }

    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    fn slow(&mut self, elapsed: Duration, nth: u32) {
        (self.on_slow)(elapsed, nth);
    }
}

// ---------------------------------------------------------------------------
// Condition-variable waits on the line.

/// Waits on `cv` until `done`, in slices of [`SLICE_MS`] (a missed notice
/// costs one slice, never the run). Failure is looked at first, before the
/// first wait too: `Err` hands the guard back when the line failed, even
/// if `done` holds as well.
pub(super) fn wait_live<'a, T>(
    mut guard: MutexGuard<'a, T>,
    cv: &Condvar,
    failed: impl Fn(&T) -> bool,
    done: impl Fn(&T) -> bool,
) -> Result<MutexGuard<'a, T>, MutexGuard<'a, T>> {
    loop {
        if failed(&guard) || latched_for_wait() {
            return Err(guard);
        }
        if done(&guard) {
            return Ok(guard);
        }
        guard = match cv.wait_timeout(guard, Duration::from_millis(SLICE_MS as u64)) {
            Ok((g, _)) => g,
            Err(e) => e.into_inner().0,
        };
    }
}

#[cfg(not(test))]
fn latched_for_wait() -> bool {
    latched()
}

/// Tests share the process: the global latch is looked at only through each
/// test's own state, so one test's failure cannot end another's waits.
#[cfg(test)]
fn latched_for_wait() -> bool {
    false
}

// ---------------------------------------------------------------------------
// Panic safety.

/// Runs `on_exit` when dropped: at a return and during an unwind alike.
/// `on_exit` must not panic (it runs during unwinding).
pub(super) struct ExitGuard<F: FnMut(bool)> {
    on_exit: F,
}

impl<F: FnMut(bool)> ExitGuard<F> {
    pub(super) fn arm(on_exit: F) -> Self {
        Self { on_exit }
    }
}

impl<F: FnMut(bool)> Drop for ExitGuard<F> {
    fn drop(&mut self) {
        (self.on_exit)(std::thread::panicking());
    }
}

/// Holds `T` and lets it go normally, except during an unwind, when it is
/// leaked: COM objects the card may still use (`#2246`: Intel's kept
/// command memory) outlive a panicking thread through process termination.
pub(super) struct Retain<T>(std::mem::ManuallyDrop<T>);

impl<T> Retain<T> {
    pub(super) fn new(value: T) -> Self {
        Self(std::mem::ManuallyDrop::new(value))
    }
}

impl<T> std::ops::Deref for Retain<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> std::ops::DerefMut for Retain<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

impl<T> Drop for Retain<T> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            // SAFETY: dropped once, here, and never touched again.
            unsafe { std::mem::ManuallyDrop::drop(&mut self.0) };
        }
    }
}

// ---------------------------------------------------------------------------
// DRED.

/// Whether both DRED outputs are read again once, after [`DRED_RETRY`]:
/// only with hardware DRED on, and only when both the page-fault VA and the
/// breadcrumb head came back absent (a failed operation or a MAX fence can
/// precede the runtime's outputs).
pub(super) const fn dred_retry_due(hardware_on: bool, has_fault_va: bool, has_breadcrumb_head: bool) -> bool {
    hardware_on && !has_fault_va && !has_breadcrumb_head
}

/// Reads both DRED outputs, retrying BOTH once after [`DRED_RETRY`] when
/// [`dred_retry_due`] holds. Returns `(fault, crumbs, retried)`.
pub(super) fn query_dred_pair<F, C, EF, EC>(
    hardware_on: bool,
    mut read_fault: impl FnMut() -> Result<F, EF>,
    mut read_crumbs: impl FnMut() -> Result<C, EC>,
    has_fault: impl Fn(&F) -> bool,
    has_crumbs: impl Fn(&C) -> bool,
    mut wait: impl FnMut(Duration),
) -> (Result<F, EF>, Result<C, EC>, bool) {
    let mut fault = read_fault();
    let mut crumbs = read_crumbs();
    let fault_present = fault.as_ref().is_ok_and(&has_fault);
    let crumbs_present = crumbs.as_ref().is_ok_and(&has_crumbs);
    if dred_retry_due(hardware_on, fault_present, crumbs_present) {
        wait(DRED_RETRY);
        fault = read_fault();
        crumbs = read_crumbs();
        return (fault, crumbs, true);
    }
    (fault, crumbs, false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// A scripted card: the fence value and removal per step, the wake each
    /// wait returns, and a clock that moves by the slice.
    struct Script {
        latched: bool,
        values: Vec<u64>,
        removed_from: Option<usize>,
        wakes: Vec<Woke>,
        step: usize,
        waits: usize,
        clock: Duration,
        slow: Vec<(Duration, u32)>,
    }

    impl Script {
        fn new(values: Vec<u64>, wakes: Vec<Woke>) -> Self {
            Self { latched: false, values, removed_from: None, wakes, step: 0, waits: 0, clock: Duration::ZERO, slow: Vec::new() }
        }
    }

    impl CardProbe for Script {
        fn latched(&self) -> bool {
            self.latched
        }
        fn completed(&mut self) -> u64 {
            let v = self.values[self.step.min(self.values.len() - 1)];
            self.step += 1;
            v
        }
        fn removed(&mut self) -> bool {
            self.removed_from.is_some_and(|from| self.step > from)
        }
        fn wait(&mut self, ms: u32) -> Woke {
            assert!(ms <= SLICE_MS, "an OS wait longer than a slice");
            let woke = self.wakes[self.waits.min(self.wakes.len() - 1)];
            self.waits += 1;
            if woke == Woke::Timeout {
                self.clock += Duration::from_millis(ms as u64);
            }
            woke
        }
        fn elapsed(&self) -> Duration {
            self.clock
        }
        fn slow(&mut self, elapsed: Duration, nth: u32) {
            self.slow.push((elapsed, nth));
        }
    }

    #[test]
    fn card_wait_done_only_on_a_real_value_and_a_healthy_device() {
        let mut p = Script::new(vec![5], vec![Woke::Timeout]);
        assert_eq!(wait_for_card(&mut p, 5), CardWait::Done);
        assert_eq!(p.waits, 0, "an already reached value needs no wait");
        // Reached, but the device answers a removal: never success.
        let mut p = Script::new(vec![5], vec![Woke::Timeout]);
        p.removed_from = Some(0);
        assert_eq!(wait_for_card(&mut p, 5), CardWait::Removed);
    }

    #[test]
    fn card_wait_max_is_terminal_even_when_the_reason_lags() {
        // Removal signals fences: the event fires, the fence reads MAX and
        // GetDeviceRemovedReason still says S_OK.
        let mut p = Script::new(vec![3, u64::MAX], vec![Woke::Signaled]);
        assert_eq!(wait_for_card(&mut p, 10), CardWait::FenceMax);
        assert!(CardWait::FenceMax.removal());
        // MAX satisfies any target numerically; it must not count.
        let mut p = Script::new(vec![u64::MAX], vec![Woke::Signaled]);
        assert_eq!(wait_for_card(&mut p, 1), CardWait::FenceMax);
    }

    #[test]
    fn card_wait_signaled_on_removal_is_not_done() {
        let mut p = Script::new(vec![3, 3], vec![Woke::Signaled]);
        p.removed_from = Some(1);
        assert_eq!(wait_for_card(&mut p, 10), CardWait::Removed);
    }

    #[test]
    fn card_wait_stale_and_spurious_wakes_are_hints() {
        let mut p = Script::new(vec![1, 1, 2, 9], vec![Woke::Signaled, Woke::Signaled, Woke::Signaled]);
        assert_eq!(wait_for_card(&mut p, 9), CardWait::Done);
        assert_eq!(p.waits, 3);
    }

    #[test]
    fn card_wait_failed_is_told_apart_from_removal() {
        let mut p = Script::new(vec![1, 1], vec![Woke::Failed(6)]);
        assert_eq!(wait_for_card(&mut p, 9), CardWait::WaitFailed(6));
        assert!(!CardWait::WaitFailed(6).removal());
        // Failed, but the fence was reached meanwhile on a healthy device.
        let mut p = Script::new(vec![1, 9], vec![Woke::Failed(6)]);
        assert_eq!(wait_for_card(&mut p, 9), CardWait::Done);
        // Failed with the device gone: a removal.
        let mut p = Script::new(vec![1, 1], vec![Woke::Failed(6)]);
        p.removed_from = Some(1);
        assert_eq!(wait_for_card(&mut p, 9), CardWait::Removed);
    }

    #[test]
    fn card_wait_another_reporter_interrupts_at_once() {
        let mut p = Script::new(vec![1], vec![Woke::Shutdown]);
        assert_eq!(wait_for_card(&mut p, 9), CardWait::Latched);
        assert_eq!(p.waits, 1);
        // Latched before the wait: failure wins over a reached value too.
        let mut p = Script::new(vec![9], vec![Woke::Timeout]);
        p.latched = true;
        assert_eq!(wait_for_card(&mut p, 9), CardWait::Latched);
    }

    #[test]
    fn card_wait_healthy_31_61_and_120_s_end_normally_with_warnings_only() {
        for (secs, warnings) in [(31u64, 1usize), (61, 1), (71, 2), (120, 2)] {
            let mut values = vec![0; secs as usize + 1];
            values.push(7);
            let mut p = Script::new(values, vec![Woke::Timeout]);
            assert_eq!(wait_for_card(&mut p, 7), CardWait::Done, "{secs} s");
            assert_eq!(p.slow.len(), warnings, "{secs} s: {:?}", p.slow);
            assert_eq!(p.slow[0].0, FIRST_WARN);
            if warnings > 1 {
                assert_eq!(p.slow[1].0, FIRST_WARN + REPEAT_WARN);
            }
        }
    }

    #[test]
    fn warnings_fall_at_10_then_every_60_s() {
        assert_eq!(warn_at(0), Duration::from_secs(10));
        assert_eq!(warn_at(1), Duration::from_secs(70));
        assert_eq!(warn_at(2), Duration::from_secs(130));
    }

    struct Gate {
        failed: bool,
        done: bool,
    }

    fn waiter(state: Arc<(Mutex<Gate>, Condvar)>) -> std::thread::JoinHandle<Result<(), ()>> {
        std::thread::spawn(move || {
            let (m, cv) = &*state;
            let g = m.lock().unwrap();
            wait_live(g, cv, |s| s.failed, |s| s.done).map(drop).map_err(drop)
        })
    }

    #[test]
    fn line_wait_sees_failure_published_before_during_and_after() {
        // Before: never waits, and failure wins over done.
        let state = Arc::new((Mutex::new(Gate { failed: true, done: true }), Condvar::new()));
        assert_eq!(waiter(state).join().unwrap(), Err(()));
        // During / after the waiter sleeps: published under the lock, then
        // notified after unlocking.
        for delay in [0u64, 20, 200] {
            let state = Arc::new((Mutex::new(Gate { failed: false, done: false }), Condvar::new()));
            let w = waiter(state.clone());
            std::thread::sleep(Duration::from_millis(delay));
            state.0.lock().unwrap().failed = true;
            state.1.notify_all();
            assert_eq!(w.join().unwrap(), Err(()), "published after {delay} ms");
        }
    }

    #[test]
    fn line_wait_lost_notice_costs_one_slice_and_spurious_wakes_recheck() {
        let state = Arc::new((Mutex::new(Gate { failed: false, done: false }), Condvar::new()));
        let w = waiter(state.clone());
        // Spurious notices: nothing changed.
        for _ in 0..5 {
            state.1.notify_all();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(!w.is_finished());
        // Published with no notice at all: found within a slice.
        let started = Instant::now();
        state.0.lock().unwrap().failed = true;
        assert_eq!(w.join().unwrap(), Err(()));
        assert!(started.elapsed() < Duration::from_millis(SLICE_MS as u64 * 3));
        // Success when live.
        let state = Arc::new((Mutex::new(Gate { failed: false, done: false }), Condvar::new()));
        let w = waiter(state.clone());
        state.0.lock().unwrap().done = true;
        state.1.notify_all();
        assert_eq!(w.join().unwrap(), Ok(()));
    }

    #[test]
    fn simultaneous_reporters_elect_exactly_one() {
        let owner = Owner::new();
        assert_eq!(owner.turn(7), Turn::First);
        assert_eq!(owner.turn(8), Turn::Later);
        assert_eq!(owner.turn(7), Turn::Again);
        let owner = Owner::new();
        let first = std::thread::scope(|s| {
            let turns: Vec<_> = (1..=16).map(|id| s.spawn({ let owner = &owner; move || owner.turn(id) })).collect();
            turns.into_iter().map(|t| t.join().unwrap()).filter(|t| *t == Turn::First).count()
        });
        assert_eq!(first, 1);
        assert!(Turn::Later.stays(true));
        assert!(!Turn::First.stays(true));
        assert!(!Turn::Later.stays(false));
    }

    #[test]
    fn deadline_fires_only_once_armed() {
        static ON: AtomicBool = AtomicBool::new(false);
        static RUNS: OnceLock<Thread> = OnceLock::new();
        let (send, ended) = std::sync::mpsc::channel();
        let limit = Duration::from_millis(50);
        let thread = std::thread::spawn(move || end_after(&RUNS, &ON, limit, || send.send(Instant::now()).unwrap()));
        assert!(runs_within(&RUNS, Duration::from_secs(5)));
        // Woken without a failure: goes on waiting (healthy GPU: no kill).
        thread.thread().unpark();
        assert!(ended.recv_timeout(Duration::from_millis(150)).is_err());
        let armed = Instant::now();
        ON.store(true, Ordering::SeqCst);
        thread.thread().unpark();
        assert!(ended.recv_timeout(Duration::from_secs(5)).unwrap() - armed >= limit);
        thread.join().unwrap();
    }

    struct Counted(Arc<AtomicUsize>);
    impl Drop for Counted {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn worker_panic_before_and_after_drain_notifies_and_keeps_owners() {
        for after_drain in [false, true] {
            let exits = Arc::new(AtomicUsize::new(0));
            let drops = Arc::new(AtomicUsize::new(0));
            let (e, d) = (exits.clone(), drops.clone());
            let joined = std::thread::spawn(move || {
                let _exit = ExitGuard::arm(|panicking| {
                    assert!(panicking);
                    e.fetch_add(1, Ordering::SeqCst);
                });
                // The owning batch, in protected storage before fallible work.
                let held = Retain::new(vec![Counted(d.clone()), Counted(d.clone())]);
                if after_drain {
                    let _taken: Vec<&Counted> = held.iter().collect();
                }
                panic!("relay worker panic (after drain: {after_drain})");
            })
            .join();
            assert!(joined.is_err());
            assert_eq!(exits.load(Ordering::SeqCst), 1, "exit guard ran once");
            assert_eq!(drops.load(Ordering::SeqCst), 0, "no owner let go on unwind");
        }
        // A normal return lets owners go and still runs the guard.
        let exits = Arc::new(AtomicUsize::new(0));
        let drops = Arc::new(AtomicUsize::new(0));
        {
            let e = exits.clone();
            let _exit = ExitGuard::arm(move |panicking| {
                assert!(!panicking);
                e.fetch_add(1, Ordering::SeqCst);
            });
            let _held = Retain::new(Counted(drops.clone()));
        }
        assert_eq!((exits.load(Ordering::SeqCst), drops.load(Ordering::SeqCst)), (1, 1));
    }

    #[test]
    fn card_wait_frozen_fence_with_removed_reason_ends_on_slice() {
        let mut p = Script::new(vec![3, 3, 3], vec![Woke::Timeout, Woke::Timeout]);
        p.removed_from = Some(1);
        assert_eq!(wait_for_card(&mut p, 10), CardWait::Removed);
        assert_eq!(p.waits, 1);
    }

    #[test]
    fn dred_retry_only_for_an_empty_pair_with_hardware_dred() {
        assert!(dred_retry_due(true, false, false));
        assert!(!dred_retry_due(false, false, false));
        assert!(!dred_retry_due(true, true, false));
        assert!(!dred_retry_due(true, false, true));
        assert!(!dred_retry_due(true, true, true));

        // Empty-then-populated pair: retries BOTH once after 25 ms.
        let mut fault_calls = 0usize;
        let mut crumb_calls = 0usize;
        let mut slept = Vec::new();
        let (f, c, retried) = query_dred_pair(
            true,
            || -> Result<u64, ()> {
                fault_calls += 1;
                Ok(if fault_calls == 1 { 0 } else { 0x8000_0000_1000 })
            },
            || -> Result<usize, ()> {
                crumb_calls += 1;
                Ok(if crumb_calls == 1 { 0 } else { 42 })
            },
            |&va| va != 0,
            |&head| head != 0,
            |d| slept.push(d),
        );
        assert!(retried);
        assert_eq!((fault_calls, crumb_calls), (2, 2));
        assert_eq!(slept, vec![DRED_RETRY]);
        assert_eq!(f, Ok(0x8000_0000_1000));
        assert_eq!(c, Ok(42));

        // Already populated on either side or hardware DRED off: no retry.
        for (hw, va0, head0) in [(false, 0u64, 0usize), (true, 0x1000, 0), (true, 0, 1)] {
            let mut sleeps = 0usize;
            let (_, _, retried) = query_dred_pair(
                hw,
                || -> Result<u64, ()> { Ok(va0) },
                || -> Result<usize, ()> { Ok(head0) },
                |&va| va != 0,
                |&head| head != 0,
                |_| sleeps += 1,
            );
            assert!(!retried);
            assert_eq!(sleeps, 0);
        }
    }
}
