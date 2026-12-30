//! The host's command allocators, shared by the lists a thread records one
//! after another in a frame.
//!
//! D3D12's rules: an allocator backs any number of lists, but only one of
//! them may be recording at a time; it may be reset only once the card
//! runs no list recorded from it; a list may be reset onto any allocator of
//! its type once it is closed, its earlier submission still running or
//! not. Its memory grows with what is recorded and is reused, not given
//! back, at its reset.
//!
//! So an allocator is taken by a thread for the frame (`crate::queue`'s
//! presents) it is taken in, and every list that thread opens in that frame
//! records from it while no other list is recording from it (a second list
//! the thread has open at the same time takes a second allocator). Each
//! list opened on it holds a [`Lease`] until its recording is done with:
//! the list is opened again (its submission has finished by then), given
//! back once its flight has landed, or dropped. When the frame has moved on
//! and every lease is back, the allocator is reset and kept for the next
//! thread that needs one. The lists the card may still run hold their
//! leases, and only those: that is what keeps an allocator from being reset
//! under them, whichever thread recorded, submitted or landed them.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::*;

/// Whether each opened host list takes its own dedicated allocator instead of
/// sharing one per thread/frame (`LARP_ALLOCATOR_PER_LIST`; on by default on
/// native Windows Intel Arc — both Battlemage Xe2 and discrete Alchemist Xe-HPG —
/// off on NVIDIA, AMD, and Wine, whose lists take their allocators as before).
/// From MaxiMaster3557's cnf-larp-arc-b580 (`ed0a635e`, #2246).
///
/// On Intel Arc (`32.0.101.9175`), sharing one allocator across many lists
/// grows its command memory past the first 64 KiB piece (`0x8000_xxxx_f000`),
/// triggering `DXGI_ERROR_DEVICE_HUNG` GPU page faults; paired with
/// `LARP_LIST_CUT`, one allocator per list keeps every allocator within its
/// first piece and `FREE` keeps all allocators alive for reuse.
fn per_list_for(asked: Option<&str>, is_intel: bool, _is_xe_hpg: bool) -> bool {
    match asked.map(str::trim) {
        Some("0" | "off" | "false") => false,
        Some("1" | "on" | "true") => true,
        _ => is_intel,
    }
}

fn per_list() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = per_list_for(
            std::env::var("LARP_ALLOCATOR_PER_LIST").ok().as_deref(),
            crate::host::is_intel(),
            crate::host::is_intel_xe_hpg(),
        );
        if on {
            tracing::info!(
                "command allocators: one allocator per host list (LARP_ALLOCATOR_PER_LIST=0: share per thread/frame)"
            );
        }
        on
    })
}

/// The kinds of allocator: direct, copy, and hardware compute (`LARP_ASYNC_COMPUTE_QUEUE`).
pub(crate) const DIRECT: usize = 0;
pub(crate) const COPY: usize = 1;
pub(crate) const COMPUTE: usize = 2;
const KINDS: [D3D12_COMMAND_LIST_TYPE; 3] = [
    D3D12_COMMAND_LIST_TYPE_DIRECT,
    D3D12_COMMAND_LIST_TYPE_COPY,
    D3D12_COMMAND_LIST_TYPE_COMPUTE,
];

/// One allocator and what it is used for.
struct Pooled {
    allocator: ID3D12CommandAllocator,
    kind: usize,
    state: Mutex<State>,
}

// SAFETY: D3D12 allocators may be used from any thread; every use of this
// one (a list opened on it, its reset) is claimed under `state` first, so
// two threads never use it at once.
unsafe impl Send for Pooled {}
// SAFETY: as above.
unsafe impl Sync for Pooled {}

#[derive(Default)]
struct State {
    /// Leases out: lists recorded from it since its reset whose recording
    /// is not done with.
    leases: u32,
    /// One of those lists is recording.
    recording: bool,
    /// Reserved by a recording thread ([`Taken`]) or a handoff in progress. The last lease must not reset it here.
    taken: bool,
    /// The last frame a list was opened on it, for the counts.
    frame: u64,
}

impl Drop for Pooled {
    fn drop(&mut self) {
        COUNTS[ALIVE].fetch_sub(1, Relaxed);
    }
}

/// What a list holds of the allocator it was opened on, until its recording
/// is done with: dropped, it gives the allocator back.
pub(crate) struct Lease {
    pooled: Arc<Pooled>,
    /// The list is recording (opened and not closed yet).
    recording: AtomicBool,
}

// Reserve across Lease::drop so the last lease does not reset inline.
fn handoff_state(state: &Mutex<State>, release: impl FnOnce()) -> bool {
    let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
    if guard.taken || guard.recording || guard.leases != 1 {
        return false;
    }
    guard.taken = true;
    drop(guard);
    release();
    state.lock().unwrap_or_else(|e| e.into_inner()).taken = false;
    true
}

#[test]
fn handoff_releases_exclusive_lease_before_pooling() {
    let state = Mutex::new(State { leases: 1, ..State::default() });
    assert!(handoff_state(&state, || {
        let mut s = state.try_lock().unwrap();
        assert!(s.taken);
        s.leases -= 1;
    }));
    let s = state.lock().unwrap();
    assert_eq!((s.leases, s.recording, s.taken), (0, false, false));
}

fn handoff_commit<T>(
    free: &Mutex<[Vec<Idle<T>>; 3]>,
    kind: usize,
    pooled: T,
    cap: usize,
    eager_reset: bool,
    reset: impl FnOnce(&T),
) {
    let idle = if eager_reset && cap == usize::MAX {
        // Unbounded `per_list()` pool (#2246): reset off-lock on `larp-land` so
        // recording threads pop an already-reset `Idle::Ready` allocator.
        reset(&pooled);
        Idle::Ready(pooled)
    } else {
        Idle::NeedsReset(pooled)
    };
    let mut guard = free.lock().unwrap_or_else(|e| e.into_inner());
    if guard[kind].len() < cap {
        guard[kind].push(idle);
    }
    // If another handoff filled the bucket, guard drops before idle.
}

impl Lease {
    /// Transfer a closed list's exclusive allocator to the next borrower.
    /// Shared, still-recording and over-cap leases stay for normal retirement.
    pub(crate) fn handoff(slot: &mut Option<Self>) {
        let Some(lease) = slot.as_ref() else { return };
        let cap = idle_cap();
        if cap == 0 {
            return;
        }
        let kind = lease.pooled.kind;
        if cap != usize::MAX && FREE.lock().unwrap_or_else(|e| e.into_inner())[kind].len() >= cap {
            return;
        }
        let pooled = lease.pooled.clone();
        if !handoff_state(&pooled.state, || drop(slot.take())) {
            return;
        }
        handoff_commit(&FREE, kind, pooled, cap, cap == usize::MAX && per_list(), |p| reset_allocator(p));
    }

    pub(crate) fn recording(&self) -> bool {
        self.recording.load(Relaxed)
    }

    /// The list was closed: the allocator may take another list.
    pub(crate) fn closed(&self) {
        if self.recording.swap(false, Relaxed) {
            lock(&self.pooled).recording = false;
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut state = lock(&self.pooled);
        if *self.recording.get_mut() {
            state.recording = false;
        }
        state.leases -= 1;
        if state.leases == 0 && !state.taken {
            drop(state);
            free(self.pooled.clone());
        }
    }
}

fn lock(pooled: &Pooled) -> std::sync::MutexGuard<'_, State> {
    pooled.state.lock().unwrap_or_else(|e| e.into_inner())
}

/// Both states count against the same per-kind idle cap.
enum Idle<T> {
    Ready(T),
    NeedsReset(T),
}

impl<T> Idle<T> {
    fn borrow_reset(self, reset: impl FnOnce(&T)) -> T {
        match self {
            Self::Ready(p) => p,
            Self::NeedsReset(p) => {
                reset(&p);
                p
            }
        }
    }
}

static FREE: Mutex<[Vec<Idle<Arc<Pooled>>>; 3]> = Mutex::new([Vec::new(), Vec::new(), Vec::new()]);

#[test]
fn borrower_resets_handed_off_allocator_before_use() {
    use std::cell::Cell;
    let pending = Idle::NeedsReset(Cell::new(0));
    let borrowed = pending.borrow_reset(|calls| calls.set(calls.get() + 1));
    assert_eq!(borrowed.get(), 1);
    Idle::Ready(borrowed).borrow_reset(|_| panic!("already reset"));
}

/// Global idle allocator cap for the shared `FREE` pool.
/// Caps only Intel Arc Alchemist (`small_card && is_xe_hpg && !per_list`),
/// leaving Battlemage (`per_list`), large cards (`!small_card`), non-Intel 8 GB
/// cards (NVIDIA/AMD), and Wine/Proton unbounded.
fn global_idle_cap(
    small_card: bool,
    is_xe_hpg: impl FnOnce() -> bool,
    per_list: impl FnOnce() -> bool,
    over_target: impl FnOnce() -> bool,
) -> usize {
    if !small_card || !is_xe_hpg() || per_list() {
        usize::MAX
    } else if over_target() {
        12
    } else {
        16
    }
}

fn idle_cap() -> usize {
    // Neither last-lease return nor early handoff may evict an allocator
    // while other Intel command lists are running (#2246).
    if crate::host::is_intel() && crate::list::keep_command_memory() {
        return usize::MAX;
    }
    global_idle_cap(
        crate::cardmem::small_card(),
        crate::host::is_intel_xe_hpg,
        per_list,
        crate::cardmem::over_target,
    )
}

fn reset_allocator(pooled: &Pooled) {
    // SAFETY: every list recorded from it since its reset gave its lease
    // back: none is recording, and none the card may still run.
    if let Err(e) = unsafe { pooled.allocator.Reset() } {
        crate::host::fail(format_args!("a command allocator did not reset ({e})"));
    }
    COUNTS[RESET].fetch_add(1, Relaxed);
}

/// Resets an allocator no lease and no thread holds and keeps it for reuse.
fn free(pooled: Arc<Pooled>) {
    reset_allocator(&pooled);
    let kind = pooled.kind;
    let cap = idle_cap();
    let excess = {
        let mut free = FREE.lock().unwrap_or_else(|e| e.into_inner());
        let bucket = &mut free[kind];
        bucket.push(Idle::Ready(pooled));
        if bucket.len() > cap {
            bucket.split_off(cap)
        } else {
            Vec::new()
        }
    };
    drop(excess);
}

/// A thread's allocators for the frame, by kind.
struct Taken {
    frame: u64,
    by_kind: [Vec<Arc<Pooled>>; 3],
}

fn drain_preserving_capacity<T>(items: &mut Vec<T>, mut consume: impl FnMut(T)) {
    for item in items.drain(..) {
        consume(item);
    }
}

#[cfg(test)]
mod tests {
    use super::{drain_preserving_capacity, global_idle_cap, per_list_for};

    #[test]
    fn global_idle_cap_leaves_battlemage_and_non_intel_unbounded_and_caps_alchemist_small_card_shared() {
        let unneeded = || panic!("unbounded pool took LOOK");
        for (small, hpg, per_list) in [
            (false, false, false),
            (false, true, false),
            (false, false, true),
            (true, false, false),
            (true, true, true),
        ] {
            assert_eq!(global_idle_cap(small, || hpg, || per_list, unneeded), usize::MAX);
        }
        assert_eq!(global_idle_cap(true, || true, || false, || false), 16);
        assert_eq!(global_idle_cap(true, || true, || false, || true), 12);
    }

    #[test]
    fn per_list_defaults_and_overrides() {
        // Battlemage (Xe2) and discrete Alchemist (Xe-HPG) both default to one allocator per host list.
        assert!(per_list_for(None, true, false));
        assert!(per_list_for(None, true, true));
        // NVIDIA / AMD / Wine stay shared by default.
        assert!(!per_list_for(None, false, false));

        // Explicit env overrides always win on both Battlemage and Alchemist.
        for off in ["0", "off", "false", " 0 "] {
            assert!(!per_list_for(Some(off), true, false));
            assert!(!per_list_for(Some(off), true, true));
            assert!(!per_list_for(Some(off), false, false));
        }
        for on in ["1", "on", "true", " 1 "] {
            assert!(per_list_for(Some(on), true, false));
            assert!(per_list_for(Some(on), true, true));
            assert!(per_list_for(Some(on), false, false));
        }
        // Unrecognized values fall back to hardware defaults.
        assert!(per_list_for(Some("maybe"), true, false));
        assert!(per_list_for(Some("maybe"), true, true));
        assert!(!per_list_for(Some("maybe"), false, false));
    }

    #[test]
    fn draining_allocators_keeps_the_per_kind_vector_allocation() {
        let mut allocators = Vec::with_capacity(8);
        allocators.extend([1, 2, 3]);
        let allocation = allocators.as_ptr();
        let capacity = allocators.capacity();
        let mut released = Vec::new();

        drain_preserving_capacity(&mut allocators, |allocator| released.push(allocator));

        assert_eq!(released, [1, 2, 3]);
        assert!(allocators.is_empty());
        assert_eq!(allocators.as_ptr(), allocation);
        assert_eq!(allocators.capacity(), capacity);
    }

    #[test]
    fn exclusive_checkout_updates_state_and_frame_in_one_transition() {
        let mut state = super::State::default();
        // Frame 0 on a fresh allocator: leases=1, recording=true, taken=false, frame unchanged.
        assert!(!super::checkout_exclusive_state(&mut state, 0));
        assert_eq!((state.leases, state.recording, state.taken, state.frame), (1, true, false, 0));

        // Simulate failed open or normal release returning the exclusive lease.
        state.recording = false;
        state.leases -= 1;
        assert!(state.leases == 0 && !state.taken);

        // Next checkout on a new frame reports frame change and resets `taken` if set.
        state.taken = true;
        assert!(super::checkout_exclusive_state(&mut state, 42));
        assert_eq!((state.leases, state.recording, state.taken, state.frame), (1, true, false, 42));

        // Same-frame reuse after release does not re-count the frame.
        state.recording = false;
        state.leases -= 1;
        assert!(!super::checkout_exclusive_state(&mut state, 42));
        assert_eq!((state.leases, state.recording, state.taken, state.frame), (1, true, false, 42));
    }

    #[test]
    fn handoff_pushes_ready_when_unbounded_and_needs_reset_when_bounded() {
        use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
        use std::sync::Mutex;

        let free: Mutex<[Vec<super::Idle<usize>>; 3]> = Mutex::new([Vec::new(), Vec::new(), Vec::new()]);
        let resets = AtomicUsize::new(0);

        // Unbounded `per_list()` pool (Intel #2246): resets outside `FREE` lock and pushes `Idle::Ready`.
        super::handoff_commit(&free, super::DIRECT, 11, usize::MAX, true, |&id| {
            assert_eq!(id, 11);
            assert!(free.try_lock().is_ok(), "reset must run outside FREE lock");
            resets.fetch_add(1, Relaxed);
        });
        assert_eq!(resets.load(Relaxed), 1);
        {
            let guard = free.lock().unwrap();
            assert_eq!(guard[super::DIRECT].len(), 1);
            assert!(matches!(guard[super::DIRECT][0], super::Idle::Ready(11)));
        }

        // Unbounded `!per_list()` pool (NVIDIA/AMD/Wine): skips reset on handoff and pushes `Idle::NeedsReset`.
        super::handoff_commit(&free, super::DIRECT, 12, usize::MAX, false, |_| {
            panic!("non-per_list handoff must defer reset to borrower");
        });
        assert_eq!(resets.load(Relaxed), 1);
        {
            let guard = free.lock().unwrap();
            assert_eq!(guard[super::DIRECT].len(), 2);
            assert!(matches!(guard[super::DIRECT][1], super::Idle::NeedsReset(12)));
        }

        // Bounded pool: skips reset on handoff even when `eager_reset` is set and pushes `Idle::NeedsReset`.
        super::handoff_commit(&free, super::DIRECT, 22, 4, true, |_| {
            panic!("bounded handoff must defer reset to borrower");
        });
        {
            let guard = free.lock().unwrap();
            assert_eq!(guard[super::DIRECT].len(), 3);
            assert!(matches!(guard[super::DIRECT][2], super::Idle::NeedsReset(22)));
        }

        // Bounded pool already at cap: skips reset and drops excess without pushing.
        super::handoff_commit(&free, super::DIRECT, 33, 3, true, |_| {
            panic!("over-cap handoff must not reset");
        });
        assert_eq!(free.lock().unwrap()[super::DIRECT].len(), 3);
    }

    #[test]
    fn tls_batch_pop_respects_half_headroom_and_never_drains_free_dry() {
        let mut empty: Vec<super::Idle<usize>> = Vec::new();
        let mut stash = Vec::new();
        assert!(super::batch_pop_ready(&mut empty, &mut stash).is_none());
        assert!(stash.is_empty());

        for free_len in [1usize, 2, 3, 4, 5, 7, 15, 16, 32] {
            let mut bucket: Vec<super::Idle<usize>> = (0..free_len).map(super::Idle::Ready).collect();
            let mut stash = Vec::new();
            let got = super::batch_pop_ready(&mut bucket, &mut stash);
            let expected_taken = super::TLS_READY_BATCH.min(free_len / 2).max(1);
            assert!(matches!(got, Some(super::Idle::Ready(_))), "free_len={free_len}");
            assert_eq!(stash.len(), expected_taken - 1, "free_len={free_len}");
            assert_eq!(bucket.len(), free_len - expected_taken, "free_len={free_len}");
            if free_len >= 2 {
                assert!(!bucket.is_empty(), "must not drain FREE dry for free_len={free_len}");
            }
        }

        // Mixed tail: only contiguous `Idle::Ready` entries are batch-popped; `NeedsReset` never enters TLS.
        let mut mixed = vec![
            super::Idle::NeedsReset(0),
            super::Idle::Ready(1),
            super::Idle::Ready(2),
            super::Idle::Ready(3),
            super::Idle::Ready(4),
        ];
        let mut stash = Vec::new();
        let got = super::batch_pop_ready(&mut mixed, &mut stash);
        assert!(matches!(got, Some(super::Idle::Ready(4))));
        assert_eq!(stash, vec![3]);
        assert_eq!(mixed.len(), 3);
        assert!(matches!(mixed[0], super::Idle::NeedsReset(0)));

        // Top is `NeedsReset`: pops one for immediate reset without stashing anything.
        let mut top_needs_reset = vec![super::Idle::Ready(1), super::Idle::NeedsReset(2)];
        let mut stash = Vec::new();
        let got = super::batch_pop_ready(&mut top_needs_reset, &mut stash);
        assert!(matches!(got, Some(super::Idle::NeedsReset(2))));
        assert!(stash.is_empty());
        assert_eq!(top_needs_reset.len(), 1);
    }

    #[test]
    fn tls_ready_cache_drop_on_thread_exit_returns_all_entries_without_dropping() {
        use std::cell::RefCell;
        use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
        use std::sync::Mutex;

        static TEST_ALIVE: AtomicU64 = AtomicU64::new(0);
        static TEST_FREE: Mutex<[Vec<super::Idle<Tracked>>; 3]> =
            Mutex::new([Vec::new(), Vec::new(), Vec::new()]);

        struct Tracked;
        impl Tracked {
            fn new() -> Self {
                TEST_ALIVE.fetch_add(1, Relaxed);
                Self
            }
        }
        impl Drop for Tracked {
            fn drop(&mut self) {
                TEST_ALIVE.fetch_sub(1, Relaxed);
            }
        }

        thread_local! {
            static TEST_READY: RefCell<super::ReadyCache<Tracked>> =
                const { RefCell::new(super::ReadyCache::new(&TEST_FREE)) };
        }

        {
            let mut free = TEST_FREE.lock().unwrap();
            for _ in 0..16 {
                free[super::DIRECT].push(super::Idle::Ready(Tracked::new()));
            }
            for _ in 0..6 {
                free[super::COMPUTE].push(super::Idle::Ready(Tracked::new()));
            }
        }
        assert_eq!(TEST_ALIVE.load(Relaxed), 22);

        std::thread::spawn(|| {
            let direct_immediate = TEST_READY.with(|cache| {
                let mut cache = cache.borrow_mut();
                let mut free = TEST_FREE.lock().unwrap();
                let got = super::batch_pop_ready(&mut free[super::DIRECT], &mut cache.by_kind[super::DIRECT]);
                assert_eq!(cache.by_kind[super::DIRECT].len(), 7);
                assert_eq!(free[super::DIRECT].len(), 8);
                got
            });
            let compute_immediate = TEST_READY.with(|cache| {
                let mut cache = cache.borrow_mut();
                let mut free = TEST_FREE.lock().unwrap();
                let got = super::batch_pop_ready(&mut free[super::COMPUTE], &mut cache.by_kind[super::COMPUTE]);
                assert_eq!(cache.by_kind[super::COMPUTE].len(), 2);
                assert_eq!(free[super::COMPUTE].len(), 3);
                got
            });
            // Return the two immediate allocations as normal completed leases;
            // leave the 7 + 2 stashed entries in TLS until thread exit drops `TEST_READY`.
            let mut free = TEST_FREE.lock().unwrap();
            if let Some(idle) = direct_immediate {
                free[super::DIRECT].push(idle);
            }
            if let Some(idle) = compute_immediate {
                free[super::COMPUTE].push(idle);
            }
        })
        .join()
        .unwrap();

        // Thread exit must have drained all 9 cached entries back into `TEST_FREE` with zero drops.
        assert_eq!(TEST_ALIVE.load(Relaxed), 22, "zero allocators may be dropped on thread exit");
        {
            let mut free = TEST_FREE.lock().unwrap();
            assert_eq!(free[super::DIRECT].len(), 16);
            assert_eq!(free[super::COMPUTE].len(), 6);
            assert!(free[super::DIRECT].iter().all(|i| matches!(i, super::Idle::Ready(_))));
            assert!(free[super::COMPUTE].iter().all(|i| matches!(i, super::Idle::Ready(_))));
            // Clean up test static pool.
            for bucket in free.iter_mut() {
                bucket.clear();
            }
        }
        assert_eq!(TEST_ALIVE.load(Relaxed), 0);
    }
}

impl Taken {
    /// The frame moved on (or the thread ends): its allocators take no
    /// more lists, and those with no lease out are reset.
    fn let_go(&mut self) {
        for kind in &mut self.by_kind {
            drain_preserving_capacity(kind, |pooled| {
                let mut state = lock(&pooled);
                state.taken = false;
                if state.leases == 0 {
                    drop(state);
                    free(pooled);
                }
            });
        }
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        self.let_go();
    }
}

const TLS_READY_BATCH: usize = 8;

/// Batch-pops up to `min(8, ready_len / 2).max(1)` contiguous `Idle::Ready`
/// entries from the tail of `bucket`: returns one for the immediate checkout
/// and stashes the rest in the caller's TLS `stash`. Never stashes
/// `Idle::NeedsReset` and never drains `FREE` dry while headroom exists.
fn batch_pop_ready<T>(bucket: &mut Vec<Idle<T>>, stash: &mut Vec<T>) -> Option<Idle<T>> {
    let tail_ready = bucket
        .iter()
        .rev()
        .take(TLS_READY_BATCH * 2)
        .take_while(|idle| matches!(idle, Idle::Ready(_)))
        .count();
    if tail_ready == 0 {
        return bucket.pop();
    }
    let count = TLS_READY_BATCH.min(tail_ready / 2).max(1);
    let immediate = bucket.pop()?;
    for _ in 1..count {
        if let Some(Idle::Ready(pooled)) = bucket.pop() {
            stash.push(pooled);
        }
    }
    Some(immediate)
}

/// Per-thread `Idle::Ready`-only allocator cache for unbounded `per_list()`
/// pools. Drains all cached entries back into `FREE` on thread exit so zero
/// allocators are ever dropped (`#2246`).
struct ReadyCache<T: 'static = Arc<Pooled>> {
    by_kind: [Vec<T>; 3],
    target: &'static Mutex<[Vec<Idle<T>>; 3]>,
}

impl<T: 'static> ReadyCache<T> {
    const fn new(target: &'static Mutex<[Vec<Idle<T>>; 3]>) -> Self {
        Self { by_kind: [Vec::new(), Vec::new(), Vec::new()], target }
    }

    fn drain_to_target(&mut self) {
        if self.by_kind.iter().all(Vec::is_empty) {
            return;
        }
        let mut free = self.target.lock().unwrap_or_else(|e| e.into_inner());
        for (kind, cached) in self.by_kind.iter_mut().enumerate() {
            for pooled in cached.drain(..) {
                free[kind].push(Idle::Ready(pooled));
            }
        }
    }
}

impl<T: 'static> Drop for ReadyCache<T> {
    fn drop(&mut self) {
        self.drain_to_target();
    }
}

thread_local! {
    static TAKEN: RefCell<Taken> = const { RefCell::new(Taken { frame: 0, by_kind: [Vec::new(), Vec::new(), Vec::new()] }) };
    static READY: RefCell<ReadyCache> = const { RefCell::new(ReadyCache::new(&FREE)) };
}

/// Opens a list on an allocator of `kind` of this thread's (`with` resets a
/// list onto it, or makes one on it): the lease it holds, and what `with`
/// gave.
fn open_with<T>(
    kind: usize,
    with: impl FnOnce(&ID3D12CommandAllocator) -> windows::core::Result<T>,
) -> windows::core::Result<(Lease, T)> {
    let frame = crate::queue::presented();
    let pooled = if per_list() {
        take_exclusive(kind, frame)?
    } else {
        TAKEN
            .try_with(|taken| -> windows::core::Result<Arc<Pooled>> {
                let mut taken = taken.borrow_mut();
                if taken.frame != frame {
                    taken.let_go();
                    taken.frame = frame;
                }
                let found = taken.by_kind[kind].iter().find(|p| claim(p, frame)).cloned();
                match found {
                    Some(p) => Ok(p),
                    None => {
                        let p = take(kind, true)?;
                        claim(&p, frame);
                        taken.by_kind[kind].push(p.clone());
                        Ok(p)
                    }
                }
            })
            .unwrap_or_else(|_| {
                // The thread is ending: one allocator for this list alone.
                let p = take(kind, false)?;
                claim(&p, frame);
                Ok(p)
            })?
    };
    let lease = Lease { pooled, recording: AtomicBool::new(true) };
    COUNTS[LISTS].fetch_add(1, Relaxed);
    let made = with(&lease.pooled.allocator)?;
    Ok((lease, made))
}

/// Applies exclusive checkout (`taken = false`, `recording = true`,
/// `leases += 1`, and `frame` update) under a single `State` lock. Returns
/// `true` if `frame` changed and the caller should increment `COUNTS[USED]`.
fn checkout_exclusive_state(state: &mut State, frame: u64) -> bool {
    debug_assert!(!state.recording, "idle or new allocator must not be recording");
    debug_assert_eq!(state.leases, 0, "idle or new allocator must have zero leases");
    state.taken = false;
    state.recording = true;
    state.leases += 1;
    if state.frame != frame {
        state.frame = frame;
        true
    } else {
        false
    }
}

/// Claims `pooled` for a list to record on, if none is recording on it.
fn claim(pooled: &Pooled, frame: u64) -> bool {
    let mut state = lock(pooled);
    if state.recording {
        return false;
    }
    state.recording = true;
    state.leases += 1;
    if state.frame != frame {
        state.frame = frame;
        COUNTS[USED].fetch_add(1, Relaxed);
    }
    true
}

/// Resets a popped `Idle::NeedsReset` allocator outside `FREE` or creates a
/// new one when the pool was empty, without locking `pooled.state`.
fn finish_take_idle_or_new(
    kind: usize,
    kept: Option<Idle<Arc<Pooled>>>,
) -> windows::core::Result<Arc<Pooled>> {
    match kept {
        // Outside FREE, before claim and before any command list can open.
        Some(idle) => Ok(idle.borrow_reset(|p| reset_allocator(p))),
        None => {
            let Some(host) = crate::host::host() else {
                return Err(windows::core::Error::empty());
            };
            crate::made::at(
                match kind {
                    COPY => "copy command allocator",
                    COMPUTE => "compute command allocator",
                    _ => "command allocator",
                },
                0,
            );
            // SAFETY: plain object creation.
            let allocator: ID3D12CommandAllocator = unsafe { host.device.CreateCommandAllocator(KINDS[kind]) }?;
            COUNTS[ALIVE].fetch_add(1, Relaxed);
            Ok(Arc::new(Pooled { allocator, kind, state: Mutex::default() }))
        }
    }
}

/// Pops an idle allocator of `kind` (resetting outside `FREE` if `NeedsReset`)
/// or creates a new one, without locking `pooled.state`.
fn take_idle_or_new(kind: usize) -> windows::core::Result<Arc<Pooled>> {
    let kept = FREE.lock().unwrap_or_else(|e| e.into_inner())[kind].pop();
    finish_take_idle_or_new(kind, kept)
}

/// Pops from this thread's `READY` cache on unbounded `per_list()` pools,
/// refilling via `batch_pop_ready` on miss without draining `FREE` dry.
fn take_exclusive_idle_or_new(kind: usize) -> windows::core::Result<Arc<Pooled>> {
    if idle_cap() != usize::MAX {
        return take_idle_or_new(kind);
    }
    let kept = READY
        .try_with(|cache| {
            let mut cache = cache.borrow_mut();
            if let Some(pooled) = cache.by_kind[kind].pop() {
                return Some(Idle::Ready(pooled));
            }
            let mut free = FREE.lock().unwrap_or_else(|e| e.into_inner());
            batch_pop_ready(&mut free[kind], &mut cache.by_kind[kind])
        })
        .unwrap_or_else(|_| FREE.lock().unwrap_or_else(|e| e.into_inner())[kind].pop());
    finish_take_idle_or_new(kind, kept)
}

/// Exclusive checkout for `per_list()`: pops/creates outside `FREE` and applies
/// `taken = false`, `recording = true`, `leases += 1`, and `frame` accounting
/// under one `lock(&pooled)`.
fn take_exclusive(kind: usize, frame: u64) -> windows::core::Result<Arc<Pooled>> {
    let pooled = take_exclusive_idle_or_new(kind)?;
    let frame_changed = {
        let mut state = lock(&pooled);
        checkout_exclusive_state(&mut state, frame)
    };
    if frame_changed {
        COUNTS[USED].fetch_add(1, Relaxed);
    }
    Ok(pooled)
}

/// A reset allocator of `kind`, kept or made, taken by a thread (`taken`)
/// or by one list alone.
fn take(kind: usize, taken: bool) -> windows::core::Result<Arc<Pooled>> {
    let pooled = take_idle_or_new(kind)?;
    lock(&pooled).taken = taken;
    Ok(pooled)
}

/// Opens the closed list `list`, of `kind`, for recording on one of this
/// thread's allocators: the lease it holds until its recording is done
/// with. The list's earlier submission need not have finished.
pub(crate) fn open(kind: usize, list: &ID3D12GraphicsCommandList) -> windows::core::Result<Lease> {
    // SAFETY: a closed list of ours, onto an allocator of its type no other
    // list is recording on.
    open_with(kind, |allocator| unsafe { list.Reset(allocator, None) }).map(|(lease, ())| lease)
}

/// A new list of `kind`, open for recording on one of this thread's
/// allocators, and its lease.
pub(crate) fn create(kind: usize, device: &ID3D12Device) -> windows::core::Result<(Lease, ID3D12GraphicsCommandList)> {
    // SAFETY: plain object creation, on an allocator of its type no other
    // list is recording on.
    open_with(kind, |allocator| unsafe { device.CreateCommandList(0, KINDS[kind], allocator, None) })
}

/// A new list of `kind`, closed, on no allocator ([`open`] opens it).
pub(crate) fn closed_list(kind: usize, device: &ID3D12Device) -> windows::core::Result<ID3D12GraphicsCommandList> {
    use windows::core::Interface;
    // SAFETY: plain object creation.
    unsafe { device.cast::<ID3D12Device4>()?.CreateCommandList1(0, KINDS[kind], D3D12_COMMAND_LIST_FLAG_NONE) }
}

/// A new `ID3D12GraphicsCommandList7` of `kind`, closed, on no allocator
/// ([`open`] opens it).
pub(crate) fn closed_list7(kind: usize, device: &ID3D12Device) -> windows::core::Result<ID3D12GraphicsCommandList7> {
    use windows::core::Interface;
    // SAFETY: plain object creation.
    unsafe { device.cast::<ID3D12Device4>()?.CreateCommandList1(0, KINDS[kind], D3D12_COMMAND_LIST_FLAG_NONE) }
}

const USED: usize = 0;
const RESET: usize = 1;
const LISTS: usize = 2;
const SKIPPED: usize = 3;
const ALIVE: usize = 4;
/// Since the last report: allocators a list was opened on in a frame
/// (counted once a frame each), allocator resets, lists opened on them,
/// host lists a submission did not send as they held nothing
/// ([`skipped`]); and allocators alive.
static COUNTS: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// A submission did not send a host list: it was given back with nothing
/// recorded since (a title list submitted again with no reset).
pub(crate) fn skipped() {
    COUNTS[SKIPPED].fetch_add(1, Relaxed);
}

/// Since the last report (diagnostics): untouched host lists skipped without
/// submission (`crate::host::HostList::untouched`: no draw, dispatch, copy,
/// clear, texture state, barrier, or bottom-of-pipe write).
#[cfg(feature = "diagnostics")]
static UNTOUCHED: AtomicU64 = AtomicU64::new(0);

/// An untouched host list with no work was skipped without submission (diagnostics).
#[cfg(feature = "diagnostics")]
pub(crate) fn skipped_untouched() {
    UNTOUCHED.fetch_add(1, Relaxed);
}

/// Read-only snapshot of `(alive, free)` command allocators for `sessionwatch`.
pub(crate) fn counts() -> (u64, usize) {
    let free = FREE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .map(Vec::len)
        .sum::<usize>();
    (COUNTS[ALIVE].load(Relaxed), free)
}

/// The report's line, per frame (every build, beside the host objects
/// made).
pub(crate) fn log(frames: f64) {
    let [used, reset, lists, skipped] = [USED, RESET, LISTS, SKIPPED].map(|i| COUNTS[i].swap(0, Relaxed));
    let (alive, free) = counts();
    #[cfg(feature = "diagnostics")]
    let untouched = format!(
        "; host lists skipped as untouched (no work or barriers) {:.1}",
        UNTOUCHED.swap(0, Relaxed) as f64 / frames
    );
    #[cfg(not(feature = "diagnostics"))]
    let untouched = "";
    tracing::debug!(
        "command allocators a frame: {:.1} recorded into, {:.1} lists opened on them ({:.1} an allocator), {:.1} reset; \
         {alive} alive, {free} of them idle; host lists not sent as they held nothing {:.1}{untouched}",
        used as f64 / frames,
        lists as f64 / frames,
        lists as f64 / used.max(1) as f64,
        reset as f64 / frames,
        skipped as f64 / frames,
    );
}
