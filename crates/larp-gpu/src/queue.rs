//! Command queues. Submitted lists run on the host GPU and are waited for,
//! so fence signals complete at once.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::object::{self, E_INVALIDARG, HRESULT, Iid, Object, QUEUE, S_OK, Table, This, guid};
use crate::resource::PAGEABLE_IIDS;

const QUEUE_IIDS: [Iid; 4] = [
    guid(
        0x0ec870a6,
        0x5d7e,
        0x4c22,
        [0x8c, 0xfc, 0x5b, 0xaa, 0xe0, 0x76, 0x16, 0xed],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct QueueDesc {
    kind: u32,
    priority: i32,
    flags: u32,
    nodes: u32,
}

static NEXT_PIX_OWNER: AtomicU64 = AtomicU64::new(1);

fn next_pix_owner() -> u64 {
    NEXT_PIX_OWNER.fetch_add(1, Ordering::Relaxed)
}

/// The title reads the list type right after the header.
#[repr(C)]
struct Queue {
    object: Object,
    kind: u32,
    desc: QueueDesc,
    /// What the queue was given after a wait for a fence that had not been
    /// reached, in order; it runs when the fence gets there.
    held: std::sync::Mutex<Vec<Held>>,
    /// Unique ID of this title queue so shared host queues can unwind and
    /// re-open scopes safely across interleaved `BeginEvent` / `EndEvent`
    /// and queue drops.
    pix_owner: u64,
    /// Set once [`crate::pix::QueueEventStack`] holds tracked scope or
    /// rejected-overflow state for this queue on its host queue.
    pix_active: AtomicBool,
    /// True while an internal COM reference keeps this queue alive until all
    /// queued [`Held::Run`] and [`Held::Signal`] items have drained. Mutated
    /// strictly while holding `self.held`.
    held_pin: AtomicBool,
}
const _: () = assert!(std::mem::offset_of!(Queue, kind) == 0x10);

impl Queue {
    fn record_pix_begin(&self, begin: impl FnOnce(u64) -> crate::pix::BeginOutcome) {
        if begin(self.pix_owner).is_tracked() {
            self.pix_active.store(true, Ordering::Release);
        }
    }

    fn record_pix_end(&self, end: impl FnOnce(u64)) {
        if self.pix_active.load(Ordering::Acquire) {
            end(self.pix_owner);
        }
    }

    fn drop_pix_owner(&mut self, drop_owner: impl FnOnce(u64, u32)) {
        if std::mem::replace(self.pix_active.get_mut(), false) {
            drop_owner(self.pix_owner, self.kind);
        }
    }

    fn drop_pix_with_cell(&mut self, cell: &std::sync::OnceLock<Option<crate::host::Host>>) {
        self.drop_pix_owner(|owner, kind| {
            if let Some(host) = crate::host::initialized(cell) {
                host.queue_pix_drop_owner(kind, owner);
            }
        });
    }
}

impl Drop for Queue {
    fn drop(&mut self) {
        self.drop_pix_with_cell(crate::host::host_cell());
    }
}

/// One queued PIX operation on a waiting title queue.
#[derive(Clone, Debug, PartialEq, Eq)]
enum PixOp {
    SetMarker(String),
    BeginEvent(String),
    EndEvent,
}

/// One thing a waiting queue holds back.
enum Held<V = crate::list::ValueWait, L = crate::list::Detached> {
    /// The queue waits for the fence to reach the value.
    Wait(crate::fence::FenceRef, u64),
    /// A list of the next submission waits for a memory value.
    Value(V),
    /// A submission: the lists' host sides, taken from the title's lists
    /// (which it may reset meanwhile), and the order they run in; and per
    /// host queue (`crate::queues`) the fence value from which the card has
    /// run what came before the bottom-of-pipe write that met a wait before
    /// it ([`value_met`]; 0: none).
    Run(Vec<L>, Vec<usize>, [u64; 2]),
    /// A signal of the queue's, due after what it holds before it.
    Signal(crate::fence::FenceRef, u64),
    /// A PIX marker/event operation ordered behind held waits/submissions.
    Pix(PixOp),
}

/// The queues that hold something (their addresses). A queue is taken off
/// it and freed with this lock and [`RELEASING`] held ([`release`]): who
/// reads a queue through it holds one of the two.
static WAITING: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

/// One pass of [`release_held`] at a time. A queue's own submissions keep
/// their order without it: a pass holds the queue's `held` lock from
/// taking a submission off its front until the submission is published, so a
/// second pass cannot send the one behind it first. What it orders is the
/// pass's last word, [`STANDS_AT_VALUE`]: each pass says whether a queue
/// is left standing at an unmet memory value, and with two passes at once
/// an older pass's "no" could land after a newer pass's "yes", and the
/// watcher ([`watch_values`]) would sleep while a queue stands at the gate.
/// When a late submission hits the host flight-line ceiling, the pass
/// publishes that prefix and releases `q.held`, `RELEASING`, and evicted
/// buffers before waiting in [`crate::host::wait_late_room`], then reacquires
/// `RELEASING` and restarts from a fresh [`WAITING`] snapshot. It also keeps
/// a queue from being freed while a pass reads it from its copy of
/// [`WAITING`] ([`release`]).
static RELEASING: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Set when a speculative `release_held(false, _)` sees `RELEASING` busy and
/// returns without blocking; the current holder re-checks after its pass.
static RECHECK: AtomicBool = AtomicBool::new(false);

/// Who waits to take [`RELEASING`] ([`RELEASE_WAITED`]'s places).
#[derive(Clone, Copy)]
pub(crate) enum Releaser {
    /// The title's queue calls: a submission, a wait, the release of a
    /// queue.
    Queue = 0,
    /// The title's present.
    Present = 1,
    /// A fence set at once by a signal (`crate::fence`): the title's
    /// signal on the fence, or a queue's that nothing holds back.
    Fence = 2,
    /// The thread that looks at the queues after a landing
    /// (`crate::host`).
    Helper = 3,
    /// The thread that watches the memory value a queue stands at
    /// ([`watch_values`]).
    Watcher = 4,
}

/// Since the last frame-rate line: microseconds spent waiting to take
/// [`RELEASING`], by [`Releaser`].
static RELEASE_WAITED: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

/// [`RELEASING`], taken for `by`, its wait counted.
fn releasing(by: Releaser) -> std::sync::MutexGuard<'static, ()> {
    let waiting = std::time::Instant::now();
    let one = lock(&RELEASING);
    RELEASE_WAITED[by as usize].fetch_add(waiting.elapsed().as_micros() as u64, Ordering::Relaxed);
    one
}

/// For the frame-rate line: [`RELEASE_WAITED`] since the last one, and
/// zeroed.
pub(crate) fn release_waited() -> [u64; 5] {
    RELEASE_WAITED.each_ref().map(|w| w.swap(0, Ordering::Relaxed))
}

/// Whether a queue stands at a wait for a memory value that is not met
/// ([`release_held`] says so each time it has looked), and the word for the
/// thread that watches such memory ([`watch_values`]).
static STANDS_AT_VALUE: (std::sync::Mutex<bool>, std::sync::Condvar) =
    (std::sync::Mutex::new(false), std::sync::Condvar::new());

/// How often the memory of a value wait a queue stands at is read.
const VALUE_WATCH: std::time::Duration = std::time::Duration::from_micros(100);

/// The thread that reads the memory value a queue stands at, while one
/// does, and has the queues looked at once it is met.
///
/// A queue's wait for a memory value is the card's on the console: the
/// card goes on when the value is there, whoever stored it. The title
/// stores one such value with its CPU, with no call of ours behind the
/// store: its CPU gate word, by a job that nothing on its CPU waits for.
/// Everything else that
/// looks at the queues is a call of the title's or a landing of ours
/// ([`release_held`]'s callers), and the title need not make one: its
/// render thread, in a synchronous texture read-back, submits and then
/// spins on its fence's memory, the signal of which the queue holds behind
/// the gate's wait. With the store after the last look, no frame followed
/// (five runs, the first frame of the world at a cap of
/// 60).
fn watch_values() {
    crate::host::frame_thread();
    loop {
        {
            let mut stands = lock(&STANDS_AT_VALUE.0);
            while !*stands {
                let _noted = crate::stall::doing(crate::stall::Doing::Idle, 0);
                stands = STANDS_AT_VALUE.1.wait(stands).unwrap_or_else(|e| e.into_inner());
            }
        }
        std::thread::sleep(VALUE_WATCH);
        // Without a wait for a lock a looker holds: it looks itself.
        let met = WAITING.try_lock().is_ok_and(|waiting| {
            waiting.iter().any(|&q| {
                // SAFETY: a live queue: one is freed and taken off the list with the list locked ([`release`]).
                let held = unsafe { &(*(q as *const Queue)).held };
                held.try_lock().is_ok_and(|held| matches!(held.first(), Some(Held::Value(wait)) if wait.met()))
            })
        });
        if met {
            static SEEN: AtomicU64 = AtomicU64::new(0);
            let seen = SEEN.fetch_add(1, Ordering::Relaxed) + 1;
            if seen <= 4 || seen.is_power_of_two() {
                tracing::debug!(
                    times = seen,
                    "queues: a memory value a queue stood at was stored with no call behind it; the queues are looked at"
                );
            }
            release_held(false, Releaser::Watcher);
        }
    }
}

/// Says whether a queue stands at an unmet wait for a memory value
/// ([`STANDS_AT_VALUE`]), and starts the thread that watches for it.
fn stands_at_value(stands: bool) {
    let mut now = lock(&STANDS_AT_VALUE.0);
    if *now == stands {
        return;
    }
    *now = stands;
    drop(now);
    if stands {
        static WATCHER: std::sync::Once = std::sync::Once::new();
        WATCHER.call_once(|| {
            if let Err(e) = std::thread::Builder::new().name("larp-value-wait".into()).spawn(watch_values) {
                tracing::warn!(error = %e, "queues: no thread to watch the memory values they wait for");
            }
        });
        STANDS_AT_VALUE.1.notify_one();
    }
}

fn lock<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

// Queues wait for fences, and a list is cut into host lists at its waits
// for memory values (`crate::list::cut`): a queue runs a submission part by
// part ([`submit_cut`]), standing at each wait until the value is in
// memory, with everything recorded before the wait run and its
// bottom-of-pipe writes done, as on the console.
//
// Holding a submission whole made the title's queues wait for each other:
// a graphics submission was held for a value a compute list writes, and
// that compute list for a value an earlier list of the same graphics
// submission writes. Nothing moved until the present forced it, and the
// title reached its present only after waiting about 2.5 s, every frame
// (four runs: 2.4-2.9 s from the last submission to the present call,
// 13-32 ms before waits were honoured; the frame's main graphics
// submissions, 88 lists, ran forced, the compute lists before them).
// Held list by list a wait still held its whole list: the title's lists
// are chains of jobs, each behind a wait for a value another queue's list
// writes in the middle of its own chain (one frame: a compute
// list of 433 commands with 13 waits; graphics lists of the form "341
// dispatches, wait, draws"), so two lists each waited for a write behind
// the other's wait and only the present moved them, in the wrong order.
//
// A present runs what queues still hold: a wait is not kept across frames.

/// A submission to a queue whose lists are cut at their waits.
/// The lists before the first one that waits run at once if the queue
/// holds nothing; the rest goes behind what the queue holds, part by part
/// (`crate::list::detach_parts`): the waits of a part, then its host
/// lists. [`release_held`] runs the queue's line as far as the values are
/// there, now and whenever a submission has run.
fn submit_cut(this: This, lists: &[This]) {
    let Some(host) = crate::host::host() else {
        return;
    };
    let first = if lock(&queue(this).held).is_empty() {
        lists
            .iter()
            .position(|&l| crate::list::cut_list(l))
            .unwrap_or(lists.len())
    } else {
        0
    };
    #[cfg(feature = "diagnostics")]
    crate::capture::op(this as usize, || {
        let named: Vec<String> = lists
            .iter()
            .map(|&l| match crate::list::host_list(l) {
                Some(h) => format!("{:#x}", std::ptr::from_ref(h) as usize),
                None => format!("title {l:?}"),
            })
            .collect();
        format!(
            "SUBMIT queue kind {:?} held {} lists {named:?} (the first {first} run at once, the rest part by part)",
            Some(queue(this).kind),
            first < lists.len()
        )
    });
    if first > 0 && crate::host::late() {
        // Sent to the card and not waited for: their host sides are taken
        // from the title's lists (which it may reset before they have run)
        // and come back, with their tables' slots, when they are settled.
        // Large submissions are split into closed groups (`sendprep`) so the
        // GPU starts executing earlier groups while later groups prepare.
        crate::host::sendprep::execute(host, &lists[..first], crate::queues::for_kind(queue(this).kind));
    } else if first > 0 {
        let now: Vec<_> = lists[..first]
            .iter()
            .flat_map(|&l| crate::list::host_lists_of(l))
            .collect();
        host.execute(&now);
        // They have run: their descriptor tables' slots are free again, as
        // on the path without cuts ([`execute`]). This path replaced that
        // one without the call, so the lists that run at once kept their
        // slots until the title's reset and the ring ran out as before
        // (one run: 3,143 of 15,942 tables refused in one frame).
        crate::list::tables_done(&lists[..first]);
    }
    // An upscaler dispatch among them is the one the next present's frame
    // generation goes by, whether its list runs now or is held at a wait:
    // the present runs what the queues still hold before it shows anything.
    crate::dlssfg::submitted(lists);
    if first < lists.len() {
        let parts = crate::list::detach_parts(&lists[first..]);
        static SEEN: AtomicU64 = AtomicU64::new(0);
        if SEEN.fetch_add(1, Ordering::Relaxed) < 8 {
            tracing::debug!(
                kind = queue(this).kind,
                lists = lists.len(),
                run_at_once = first,
                parts = parts.len(),
                waits = parts.iter().map(|p| p.0.len()).sum::<usize>(),
                "queues: a submission is given to its queue part by part (its lists wait for memory values)"
            );
        }
        {
            let q = queue(this);
            let mut held = lock(&q.held);
            for (waits, taken, order) in parts {
                held.extend(waits.into_iter().map(Held::Value));
                held.push(Held::Run(taken, order, [0; 2]));
            }
            ensure_held_pin(this, q, &held);
        }
        let mut waiting = lock(&WAITING);
        if !waiting.contains(&(this as usize)) {
            waiting.push(this as usize);
        }
    }
    // What ran may be what another queue waits for, and what was just
    // given to the queue may be free to run already.
    release_held(false, Releaser::Queue);
}

/// Adds `what()` to what the queue holds, if it holds anything (it waits
/// for a fence): whether it was added.
fn hold(this: This, what: impl FnOnce() -> Held) -> bool {
    if this.is_null() {
        return false;
    }
    let q = queue(this);
    let mut held = lock(&q.held);
    if held.is_empty() {
        return false;
    }
    held.push(what());
    ensure_held_pin(this, q, &held);
    true
}

/// Computes the merged `[u64; 2]` cross-queue wait when coalescing the next
/// ready `Held::Run` separated by already-met `Held::Value` waits. Returns
/// `None` if merging would increase the wait on `other_q`.
fn can_coalesce_after(
    current: [u64; 2],
    waits_after: &[[u64; 2]],
    next_after: [u64; 2],
    other_q: usize,
) -> Option<[u64; 2]> {
    let mut merged = current;
    for a in waits_after {
        merged[0] = merged[0].max(a[0]);
        merged[1] = merged[1].max(a[1]);
    }
    merged[0] = merged[0].max(next_after[0]);
    merged[1] = merged[1].max(next_after[1]);
    (merged[other_q] <= current[other_q]).then_some(merged)
}

fn can_skip_between_runs<V, L>(all: bool, item: &Held<V, L>) -> bool {
    matches!(item, Held::Value(_)) || (all && matches!(item, Held::Wait(..)))
}

fn lists_may_write_wait(lists: &[crate::list::Detached], wait: &crate::list::ValueWait) -> bool {
    let (start, bytes) = wait.place();
    let end = start.saturating_add(bytes);
    lists.iter().any(|l| l.host().may_write_range(start, end))
}

fn warn_unmet_value_at_present(q: usize, wait: &crate::list::ValueWait) {
    static SEEN: AtomicU64 = AtomicU64::new(0);
    if SEEN.fetch_add(1, Ordering::Relaxed) < 16 {
        tracing::warn!(
            queue = format_args!("{q:#x}"),
            ?wait,
            "queues: a wait for a memory value was not met at a present; the queue runs on"
        );
    }
}

/// Coalesces subsequent `Held::Run` parts in `held` into `(lists, order, after)`
/// across skippable waits when cross-queue wait ordering and (in forced drain)
/// the 6-source write guard permit. Returns how many merged parts crossed at
/// least one intervening wait (`C::PartsTogether`).
fn coalesce_held_runs<V, L>(
    all: bool,
    max_lists: usize,
    held: &mut Vec<Held<V, L>>,
    lists: &mut Vec<L>,
    order: &mut Vec<usize>,
    after: &mut [u64; 2],
    other_q: usize,
    mut check_value: impl FnMut(&V) -> Option<[u64; 2]>,
    mut may_write: impl FnMut(&[L], &V) -> bool,
    mut on_unmet_value: impl FnMut(&V),
) -> u64 {
    let mut merged_across_gaps = 0u64;
    loop {
        let between = held
            .iter()
            .take_while(|h| can_skip_between_runs(all, h))
            .count();
        let Some(Held::Run(next_lists, _, next_after)) = held.get(between) else {
            break;
        };
        if lists.len().saturating_add(next_lists.len()) > max_lists {
            break;
        }
        let mut waits_after = Vec::with_capacity(between);
        let mut unmet = Vec::new();
        let mut can_merge = true;
        for (idx, h) in held[..between].iter().enumerate() {
            if let Held::Value(w) = h {
                if let Some(a) = check_value(w) {
                    waits_after.push(a);
                } else if !all || may_write(lists, w) {
                    can_merge = false;
                    break;
                } else {
                    unmet.push(idx);
                }
            }
        }
        if !can_merge {
            break;
        }
        let Some(merged_after) = can_coalesce_after(*after, &waits_after, *next_after, other_q)
        else {
            break;
        };
        let mut unmet_pos = 0usize;
        for (idx, item) in held.drain(..between).enumerate() {
            if all
                && unmet.get(unmet_pos) == Some(&idx)
                && let Held::Value(w) = item
            {
                unmet_pos += 1;
                on_unmet_value(&w);
            }
        }
        let Held::Run(next_lists, next_order, _) = held.remove(0) else {
            unreachable!();
        };
        if between > 0 {
            merged_across_gaps += 1;
        }
        let base = lists.len();
        lists.extend(next_lists);
        order.extend(next_order.into_iter().map(|i| i + base));
        *after = merged_after;
    }
    merged_across_gaps
}

enum QueueSnapshot {
    Inline([usize; 5], usize),
    Spill(Vec<usize>),
}

impl QueueSnapshot {
    fn from_slice(src: &[usize]) -> Self {
        if src.len() <= 5 {
            let mut buf = [0usize; 5];
            buf[..src.len()].copy_from_slice(src);
            Self::Inline(buf, src.len())
        } else {
            Self::Spill(src.to_vec())
        }
    }

    fn as_slice(&self) -> &[usize] {
        match self {
            Self::Inline(buf, len) => &buf[..*len],
            Self::Spill(vec) => vec.as_slice(),
        }
    }
}

/// Returned by [`drain_held_core`] when publishing a `Held::Run` reached the
/// host flight-line ceiling and the caller must release `RELEASING`, `evicted`,
/// and unpinned queues before waiting for room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DrainFull {
    host_cap: usize,
    /// Opaque queue address (never dereferenced across unlock) used only to
    /// rotate the fresh [`WAITING`] snapshot cursor past `last_q` on restart.
    last_q: usize,
}

/// Deferred internal COM pin releases for queues whose last `Held::Run` /
/// `Held::Signal` drained. Declared before any `RELEASING` guard so pins drop
/// strictly outside `q.held` and `RELEASING`, including on unwind.
#[derive(Default)]
struct UnpinQueues(Vec<This>);

impl UnpinQueues {
    fn push(&mut self, q: This) {
        self.0.push(q);
    }

    fn flush(&mut self) {
        for q in self.0.drain(..) {
            release_inner(q, false);
        }
    }
}

impl Drop for UnpinQueues {
    fn drop(&mut self) {
        for q in self.0.drain(..) {
            release_inner(q, true);
        }
    }
}

fn has_owned_work<V, L>(held: &[Held<V, L>]) -> bool {
    held.iter().any(|h| matches!(h, Held::Run(..) | Held::Signal(..)))
}

/// Pins `this` with an internal COM reference while `held` contains any
/// `Held::Run` or `Held::Signal`, so a title's final `release(q)` while a
/// drainer is paused unlocked on a capacity wait never drops unsubmitted
/// detached lists (`#2246`) or loses retained signals. Must hold `q.held`.
fn ensure_held_pin(this: This, q: &Queue, held: &[Held]) {
    if !q.held_pin.load(Ordering::Relaxed) && has_owned_work(held) {
        object::add_ref(this);
        q.held_pin.store(true, Ordering::Release);
    }
}

/// Schedules releasing the internal COM pin once `held` no longer contains any
/// `Held::Run` or `Held::Signal`. Must hold `q.held`; `unpin` must be flushed
/// strictly after dropping `q.held` and `RELEASING`.
fn release_held_pin_if_done(q_addr: usize, q: &Queue, held: &[Held], unpin: &mut UnpinQueues) {
    if q.held_pin.load(Ordering::Relaxed) && !has_owned_work(held) {
        q.held_pin.store(false, Ordering::Release);
        unpin.push(q_addr as This);
    }
}

trait DrainOps {
    fn value_met(&mut self, wait: &crate::list::ValueWait) -> Option<[u64; 2]> {
        value_met(wait)
    }

    fn run_held(
        &mut self,
        q: &Queue,
        all: bool,
        held: &mut Vec<Held>,
        lists: Vec<crate::list::Detached>,
        order: Vec<usize>,
        after: [u64; 2],
        evicted: &mut crate::host::RecycledBindBuffers,
    ) -> Option<usize>;

    fn signal_held(&mut self, fence: crate::fence::FenceRef, value: u64) {
        if !crate::host::late_signal(fence.as_this(), value) {
            crate::fence::set(fence.as_this(), value);
        }
    }

    fn pix_held(&mut self, q: &Queue, op: PixOp) {
        emit_pix_op(q, op);
    }

    fn wait_late_room(&mut self, host_cap: usize) {
        crate::host::wait_late_room(host_cap);
    }
}

struct LiveDrainOps;

impl DrainOps for LiveDrainOps {
    fn run_held(
        &mut self,
        q: &Queue,
        all: bool,
        held: &mut Vec<Held>,
        mut lists: Vec<crate::list::Detached>,
        mut order: Vec<usize>,
        mut after: [u64; 2],
        evicted: &mut crate::host::RecycledBindBuffers,
    ) -> Option<usize> {
        if crate::host::late()
            && let Some(host) = crate::host::host()
        {
            let host_q = crate::queues::for_kind(q.kind);
            let other_q = 1 - host_q;
            // Coalesce adjacent `Held::Run` parts across ready `Held::Value`
            // waits — and during forced present drain (`all`), also across
            // `Held::Wait` and disjoint unmet `Held::Value` waits — while
            // stopping on `Held::Signal`, `Held::Pix`, `other_q` wait increase,
            // or any unmet `Held::Value` whose range `lists` may write.
            let max_lists = crate::host::host_list_cap_for(crate::cardmem::small_card());
            let q_addr = std::ptr::from_ref(q) as usize;
            let merged = coalesce_held_runs(
                all,
                max_lists,
                held,
                &mut lists,
                &mut order,
                &mut after,
                other_q,
                value_met,
                lists_may_write_wait,
                |wait| warn_unmet_value_at_present(q_addr, wait),
            );
            #[cfg(feature = "diagnostics")]
            if merged > 0 {
                crate::copystat::add(crate::copystat::C::PartsTogether, merged);
            }
            #[cfg(not(feature = "diagnostics"))]
            let _ = merged;
            // Not waited for: the host keeps the lists until they are settled.
            // Returns `Some(host_cap)` when the flight line reached capacity so
            // `drain_held_core` can release `q.held`, `RELEASING`, and `evicted`
            // before calling `wait_late_room`.
            host.execute_late(lists, order, host_q, after, evicted)
        } else {
            let _ = after;
            let ran = {
                let runs: Vec<&crate::host::HostList> =
                    order.iter().map(|&i| lists[i].host()).collect();
                match crate::host::host() {
                    Some(host) => {
                        host.execute(&runs);
                        true
                    }
                    None => false,
                }
            };
            // They have run: their host lists are used again.
            if ran {
                crate::list::recycle_into(lists, &order, evicted);
            }
            None
        }
    }
}

#[cfg(test)]
struct PixTestOps<F>(F);

#[cfg(test)]
impl<F: FnMut(&Queue, PixOp)> DrainOps for PixTestOps<F> {
    fn run_held(
        &mut self,
        q: &Queue,
        all: bool,
        held: &mut Vec<Held>,
        lists: Vec<crate::list::Detached>,
        order: Vec<usize>,
        after: [u64; 2],
        evicted: &mut crate::host::RecycledBindBuffers,
    ) -> Option<usize> {
        LiveDrainOps.run_held(q, all, held, lists, order, after, evicted)
    }

    fn pix_held(&mut self, q: &Queue, op: PixOp) {
        (self.0)(q, op);
    }
}

#[cfg(test)]
fn drain_held_with(
    all: bool,
    evicted: &mut crate::host::RecycledBindBuffers,
    unpin: &mut UnpinQueues,
    on_pix: impl FnMut(&Queue, PixOp),
) -> Option<DrainFull> {
    let mut ops = PixTestOps(on_pix);
    drain_held_core(all, None, evicted, unpin, &mut ops)
}

struct PrefixOutcome {
    moved: bool,
    at_value: bool,
    wait_host_cap: Option<usize>,
}

#[allow(clippy::too_many_arguments)]
fn drain_queue_prefix<V, L, C>(
    all: bool,
    held: &mut Vec<Held<V, L>>,
    ctx: &mut C,
    mut check_value: impl FnMut(&mut C, &V) -> Option<[u64; 2]>,
    mut on_unmet_value: impl FnMut(&mut C, &V),
    mut on_run: impl FnMut(&mut C, &mut Vec<Held<V, L>>, Vec<L>, Vec<usize>, [u64; 2]) -> Option<usize>,
    mut on_signal: impl FnMut(&mut C, crate::fence::FenceRef, u64),
    mut on_pix: impl FnMut(&mut C, PixOp),
) -> PrefixOutcome {
    let mut moved = false;
    let mut at_value = false;
    let mut wait_host_cap = None;
    loop {
        let met = match held.first() {
            None => break,
            Some(Held::Wait(fence, value))
                if !all && crate::fence::value(fence.as_this()) < *value =>
            {
                break;
            }
            Some(Held::Value(wait)) => match check_value(ctx, wait) {
                None if !all => {
                    at_value = true;
                    break;
                }
                met => met,
            },
            Some(_) => None,
        };
        match held.remove(0) {
            Held::Wait(..) => {}
            Held::Value(wait) => {
                // The part behind the wait goes behind the write
                // that meets it, on whichever host queue.
                if let Some(after) = met
                    && let Some(Held::Run(_, _, behind)) =
                        held.iter_mut().find(|h| matches!(h, Held::Run(..)))
                {
                    for (b, a) in behind.iter_mut().zip(after) {
                        *b = (*b).max(a);
                    }
                }
                // Passed at a present without being met: what the
                // queue stood at.
                if all && met.is_none() {
                    on_unmet_value(ctx, &wait);
                }
            }
            Held::Run(lists, order, after) => {
                wait_host_cap = on_run(ctx, held, lists, order, after);
            }
            // Behind what was sent to the card and not waited
            // for, if anything was.
            Held::Signal(fence, value) => {
                on_signal(ctx, fence, value);
            }
            Held::Pix(op) => {
                on_pix(ctx, op);
            }
        }
        moved = true;
        if wait_host_cap.is_some() {
            break;
        }
    }
    PrefixOutcome {
        moved,
        at_value,
        wait_host_cap,
    }
}

fn drain_held_core(
    all: bool,
    mut start_after: Option<usize>,
    evicted: &mut crate::host::RecycledBindBuffers,
    unpin: &mut UnpinQueues,
    ops: &mut impl DrainOps,
) -> Option<DrainFull> {
    // Whether a queue is left standing at a memory value: the last pass
    // over the queues says (it moves nothing).
    let mut at_value;
    loop {
        at_value = false;
        let queues = {
            let waiting = lock(&WAITING);
            QueueSnapshot::from_slice(&waiting)
        };
        let slice = queues.as_slice();
        let start = start_after
            .take()
            .and_then(|prev| slice.iter().position(|&q| q == prev))
            .map_or(0, |pos| (pos + 1) % slice.len());
        let mut moved = false;
        for &q in slice[start..].iter().chain(&slice[..start]) {
            // SAFETY: a live queue: one is freed and taken off the list
            // only with `RELEASING` held, which this pass holds
            // ([`release`]).
            let q_ref = unsafe { &*(q as *const Queue) };
            let mut held = lock(&q_ref.held);
            let outcome = drain_queue_prefix(
                all,
                &mut held,
                ops,
                |ops, wait| ops.value_met(wait),
                |_, wait| warn_unmet_value_at_present(q, wait),
                |ops, held, lists, order, after| {
                    // Diagnostics: the fed heap's check names the
                    // lists a released part (`crate::heapfeed::Released`).
                    #[cfg(feature = "diagnostics")]
                    let _released = crate::heapfeed::Released::part();
                    #[cfg(feature = "diagnostics")]
                    crate::capture::op(q, || {
                        format!(
                            "RUN held submission of {} lists (forced {all})",
                            order.len()
                        )
                    });
                    let wait_host_cap =
                        ops.run_held(q_ref, all, held, lists, order, after, evicted);
                    if all {
                        #[cfg(feature = "diagnostics")]
                        crate::copystat::add(crate::copystat::C::Forced, 1);
                        static ONCE: AtomicBool = AtomicBool::new(false);
                        if !ONCE.swap(true, Ordering::Relaxed) {
                            tracing::warn!(
                                "queues: a queue still held a submission at a present; its fence was not reached"
                            );
                        }
                    }
                    wait_host_cap
                },
                |ops, fence, value| ops.signal_held(fence, value),
                |ops, op| ops.pix_held(q_ref, op),
            );
            moved |= outcome.moved;
            at_value |= outcome.at_value;
            if held.is_empty() {
                lock(&WAITING).retain(|&w| w != q);
            }
            release_held_pin_if_done(q, q_ref, &held, unpin);
            drop(held);
            if let Some(host_cap) = outcome.wait_host_cap {
                // Never publish a false all-clear (`false`) from a partial scan;
                // if an earlier queue already stood at an unmet value, ensure
                // the value watcher stays awake while waiting for flight room.
                if at_value {
                    stands_at_value(true);
                }
                return Some(DrainFull { host_cap, last_q: q });
            }
        }
        if !moved {
            break;
        }
    }
    stands_at_value(at_value);
    None
}

fn try_releasing() -> Option<std::sync::MutexGuard<'static, ()>> {
    match RELEASING.try_lock() {
        Ok(g) => Some(g),
        Err(std::sync::TryLockError::Poisoned(e)) => Some(e.into_inner()),
        Err(std::sync::TryLockError::WouldBlock) => None,
    }
}

/// Runs what waiting queues hold as far as their fences have been reached
/// (`all`: all of it), each queue's in the order it was given. Called
/// where a fence may have moved: after a signal and after a submission (a
/// list's bottom-of-pipe write may be into a fence), never from inside
/// one. `by` says who calls, for the count of waits to take
/// [`RELEASING`].
pub(crate) fn release_held(all: bool, by: Releaser) {
    release_held_with(all, by, &mut LiveDrainOps);
}

fn release_held_with(all: bool, by: Releaser, ops: &mut impl DrainOps) {
    if lock(&WAITING).is_empty() {
        return;
    }
    let _zones = crate::submitzones::enter(crate::submitzones::Place::Release);
    // Declared before `guard` so unpinned queues and evicted bind buffers drop
    // strictly after `RELEASING` is released even on unwind.
    let mut unpin = UnpinQueues::default();
    let mut evicted = crate::host::RecycledBindBuffers::default();
    // Only speculative queue/helper/watcher passes may return on contention;
    // fence signals stay synchronous so a rapid fence rewind cannot hide an
    // intermediate signal value, and present drains synchronously.
    let begin = || {
        if crate::perf_flags::opt_release_held()
            && !all
            && !matches!(by, Releaser::Fence | Releaser::Present)
        {
            RECHECK.store(true, Ordering::SeqCst);
            try_releasing()
        } else {
            Some(releasing(by))
        }
    };
    let mut start_after = None;
    let mut next = begin();
    while let Some(guard) = next {
        RECHECK.store(false, Ordering::SeqCst);
        let full = drain_held_core(all, start_after.take(), &mut evicted, &mut unpin, ops);
        drop(guard);
        drop(std::mem::take(&mut evicted));
        unpin.flush();
        next = if let Some(DrainFull { host_cap, last_q }) = full {
            ops.wait_late_room(host_cap);
            start_after = Some(last_q);
            begin()
        } else if RECHECK.load(Ordering::SeqCst) {
            try_releasing()
        } else {
            None
        };
    }
}

/// At a present: runs the normal pass (when `late`) across any full-line
/// capacity waits until a non-full exit, then runs the forced pass across any
/// full-line capacity waits until a non-full exit before returning to present.
fn release_held_at_present(late: bool) {
    release_held_at_present_with(late, &mut LiveDrainOps);
}

fn release_held_at_present_with(late: bool, ops: &mut impl DrainOps) {
    if lock(&WAITING).is_empty() {
        return;
    }
    let mut unpin = UnpinQueues::default();
    let mut evicted = crate::host::RecycledBindBuffers::default();
    let _zones = crate::submitzones::enter(crate::submitzones::Place::Release);
    let mut guard = releasing(Releaser::Present);
    if late {
        let mut start_after = None;
        loop {
            RECHECK.store(false, Ordering::SeqCst);
            let full = drain_held_core(false, start_after.take(), &mut evicted, &mut unpin, ops);
            let Some(DrainFull { host_cap, last_q }) = full else {
                break;
            };
            drop(guard);
            drop(std::mem::take(&mut evicted));
            unpin.flush();
            ops.wait_late_room(host_cap);
            start_after = Some(last_q);
            guard = releasing(Releaser::Present);
        }
    }
    let mut start_after = None;
    loop {
        RECHECK.store(false, Ordering::SeqCst);
        let full = drain_held_core(true, start_after.take(), &mut evicted, &mut unpin, ops);
        let Some(DrainFull { host_cap, last_q }) = full else {
            break;
        };
        drop(guard);
        drop(std::mem::take(&mut evicted));
        unpin.flush();
        ops.wait_late_room(host_cap);
        start_after = Some(last_q);
        guard = releasing(Releaser::Present);
    }
    drop(guard);
    drop(evicted);
    unpin.flush();
    if RECHECK.load(Ordering::SeqCst) {
        release_held_with(false, Releaser::Present, ops);
    }
}

/// What each waiting queue holds, for the stall report (`crate::stall`):
/// its kind, what it stands at with the value there now, and what is
/// behind that. A title thread that waits for a fence a queue holds a
/// signal of, before the present that would run the queue on, waits for
/// good (the title's synchronous texture read-back does, in three runs).
/// Looks without waiting: a lock found held is said.
pub(crate) fn held_report() -> Vec<String> {
    let Ok(waiting) = WAITING.try_lock() else {
        return vec!["queues: the list of waiting queues is locked".into()];
    };
    let mut lines = Vec::new();
    for &q in waiting.iter() {
        // SAFETY: a live queue: one is freed and taken off the list with the list locked ([`release`]).
        let queue = unsafe { &*(q as *const Queue) };
        let Ok(held) = queue.held.try_lock() else {
            lines.push(format!("queue {q:#x} kind {}: what it holds is locked", queue.kind));
            continue;
        };
        let stands = match held.first() {
            None => "nothing".to_string(),
            Some(Held::Wait(fence, value)) => {
                format!(
                    "a wait for the fence {:#x} to reach {value} (now {})",
                    fence.addr(),
                    crate::fence::value(fence.as_this())
                )
            }
            Some(Held::Value(wait)) => format!("{wait:?} (in memory now: {:?})", wait.now()),
            Some(Held::Run(_, order, _)) => format!("a submission of {} lists", order.len()),
            Some(Held::Signal(fence, value)) => format!("a signal of the fence {:#x} to {value}", fence.addr()),
            Some(Held::Pix(op)) => match op {
                PixOp::SetMarker(name) => format!("a PIX marker ({name})"),
                PixOp::BeginEvent(name) => format!("a PIX event ({name})"),
                PixOp::EndEvent => "a PIX event end".to_string(),
            },
        };
        let count = |f: fn(&Held) -> bool| held.iter().filter(|h| f(h)).count();
        let signals: Vec<String> = held
            .iter()
            .filter_map(|h| match h {
                Held::Signal(fence, value) => {
                    Some(format!("{:#x} to {value} (now {})", fence.addr(), crate::fence::value(fence.as_this())))
                }
                _ => None,
            })
            .take(4)
            .collect();
        lines.push(format!(
            "queue {q:#x} kind {} stands at {stands}; behind it {} fence waits, {} value waits, {} submissions, {} signals {signals:?}",
            queue.kind,
            count(|h| matches!(h, Held::Wait(..))),
            count(|h| matches!(h, Held::Value(_))),
            count(|h| matches!(h, Held::Run(..))),
            count(|h| matches!(h, Held::Signal(..))),
        ));
    }
    lines
}

/// Whether a queue may pass `wait`: memory holds the value, or, with
/// submissions sent to the card without a wait (`crate::host::late`), it
/// will once those in the air have run. If it may, per host queue the
/// fence value from which the card has run what came before the
/// bottom-of-pipe write that meets it (0: none), which the part behind the
/// wait goes behind.
fn value_met(wait: &crate::list::ValueWait) -> Option<[u64; 2]> {
    if wait.met() {
        return Some([0; 2]);
    }
    if crate::host::late() { crate::host::late_met(wait) } else { None }
}

fn queue<'a>(this: This) -> &'a Queue {
    // SAFETY: called from queue methods only.
    unsafe { &*this.cast::<Queue>() }
}

pub(crate) extern "system" fn create(
    _: This,
    desc: *const QueueDesc,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(?desc, "queues: command queue made");
    let queue = Box::new(Queue {
        object: if crate::device::newer() {
            Object::new(&NEWER_FUNCTIONS)
        } else {
            Object::new(&FUNCTIONS)
        },
        kind: desc.kind,
        desc,
        held: Default::default(),
        pix_owner: next_pix_owner(),
        pix_active: AtomicBool::new(false),
        held_pin: AtomicBool::new(false),
    });
    object::hand_out(QUEUE, queue, iid, &QUEUE_IIDS, out)
}

/// The console's queue description: an engine or pipe and a queue on it
/// in place of PC's priority and node mask.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct QueueDescX {
    kind: u32,
    flags: u32,
    engine_or_pipe: u32,
    queue: u32,
}

/// Device method `CreateCommandQueueX`. The host picks engines itself, so
/// the queue is created as on PC.
pub(crate) extern "system" fn create_x(
    this: This,
    desc: *const QueueDescX,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(&x) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(desc = ?x, "queues: console command queue made");
    let desc = QueueDesc {
        kind: x.kind,
        priority: 0,
        flags: x.flags,
        nodes: 1,
    };
    create(this, &desc, iid, out)
}

extern "system" fn query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(
        QUEUE,
        iid,
        object::is(iid, &QUEUE_IIDS).then_some(this),
        out,
    )
}
/// The title's release of a queue reference. The last one frees the queue,
/// which may still be in [`WAITING`]; whoever reads a queue through that
/// list holds [`RELEASING`] (a pass of [`release_held`], from its copy of
/// the list to its end) or the list's own lock (the memory value watcher,
/// the stall report). So the last release takes both, in a pass's order,
/// takes the queue off the list and frees it before either is let go: no
/// one finds it there freed. A release that leaves a reference takes
/// neither.
extern "system" fn release(this: This) -> u32 {
    release_inner(this, true)
}

fn release_inner(this: This, handoff_recheck: bool) -> u32 {
    let mut held_releasing = false;
    let count = object::release_boxed_held::<Queue, _>(this, || {
        let one = releasing(Releaser::Queue);
        held_releasing = true;
        let mut waiting = lock(&WAITING);
        waiting.retain(|&q| q != this as usize);
        (one, waiting)
    });
    // Hand off any speculative rescan that saw `RELEASING` busy while this
    // queue was being destroyed.
    if handoff_recheck && held_releasing && RECHECK.load(Ordering::SeqCst) {
        release_held(false, Releaser::Queue);
    }
    count
}

/// Runs the lists' host lists and waits for them (decision 0007). A queue
/// that waits for a fence keeps them until the fence is reached.
extern "system" fn execute(this: This, count: u32, lists: *const This) {
    if lists.is_null() {
        return;
    }
    let _timed = crate::framewaits::call(crate::framewaits::Call::Execute);
    if let Some(host) = crate::host::host() {
        // SAFETY: the title passes `count` lists.
        let lists = unsafe { std::slice::from_raw_parts(lists, count as usize) };
        larp_tracy::title_thread_name("title: submits");
        let _zones = crate::submitzones::enter(crate::submitzones::Place::Queue);
        #[cfg(feature = "diagnostics")]
        crate::passes::submitted(
            this as usize,
            if this.is_null() { u32::MAX } else { queue(this).kind },
            lists.iter().flat_map(|&l| crate::list::host_parts(l)),
        );
        if !this.is_null() {
            submit_cut(this, lists);
            return;
        }
        let kept = hold(this, || {
            let (taken, order) = crate::list::detach(lists);
            Held::Run(taken, order, [0; 2])
        });
        // Diagnostics: the order submissions are made in, next to the
        // commands of the frame's `ops` file (which are in recording order).
        #[cfg(feature = "diagnostics")]
        crate::capture::op(this as usize, || {
            let kind = (!this.is_null()).then(|| queue(this).kind);
            // The lists as the frame's other lines name them (their host sides).
            let named: Vec<String> = lists
                .iter()
                .map(|&l| match crate::list::host_list(l) {
                    Some(h) => format!("{:#x}", std::ptr::from_ref(h) as usize),
                    None => format!("title {l:?}"),
                })
                .collect();
            format!("SUBMIT queue kind {kind:?} held {kept} lists {named:?}")
        });
        if kept {
            return;
        }
        let host_lists: Vec<_> = lists
            .iter()
            .flat_map(|&l| crate::list::host_lists_of(l))
            .collect();
        host.execute(&host_lists);
        crate::list::tables_done(lists);
        // What the lists wrote at the bottom of the pipe may be a fence
        // another queue waits for.
        release_held(false, Releaser::Queue);
        return;
    }
    let _ = this;
    static ONCE: AtomicBool = AtomicBool::new(false);
    if !ONCE.swap(true, Ordering::Relaxed) {
        tracing::warn!(count, "queues: command lists submitted with no host device to run them");
    }
}

/// A present's plane as the title fills it (`frame_submit_thread_main`,
/// 72 bytes each): frame token, the plane's resources, then the part of
/// each that is shown and where on the screen (the title gives the whole
/// of one resource over the whole screen, `crate::planes`) and its colour
/// space.
#[repr(C)]
pub(crate) struct Plane {
    token: u64,
    count: u32,
    resources: *const This,
    _source: *const u8,
    _placement: *const u8,
    colour_space: u32,
    _rest: [u32; 7],
}
const _: () = assert!(std::mem::size_of::<Plane>() == 72);
/// The colour space a plane in HDR10 has: PQ over BT.2020
/// (`DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`).
#[cfg(test)]
const HDR10_COLOUR_SPACE: u32 = 12;
/// Submission tagged with the frame it belongs to `(count, lists, frame
/// token, flags)`; frames are paced elsewhere, so it runs as a plain one.
extern "system" fn execute_x(this: This, count: u32, lists: *const This, _token: u64, _flags: u32) {
    execute(this, count, lists);
}
/// Signal with sync settings for the top and bottom of the pipe; our
/// submissions are complete when they return, so it signals at once.
extern "system" fn signal2_x(
    this: This,
    fence: This,
    value: u64,
    _bottom: *const u8,
    _top: *const u8,
) -> HRESULT {
    signal(this, fence, value)
}
fn pix_op_from(marker: crate::pix::DecodedMarker) -> PixOp {
    match marker.kind {
        crate::pix::EventKind::SetMarker => PixOp::SetMarker(marker.name),
        crate::pix::EventKind::BeginEvent => PixOp::BeginEvent(marker.name),
        crate::pix::EventKind::EndEvent => PixOp::EndEvent,
    }
}

fn emit_pix_op(q: &Queue, op: PixOp) {
    let Some(host) = crate::host::host() else {
        return;
    };
    match op {
        PixOp::SetMarker(name) => host.queue_pix_set_marker(q.kind, &name),
        PixOp::BeginEvent(name) => {
            q.record_pix_begin(|owner| host.queue_pix_begin_event(q.kind, owner, &name));
        }
        PixOp::EndEvent => {
            q.record_pix_end(|owner| host.queue_pix_end_event(q.kind, owner));
        }
    }
}

fn apply_pix_marker(this: This, marker: crate::pix::DecodedMarker) {
    apply_pix_marker_with(this, marker, crate::pix::forward_enabled(), emit_pix_op);
}

fn apply_pix_marker_with(
    this: This,
    marker: crate::pix::DecodedMarker,
    forward: bool,
    emit_now: impl FnOnce(&Queue, PixOp),
) {
    crate::pix::log_marker("queue", &marker);
    if !forward || this.is_null() {
        return;
    }
    let q = queue(this);
    let op = pix_op_from(marker);
    let mut held = lock(&q.held);
    if !held.is_empty() {
        held.push(Held::Pix(op));
        return;
    }
    drop(held);
    emit_now(q, op);
}

extern "system" fn set_marker(
    this: This,
    metadata: u32,
    data: *const std::ffi::c_void,
    size: u32,
) {
    // SAFETY: caller passes `data` readable for `size` bytes (or null/0) while queued.
    if let Some(decoded) = unsafe {
        crate::pix::decode_marker_ptr(crate::pix::EventKind::SetMarker, metadata, data, size)
    } {
        apply_pix_marker(this, decoded);
    }
}

extern "system" fn begin_event(
    this: This,
    metadata: u32,
    data: *const std::ffi::c_void,
    size: u32,
) {
    // SAFETY: caller passes `data` readable for `size` bytes (or null/0) while queued.
    if let Some(decoded) = unsafe {
        crate::pix::decode_marker_ptr(crate::pix::EventKind::BeginEvent, metadata, data, size)
    } {
        apply_pix_marker(this, decoded);
    }
}

extern "system" fn end_event(this: This) {
    if crate::pix::enabled() {
        apply_pix_marker(this, crate::pix::DecodedMarker::end_event());
    }
}

extern "system" fn insert_gpu_marker(
    this: This,
    opcode: u8,
    data: *const std::ffi::c_void,
    size: u32,
) {
    // SAFETY: caller passes `data` readable for `size` bytes (or null/0) while queued.
    if let Some(decoded) = unsafe { crate::pix::decode_gpu_marker_ptr(opcode, data, size) } {
        apply_pix_marker(this, decoded);
    }
}

extern "system" fn insert_timing_marker(_this: This, opcode: u8) {
    if crate::pix::enabled() {
        crate::pix::log_timing_marker("queue", opcode);
    }
}
extern "system" fn signal(this: This, fence: This, value: u64) -> HRESULT {
    if !crate::fence::is_fence(fence) {
        return E_INVALIDARG;
    }
    let _zones = crate::submitzones::enter(crate::submitzones::Place::Signal);
    let _timed = crate::framewaits::call(crate::framewaits::Call::Signal);
    crate::framewaits::signalled(fence as usize, value);
    // A queue that waits signals after what it holds.
    if hold(this, || Held::Signal(crate::fence::FenceRef::retain(fence), value)) {
        return S_OK;
    }
    // Behind the submissions sent to the card and not waited for: the
    // fence is set when they are settled.
    if crate::host::late_signal(fence, value) {
        return S_OK;
    }
    let _ = this;
    crate::fence::signal(fence, value)
}
/// From here on the queue runs nothing it is given until `fence` reaches
/// `value`: how the console orders work between queues (the title's
/// compute queue waits for the depth the graphics queue draws). Our
/// submissions run when they are made, so a wait for a value already
/// reached is nothing; otherwise what the queue is given next is held
/// ([`Held`]) until a signal or a list's bottom-of-pipe write gets the
/// fence there.
extern "system" fn wait(this: This, fence: This, value: u64) -> HRESULT {
    if !crate::fence::is_fence(fence) {
        return E_INVALIDARG;
    }
    let _zones = crate::submitzones::enter(crate::submitzones::Place::Wait);
    let _timed = crate::framewaits::call(crate::framewaits::Call::Wait);
    if !this.is_null() {
        let now = crate::fence::value(fence);
        // Whether the title uses this at all (the first calls).
        {
            static CALLS: AtomicU64 = AtomicU64::new(0);
            if CALLS.fetch_add(1, Ordering::Relaxed) < 8 {
                tracing::debug!(kind = queue(this).kind, now, value, "queues: a queue is told to wait for a fence");
            }
        }
        #[cfg(feature = "diagnostics")]
        crate::capture::op(this as usize, || format!("WAIT queue kind {} for fence {fence:?} value {value} (now {now})", queue(this).kind));
        let behind = {
            let mut held = lock(&queue(this).held);
            let behind = !held.is_empty() || now < value;
            if behind {
                held.push(Held::Wait(crate::fence::FenceRef::retain(fence), value));
            }
            behind
        };
        if behind {
            static SEEN: AtomicU64 = AtomicU64::new(0);
            if SEEN.fetch_add(1, Ordering::Relaxed) < 8 {
                tracing::debug!(
                    kind = queue(this).kind,
                    now,
                    value,
                    "queues: a queue waits for a fence not reached yet"
                );
            }
        }
        if behind {
            {
                let mut waiting = lock(&WAITING);
                if !waiting.contains(&(this as usize)) {
                    waiting.push(this as usize);
                }
            }
            // The fence may have got there meanwhile.
            release_held(false, Releaser::Queue);
        }
    }
    let _ = (this, value);
    S_OK
}
/// Ticks per second of GPU timestamps (see [`Written::GpuTimestamp`]).
extern "system" fn timestamp_frequency(_: This, out: *mut u64) -> HRESULT {
    if out.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: checked non-null.
    unsafe { out.write(TIMESTAMP_FREQUENCY) };
    S_OK
}
const TIMESTAMP_FREQUENCY: u64 = 100_000_000;

/// What a list's bottom-of-pipe write stores when the list has run.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Written {
    Value(u64),
    /// The GPU clock: [`TIMESTAMP_FREQUENCY`] ticks per second since the
    /// process started (our GPU work is done on the CPU's timeline).
    GpuTimestamp,
    /// The CPU's performance counter.
    SystemTimestamp,
    /// The qword at this address of a mapped host buffer the list keeps,
    /// as the list's work left it (a host structure's compacted size).
    Mapped(usize),
    /// The answer of a title query at this address (`crate::query`), as
    /// the lists that counted it left it.
    Answer(usize),
    /// Into the layer's own memory, not the title's (`crate::query`'s
    /// answers): this value.
    Own(u64),
    /// Into the layer's own memory: the qword there plus the one at this
    /// address of a mapped host buffer the list keeps (a host query's
    /// count).
    Add(usize),
}

impl Written {
    /// Stores the low `bytes` (4 or 8) of the value at `at`.
    pub(crate) fn write(self, at: *mut u8, bytes: usize) {
        // The layer's own words: an aligned qword held while the list that
        // writes it is.
        let own = || {
            // SAFETY: as above.
            unsafe { &*at.cast::<std::sync::atomic::AtomicU64>() }
        };
        match self {
            Written::Own(v) => {
                own().store(v, std::sync::atomic::Ordering::Relaxed);
                return;
            }
            Written::Add(from) => {
                // SAFETY: a qword of a mapping the list keeps.
                let n = unsafe { std::ptr::read_volatile(from as *const u64) };
                own().fetch_add(n, std::sync::atomic::Ordering::Relaxed);
                return;
            }
            _ => {}
        }
        let value = match self {
            Written::Value(v) => v,
            Written::GpuTimestamp => {
                static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
                let elapsed = START.get_or_init(std::time::Instant::now).elapsed();
                (elapsed.as_nanos() / (1_000_000_000 / u128::from(TIMESTAMP_FREQUENCY))) as u64
            }
            Written::SystemTimestamp => system_timestamp(),
            // SAFETY: a mapped buffer the list keeps until its reset.
            Written::Mapped(from) => unsafe { std::ptr::read_volatile(from as *const u64) },
            Written::Answer(from) => crate::query::landed(from),
            Written::Own(_) | Written::Add(_) => return,
        };
        // SAFETY: the title names writable GPU memory (unified with ours).
        unsafe {
            if bytes == 4 {
                at.cast::<u32>().write_unaligned(value as u32);
            } else {
                at.cast::<u64>().write_unaligned(value);
            }
        }
        // Into a live piece's system copy: the piece does not see it
        // (counted).
        #[cfg(feature = "diagnostics")]
        crate::pieces::ours(at as usize, bytes, crate::pieces::Ours::BottomOfPipe);
        // Into the heap fed in the card's memory: likewise.
        crate::heapfeed::layer_wrote(at as usize, bytes);
    }
}

fn system_timestamp() -> u64 {
    let mut count = 0;
    // SAFETY: a valid out pointer.
    unsafe { windows_sys::Win32::System::Performance::QueryPerformanceCounter(&mut count) };
    count as u64
}

/// Frames presented so far.
static FRAMES: AtomicU64 = AtomicU64::new(0);

/// What runs after each present, on the presenting thread, once the host's
/// Present has returned (`larp-hle` gameinput: the time from a change of
/// pad state to the presents after it).
static ON_PRESENT: std::sync::OnceLock<fn()> = std::sync::OnceLock::new();

/// Sets what runs after each present.
pub fn on_present(hook: fn()) {
    let _ = ON_PRESENT.set(hook);
}

/// Frames presented so far ([`FRAMES`]).
pub(crate) fn presented() -> u64 {
    FRAMES.load(Ordering::Relaxed)
}

/// The plane the others are laid over: the first in the HDR10 colour space
/// that has a resource, else the first plane.
///
/// Under its HDR output mode with an interface plane of its own (which a
/// custom output size brings, through the legacy 4K interface flag), the
/// title gives the interface first (sRGB, 8 bits) and its scene second
/// (HDR10, 10 bits), and the console's display lays the interface over the
/// scene. Taken as the base, the interface would set the swap chain's
/// format (8 bits, so HDR10 never on) and the opaque scene would cover it.
/// Otherwise (SDR, where the scene comes first, or a first plane in the
/// HDR10 colour space) the first plane stays the base.
fn base_plane_for(planes: &[Plane], title_hdr_enabled: bool) -> usize {
    let entries: Vec<_> = planes
        .iter()
        .enumerate()
        .map(|(i, plane)| {
            let valid = (plane.count > 0 && !plane.resources.is_null()).then_some(i);
            (valid, plane.colour_space)
        })
        .collect();
    crate::planes::classify_planes(&entries, title_hdr_enabled)
        .world
        .map_or(0, |(idx, _)| idx)
}

#[cfg(test)]
fn base_plane(planes: &[Plane]) -> usize {
    base_plane_for(planes, false)
}

/// Shows the planes' first resources in our window, the others laid over
/// the base plane ([`base_plane`], `crate::planes`).
///
/// shortcut: every plane whole over the whole window, whatever part and
/// placement its parameters give; the sources expected in the common
/// state.
extern "system" fn present(
    _: This,
    planes: u32,
    plane_parameters: *const Plane,
    _parameters: *const u8,
) -> HRESULT {
    larp_tracy::title_thread_name("title: presents");
    let _zones = crate::submitzones::enter(crate::submitzones::Place::Present);
    let _timed = crate::framewaits::call(crate::framewaits::Call::Present);
    #[cfg(feature = "diagnostics")]
    crate::copystat::present_begins();
    #[cfg(feature = "diagnostics")]
    crate::passrec::present_begins();
    // The present is sent ahead too: what waits for a value a flight will
    // write runs behind that flight, and nothing is settled here; what a
    // queue holds runs in its own order before anything is forced. Both the
    // normal pass and the forced pass execute under one `RELEASING` guard.
    //
    // shortcut: what a queue still holds at a present runs now, whatever
    // its fence or memory value: a wait is not kept across frames.
    //
    // On the console the queue that stands at a wait stays there, and the
    // present, posted behind it on the same queue, waits with it. The one
    // wait the title leaves to time is its CPU gate:
    // the frame's
    // graphics lists wait on the GPU for the gate word, which a write-back
    // job stores, and nothing on the title's CPU waits for that job before
    // the present of the same frame is posted. So only time orders the
    // gate's store before the present; on the console the present simply
    // runs once the queue has passed the gate. Serving that faithfully
    // means a present held in the queue behind the wait and made by another
    // thread once the queue reaches it. The layer instead runs, at the
    // present, everything a queue still holds, the wait passed unmet. A
    // run's log shows when it happens: "a wait for a memory value was not
    // met at a present" (each wait passed so, the first 16) and "a queue
    // still held a submission at a present" (once).
    release_held_at_present(crate::host::late());
    let frame = FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
    if cfg!(feature = "diagnostics") && frame.is_power_of_two() {
        let (draws, dispatches) = crate::list::take_counts();
        let (drawn, dispatched) = {
            static DRAWN: AtomicU64 = AtomicU64::new(0);
            static DISPATCHED: AtomicU64 = AtomicU64::new(0);
            let since = |last: &AtomicU64, now: u64| now - last.swap(now, Ordering::Relaxed);
            (
                since(&DRAWN, crate::draw::drawn()),
                since(&DISPATCHED, crate::draw::dispatched()),
            )
        };
        tracing::debug!(
            frame,
            draws,
            drawn,
            dispatches,
            dispatched,
            "present: draws and dispatches since the last line, and those run on the host"
        );
        if frame >= 256 {
            let (hits, misses) = crate::shader_cache::counts();
            tracing::debug!(hits, misses, "shaders: from the cache and translated so far");
        }
    }
    crate::capture::frame_drew(frame, crate::draw::drawn());
    #[cfg(feature = "diagnostics")]
    if crate::capture::listed(frame) {
        crate::capture::dump_targets(frame);
    }
    let all: &[Plane] = if planes > 0 && !plane_parameters.is_null() {
        // SAFETY: the title passes `planes` plane descriptions.
        unsafe { std::slice::from_raw_parts(plane_parameters, planes as usize) }
    } else {
        &[]
    };
    let base = base_plane_for(all, crate::hdr::hdr_active());
    if base != 0 {
        static ONCE: AtomicBool = AtomicBool::new(false);
        if !ONCE.swap(true, Ordering::Relaxed) {
            tracing::info!(
                base,
                planes,
                "present: the plane in the HDR10 colour space is the base, the others are laid over it (said once)"
            );
        }
    }
    if let Some(plane) = all.get(base)
        && plane.count > 0
        && !plane.resources.is_null()
        // SAFETY: the plane lists `count` resources.
        && let resource = unsafe { *plane.resources }
        && let Some((texture, _)) = crate::resource::host_side(resource)
        && let Some(host) = crate::host::host()
    {
        #[cfg(feature = "diagnostics")]
        if crate::capture::listed(frame) {
            tracing::debug!(frame, resource = ?resource, layouts = ?texture.layouts(), "present: a captured frame's picture");
        }
        // The planes other than the base, in their order, each by its first
        // resource.
        let over: Vec<_> = all
            .iter()
            .enumerate()
            .filter(|&(i, plane)| i != base && plane.count > 0 && !plane.resources.is_null())
            // SAFETY: each plane lists `count` resources.
            .filter_map(|(_, plane)| crate::resource::host_copy(unsafe { *plane.resources }))
            .collect();
        let reflex = crate::reflex::present_begin();
        let shown = host.present(&texture, &over, frame);
        crate::reflex::present_end(reflex);
        #[cfg(feature = "diagnostics")]
        blinks(frame, resource, shown);
        #[cfg(not(feature = "diagnostics"))]
        let _ = shown;
    }
    // Diagnostics: the pass recorder's frame, triggers and saves.
    #[cfg(feature = "diagnostics")]
    crate::passrec::presented(frame);
    if let Some(hook) = ON_PRESENT.get() {
        hook();
    }
    // The profiler's frame: from present to present.
    larp_tracy::frame_mark();
    S_OK
}
/// Diagnostics: logs a presented frame that is black after one that was
/// not, with what was presented and how many draws ran since.
#[cfg(feature = "diagnostics")]
fn blinks(frame: u64, resource: This, shown: Option<bool>) {
    static LAST: std::sync::Mutex<(bool, u64, u64)> = std::sync::Mutex::new((false, 0, 0));
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    let drawn = crate::draw::drawn();
    let black = shown.unwrap_or(false);
    let draws = crate::draw::take_frame();
    if black && !last.0 {
        last.2 += 1;
        tracing::debug!(
            frame,
            resource = ?resource,
            draws = drawn - last.1,
            copied = shown.is_some(),
            black_frames = last.2,
            levels = ?crate::capture::recent_levels(),
            "present: a black frame after a frame that was not"
        );
        for d in draws {
            tracing::trace!("present: black frame {frame}, draw: {d}");
        }
        AFTER.store(frame + 6, Ordering::Relaxed);
    }
    // Six frames on: the levels around it (a fade or a single drop).
    static AFTER: AtomicU64 = AtomicU64::new(0);
    if AFTER.load(Ordering::Relaxed) == frame {
        tracing::debug!(frame, levels = ?crate::capture::recent_levels(), "present: levels six frames after the black frame");
    }
    *last = (black, drawn, last.2);
}

/// Suspend (0xb8 in newer queues): the title calls it on its way to being
/// suspended (window closed, `larp_hle::modules::lifecycle`), at
/// title+0x24900a5. It got `E_NOTIMPL` from the missing slot, logged as a
/// warning on every exit. The submissions sent to the card are settled so
/// the queue is idle, as a suspended one is; arguments are not read.
extern "system" fn suspend(_: This) -> HRESULT {
    crate::host::settle_for_suspend();
    S_OK
}

/// Resume (0xc0 in newer queues): nothing was stopped by [`suspend`], so
/// the queue takes work again at once.
extern "system" fn resume(_: This) -> HRESULT {
    S_OK
}

extern "system" fn desc(this: This, out: *mut QueueDesc) {
    if !out.is_null() {
        // SAFETY: checked non-null; the title passes room for a description.
        unsafe { out.write(queue(this).desc) };
    }
}

/// The queue methods by their slot in older titles' queues (the 2020-era
/// layout): IUnknown 3, object 4, device child 1, queue 26 (12 as on PC,
/// then console ones).
const METHODS: [(usize, *const ()); 16] = [
    (0, query as *const ()),
    (2, release as *const ()),
    (7, object::parent_device as *const ()), // 0x38
    (10, execute as *const ()),              // 0x50
    (11, set_marker as *const ()),           // 0x58 set marker
    (12, begin_event as *const ()),          // 0x60 begin event
    (13, end_event as *const ()),            // 0x68 end event
    (14, signal as *const ()),               // 0x70
    (15, wait as *const ()),                 // 0x78
    (16, timestamp_frequency as *const ()),  // 0x80
    (21, suspend as *const ()),              // 0xa8 (newer 0xb8)
    (22, resume as *const ()),               // 0xb0 (newer 0xc0)
    (26, desc as *const ()),                 // 0xd0
    // 29 (0xe8) `CopyPageMappingsBatchX`: the title's streaming pager calls
    // it, and it does not run (`crate::pager`); a call is said by the
    // slot's report.
    (30, present as *const ()),              // 0xf0
    (33, execute_x as *const ()),            // 0x108
    (32, signal2_x as *const ()),            // 0x100
];

/// Newer titles' queues (`ID3D12CommandQueue`) have two more methods after
/// `SetMarker` (11 / 0x58), `BeginEvent` (12 / 0x60), and `EndEvent`
/// (13 / 0x68) and before `Signal`: slot 14 (0x70) = `InsertGpuMarker` and
/// slot 15 (0x78) = `InsertTimingMarker`, so every slot from 0x70 (`>= 14`)
/// on is two later (the methods before it kept in place). Inferred from the
/// title's calls: `Signal` 0x80 `(fence, value)`, timestamp frequency 0x90
/// (title+0x24841a6), suspend and resume 0xb8/0xc0, `PresentX` 0x100, the
/// frame-token submission 0x118 `(count, lists, token, flags)`
/// (title+0x24821dd).
const fn newer_slot(slot: usize) -> usize {
    if slot >= 14 { slot + 2 } else { slot }
}

/// Methods only present in newer title command queue vtables (`0x70`/`0x78`).
const NEWER_METHODS: [(usize, *const ()); 2] = [
    (14, insert_gpu_marker as *const ()),
    (15, insert_timing_marker as *const ()),
];

/// The table has the newer queues' length, 38 methods (to 0x128): a call of
/// one we do not have is answered and said, not a jump past the table.
const fn queue_table(newer: bool) -> [*const (); 38] {
    let mut f = object::d3d12_object(object::missing_table::<QUEUE, 38>());
    let mut i = 0;
    while i < METHODS.len() {
        let (slot, method) = METHODS[i];
        f[if newer { newer_slot(slot) } else { slot }] = method;
        i += 1;
    }
    let mut i = 0;
    while newer && i < NEWER_METHODS.len() {
        f[NEWER_METHODS[i].0] = NEWER_METHODS[i].1;
        i += 1;
    }
    f
}

static FUNCTIONS: Table<38> = Table(queue_table(false));
static NEWER_FUNCTIONS: Table<38> = Table(queue_table(true));

#[cfg(test)]
mod tests {
    use super::*;

    const SRGB: u32 = 0; // DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709

    fn plane(colour_space: u32, resource: &This) -> Plane {
        Plane {
            token: 0,
            count: 1,
            resources: resource,
            _source: std::ptr::null(),
            _placement: std::ptr::null(),
            colour_space,
            _rest: [0; 7],
        }
    }

    #[test]
    fn the_first_plane_is_the_base_in_sdr() {
        let resource: This = std::ptr::null();
        // The scene, then the interface: both sRGB.
        assert_eq!(
            base_plane(&[plane(SRGB, &resource), plane(SRGB, &resource)]),
            0
        );
        assert_eq!(base_plane(&[plane(SRGB, &resource)]), 0);
    }

    #[test]
    fn the_hdr10_scene_is_the_base_when_the_interface_comes_first() {
        let resource: This = std::ptr::null();
        let planes = [plane(SRGB, &resource), plane(HDR10_COLOUR_SPACE, &resource)];
        assert_eq!(base_plane(&planes), 1);
    }

    #[test]
    fn an_hdr10_scene_given_first_stays_the_base() {
        let resource: This = std::ptr::null();
        let planes = [plane(HDR10_COLOUR_SPACE, &resource), plane(SRGB, &resource)];
        assert_eq!(base_plane(&planes), 0);
        assert_eq!(base_plane(&[plane(HDR10_COLOUR_SPACE, &resource)]), 0);
    }

    #[test]
    fn an_hdr10_plane_without_a_resource_is_not_the_base() {
        let resource: This = std::ptr::null();
        let mut empty = plane(HDR10_COLOUR_SPACE, &resource);
        empty.count = 0;
        assert_eq!(base_plane(&[plane(SRGB, &resource), empty]), 0);
        let mut unlisted = plane(HDR10_COLOUR_SPACE, &resource);
        unlisted.resources = std::ptr::null();
        assert_eq!(base_plane(&[plane(SRGB, &resource), unlisted]), 0);
    }

    #[test]
    fn no_plane_gives_the_first() {
        assert_eq!(base_plane(&[]), 0);
    }

    /// Suspend and resume answer where the title calls them in newer
    /// queues (0xb8, 0xc0), and are a success.
    #[test]
    fn suspend_and_resume_are_in_the_newer_table() {
        let newer = queue_table(true);
        assert_eq!(newer[0xb8 / 8], suspend as *const ());
        assert_eq!(newer[0xc0 / 8], resume as *const ());
        assert_eq!(resume(std::ptr::null_mut()), S_OK);
    }

    #[test]
    fn old_and_newer_queue_marker_slots_match_title_layout() {
        let older = queue_table(false);
        assert_eq!(older[11], set_marker as *const ());
        assert_eq!(older[12], begin_event as *const ());
        assert_eq!(older[13], end_event as *const ());
        assert_eq!(older[14], signal as *const ());
        assert_eq!(older[15], wait as *const ());

        let newer = queue_table(true);
        assert_eq!(newer[11], set_marker as *const ());
        assert_eq!(newer[12], begin_event as *const ());
        assert_eq!(newer[13], end_event as *const ());
        assert_eq!(newer[14], insert_gpu_marker as *const ());
        assert_eq!(newer[15], insert_timing_marker as *const ());
        assert_eq!(newer[16], signal as *const ());
        assert_eq!(newer[17], wait as *const ());
    }

    #[test]
    fn two_same_kind_queues_interleave_pix_begin_end_and_drop_safely() {
        let desc = QueueDesc {
            kind: 0,
            priority: 0,
            flags: 0,
            nodes: 0,
        };
        let mut q1 = Queue {
            object: Object::new(&FUNCTIONS),
            kind: desc.kind,
            desc,
            held: Default::default(),
            pix_owner: next_pix_owner(),
            pix_active: AtomicBool::new(false),
            held_pin: AtomicBool::new(false),
        };
        let mut q2 = Queue {
            object: Object::new(&FUNCTIONS),
            kind: desc.kind,
            desc,
            held: Default::default(),
            pix_owner: next_pix_owner(),
            pix_active: AtomicBool::new(false),
            held_pin: AtomicBool::new(false),
        };
        assert_eq!(q1.kind, 0);
        assert_eq!(q2.kind, 0);
        assert_eq!(
            crate::queues::for_kind(q1.kind),
            crate::queues::for_kind(q2.kind)
        );
        assert_ne!(q1.pix_owner, q2.pix_owner);

        let mut stack = crate::pix::QueueEventStack::default();
        let emitted: std::cell::RefCell<Vec<&'static str>> = std::cell::RefCell::new(Vec::new());
        let on_begin = |n: &str| {
            emitted.borrow_mut().push(match n {
                "Frame" => "B:Frame",
                "Compute" => "B:Compute",
                "Shadows" => "B:Shadows",
                _ => unreachable!(),
            });
        };
        let on_end = || emitted.borrow_mut().push("E");

        q1.record_pix_begin(|owner| stack.begin(owner, "Frame", on_begin));
        q2.record_pix_begin(|owner| stack.begin(owner, "Compute", on_begin));
        q1.record_pix_begin(|owner| stack.begin(owner, "Shadows", on_begin));
        assert!(q1.pix_active.load(Ordering::Acquire));
        assert!(q2.pix_active.load(Ordering::Acquire));

        q2.record_pix_end(|owner| {
            assert!(stack.end(owner, on_begin, on_end));
        });
        assert_eq!(
            *emitted.borrow(),
            vec!["B:Frame", "B:Compute", "B:Shadows", "E", "E", "B:Shadows"]
        );
        assert_eq!(stack.depth(), 2);

        q2.record_pix_begin(|owner| stack.begin(owner, "Compute", on_begin));
        assert_eq!(stack.depth(), 3);
        let mut closed_q1 = 0;
        q1.drop_pix_owner(|owner, _| {
            closed_q1 = stack.drop_owner(owner, on_begin, on_end);
        });
        assert_eq!(closed_q1, 2);
        assert_eq!(stack.depth(), 1);

        let mut closed_q2 = 0;
        q2.drop_pix_owner(|owner, _| {
            closed_q2 = stack.drop_owner(
                owner,
                |_| unreachable!("no remaining scopes after q2 drops"),
                on_end,
            );
        });
        assert_eq!(closed_q2, 1);
        assert_eq!(stack.depth(), 0);

        let log = emitted.borrow();
        let begins = log.iter().filter(|op| op.starts_with("B:")).count();
        let ends = log.iter().filter(|op| **op == "E").count();
        assert_eq!(begins, ends);
    }

    #[test]
    fn same_kind_queues_track_overflow_begin_end_and_drop_without_corrupting_peer_scopes() {
        let desc = QueueDesc {
            kind: 0,
            priority: 0,
            flags: 0,
            nodes: 0,
        };
        let mut q1 = Queue {
            object: Object::new(&FUNCTIONS),
            kind: desc.kind,
            desc,
            held: Default::default(),
            pix_owner: next_pix_owner(),
            pix_active: AtomicBool::new(false),
            held_pin: AtomicBool::new(false),
        };
        let mut q2 = Queue {
            object: Object::new(&FUNCTIONS),
            kind: desc.kind,
            desc,
            held: Default::default(),
            pix_owner: next_pix_owner(),
            pix_active: AtomicBool::new(false),
            held_pin: AtomicBool::new(false),
        };
        assert_eq!(q1.kind, 0);
        assert_eq!(q2.kind, 0);
        assert_eq!(
            crate::queues::for_kind(q1.kind),
            crate::queues::for_kind(q2.kind)
        );
        assert_ne!(q1.pix_owner, q2.pix_owner);

        let mut stack = crate::pix::QueueEventStack::default();
        let host_begins = std::cell::Cell::new(0usize);
        let host_ends = std::cell::Cell::new(0usize);
        let on_begin = |_: &str| host_begins.set(host_begins.get() + 1);
        let on_end = || host_ends.set(host_ends.get() + 1);

        // q1 fills the shared host queue stack to MAX_QUEUE_EVENT_DEPTH (1024).
        for i in 0..crate::pix::MAX_QUEUE_EVENT_DEPTH {
            let name = format!("q1-{i}");
            q1.record_pix_begin(|owner| {
                let out = stack.begin(owner, &name, on_begin);
                assert_eq!(out, crate::pix::BeginOutcome::Pushed);
                out
            });
        }
        assert!(q1.pix_active.load(Ordering::Acquire));
        assert!(!q2.pix_active.load(Ordering::Acquire));
        assert_eq!(stack.depth(), crate::pix::MAX_QUEUE_EVENT_DEPTH);
        assert_eq!(stack.top(), Some((q1.pix_owner, "q1-1023")));
        assert_eq!(host_begins.get(), crate::pix::MAX_QUEUE_EVENT_DEPTH);
        assert_eq!(host_ends.get(), 0);

        // Single-owner overflow through q1's queue forwarding path: 1025th begin
        // is absorbed and its matching end leaves all 1024 q1 scopes intact.
        q1.record_pix_begin(|owner| {
            let out = stack.begin(owner, "q1-overflow", on_begin);
            assert_eq!(out, crate::pix::BeginOutcome::Overflowed);
            out
        });
        assert_eq!(stack.overflow_count(q1.pix_owner), 1);
        assert_eq!(host_begins.get(), crate::pix::MAX_QUEUE_EVENT_DEPTH);
        q1.record_pix_end(|owner| {
            assert!(stack.end(owner, on_begin, on_end));
        });
        assert_eq!(stack.overflow_count(q1.pix_owner), 0);
        assert_eq!(stack.depth(), crate::pix::MAX_QUEUE_EVENT_DEPTH);
        assert_eq!(stack.top(), Some((q1.pix_owner, "q1-1023")));
        assert_eq!(host_ends.get(), 0);

        // Cross-owner overflow: q2 (with 0 tracked scopes!) calls BeginEvent while
        // q1 holds all 1024 slots. q2 becomes pix_active so its EndEvent / Drop
        // consumes q2's overflow without touching q1 or emitting host EndEvent.
        q2.record_pix_begin(|owner| {
            let out = stack.begin(owner, "q2-overflow-1", on_begin);
            assert_eq!(out, crate::pix::BeginOutcome::Overflowed);
            out
        });
        assert!(q2.pix_active.load(Ordering::Acquire));
        assert_eq!(stack.overflow_count(q2.pix_owner), 1);
        assert_eq!(host_begins.get(), crate::pix::MAX_QUEUE_EVENT_DEPTH);

        q2.record_pix_end(|owner| {
            assert!(stack.end(owner, on_begin, on_end));
        });
        assert_eq!(stack.overflow_count(q2.pix_owner), 0);
        assert_eq!(stack.overflow_owners(), 0);
        assert_eq!(stack.depth(), crate::pix::MAX_QUEUE_EVENT_DEPTH);
        assert_eq!(stack.top(), Some((q1.pix_owner, "q1-1023")));
        assert_eq!(host_ends.get(), 0);

        // q2 overflows again and drops before calling EndEvent: drop_owner clears
        // q2's overflow count cleanly while leaving q1's 1024 scopes untouched.
        for _ in 0..2 {
            q2.record_pix_begin(|owner| {
                let out = stack.begin(owner, "q2-overflow-leaked", on_begin);
                assert_eq!(out, crate::pix::BeginOutcome::Overflowed);
                out
            });
        }
        assert_eq!(stack.overflow_count(q2.pix_owner), 2);
        let mut closed_q2 = usize::MAX;
        q2.drop_pix_owner(|owner, _| {
            closed_q2 = stack.drop_owner(owner, on_begin, on_end);
        });
        assert_eq!(closed_q2, 0);
        assert!(!q2.pix_active.load(Ordering::Acquire));
        assert_eq!(stack.overflow_count(q2.pix_owner), 0);
        assert_eq!(stack.overflow_owners(), 0);
        assert_eq!(stack.depth(), crate::pix::MAX_QUEUE_EVENT_DEPTH);
        assert_eq!(stack.top(), Some((q1.pix_owner, "q1-1023")));
        assert_eq!(host_ends.get(), 0);

        // Dropping q1 closes all 1024 tracked scopes and balances host begins/ends.
        let mut closed_q1 = 0;
        q1.drop_pix_owner(|owner, _| {
            closed_q1 = stack.drop_owner(owner, on_begin, on_end);
        });
        assert_eq!(closed_q1, crate::pix::MAX_QUEUE_EVENT_DEPTH);
        assert_eq!(stack.depth(), 0);
        assert_eq!(host_begins.get(), crate::pix::MAX_QUEUE_EVENT_DEPTH);
        assert_eq!(host_ends.get(), crate::pix::MAX_QUEUE_EVENT_DEPTH);
    }

    #[test]
    fn dropping_pix_active_queue_without_host_never_initializes_d3d12() {
        let empty: std::sync::OnceLock<Option<crate::host::Host>> = std::sync::OnceLock::new();
        let desc = QueueDesc {
            kind: 0,
            priority: 0,
            flags: 0,
            nodes: 0,
        };
        let mut q = Queue {
            object: Object::new(&FUNCTIONS),
            kind: desc.kind,
            desc,
            held: Default::default(),
            pix_owner: next_pix_owner(),
            pix_active: AtomicBool::new(true),
            held_pin: AtomicBool::new(false),
        };
        q.drop_pix_with_cell(&empty);
        assert!(empty.get().is_none());
        assert!(!q.pix_active.load(std::sync::atomic::Ordering::Relaxed));
        drop(q);
    }

    #[test]
    fn held_pix_drains_in_strict_order_behind_fence_waits_and_signals() {
        let _serial = QUEUE_GLOBAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        use crate::pix::{DecodedMarker, EventKind, MarkerColor};

        let make_fence = |initial: u64| -> This {
            let mut out: This = std::ptr::null();
            assert_eq!(
                crate::fence::create(
                    std::ptr::null(),
                    initial,
                    0,
                    &crate::fence::FENCE_IIDS[0],
                    &mut out,
                ),
                S_OK
            );
            out
        };
        let release_com = |obj: This| {
            let rel: extern "system" fn(This) -> u32 =
                unsafe { std::mem::transmute(*(*obj).table().add(2)) };
            rel(obj);
        };

        let desc = QueueDesc {
            kind: 0,
            priority: 0,
            flags: 0,
            nodes: 0,
        };
        let mut q: This = std::ptr::null();
        assert_eq!(
            create(std::ptr::null(), &raw const desc, &QUEUE_IIDS[0], &mut q),
            S_OK
        );
        let gate1 = make_fence(0);
        let gate2 = make_fence(0);
        let progress = make_fence(0);

        let mk = |kind: EventKind, name: &str| DecodedMarker {
            kind,
            name: name.to_owned(),
            color: MarkerColor::None,
            timestamp: 0,
        };

        // Queue stands at `gate1 == 1`; subsequent PIX ops and signals queue in `held`.
        assert_eq!(wait(q, gate1, 1), S_OK);
        apply_pix_marker_with(q, mk(EventKind::BeginEvent, "Frame"), true, |_, _| {
            panic!("must be held behind gate1");
        });
        assert_eq!(signal(q, progress, 10), S_OK);
        apply_pix_marker_with(q, mk(EventKind::SetMarker, "AfterTen"), true, |_, _| {
            panic!("must be held behind gate1");
        });
        assert_eq!(wait(q, gate2, 2), S_OK);
        apply_pix_marker_with(q, DecodedMarker::end_event(), true, |_, _| {
            panic!("must be held behind gate2");
        });
        assert_eq!(signal(q, progress, 20), S_OK);

        let mut drained: Vec<(PixOp, u64)> = Vec::new();
        let mut unpin = UnpinQueues::default();
        let mut evicted = crate::host::RecycledBindBuffers::default();
        {
            let _guard = releasing(Releaser::Fence);

            // While gate1 is still 0, nothing drains.
            drain_held_with(false, &mut evicted, &mut unpin, |_, op| {
                drained.push((op, crate::fence::value(progress)));
            });
            assert!(drained.is_empty());
            assert_eq!(crate::fence::value(progress), 0);

            // Satisfy gate1 -> drains BeginEvent("Frame") (progress==0), Signal(10),
            // SetMarker("AfterTen") (progress==10), then stops at gate2 == 2.
            crate::fence::set(gate1, 1);
            drain_held_with(false, &mut evicted, &mut unpin, |_, op| {
                drained.push((op, crate::fence::value(progress)));
            });
            assert_eq!(
                drained,
                vec![
                    (PixOp::BeginEvent("Frame".to_owned()), 0),
                    (PixOp::SetMarker("AfterTen".to_owned()), 10),
                ]
            );
            assert_eq!(crate::fence::value(progress), 10);

            // Satisfy gate2 -> drains EndEvent (progress==10), then Signal(20),
            // leaving the queue empty and off WAITING.
            crate::fence::set(gate2, 2);
            drain_held_with(false, &mut evicted, &mut unpin, |_, op| {
                drained.push((op, crate::fence::value(progress)));
            });
        }
        drop(evicted);
        unpin.flush();

        assert_eq!(
            drained,
            vec![
                (PixOp::BeginEvent("Frame".to_owned()), 0),
                (PixOp::SetMarker("AfterTen".to_owned()), 10),
                (PixOp::EndEvent, 10),
            ]
        );
        assert_eq!(crate::fence::value(progress), 20);
        assert!(!lock(&WAITING).contains(&(q as usize)));

        release_com(q);
        release_com(gate1);
        release_com(gate2);
        release_com(progress);
    }

    #[test]
    fn queued_wait_and_signal_retain_fence_until_drained_or_queue_released() {
        let _serial = QUEUE_GLOBAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let make_fence = |initial: u64| -> This {
            let mut out: This = std::ptr::null();
            assert_eq!(
                crate::fence::create(
                    std::ptr::null(),
                    initial,
                    0,
                    &crate::fence::FENCE_IIDS[0],
                    &mut out,
                ),
                S_OK
            );
            out
        };
        let make_queue = || -> This {
            let desc = QueueDesc {
                kind: 0,
                priority: 0,
                flags: 0,
                nodes: 0,
            };
            let mut q: This = std::ptr::null();
            assert_eq!(
                create(std::ptr::null(), &raw const desc, &QUEUE_IIDS[0], &mut q),
                S_OK
            );
            q
        };
        let release_com = |obj: This| -> u32 {
            let rel: extern "system" fn(This) -> u32 =
                unsafe { std::mem::transmute(*(*obj).table().add(2)) };
            rel(obj)
        };
        let refs = |obj: This| -> u32 {
            object::add_ref(obj);
            release_com(obj)
        };

        let (q, gate, signalled) = (make_queue(), make_fence(0), make_fence(0));
        assert_eq!(refs(gate), 1);
        assert_eq!(wait(q, gate, 1), S_OK);
        assert_eq!(refs(gate), 2, "held wait must retain its fence");
        assert_eq!(signal(q, signalled, 3), S_OK);
        assert_eq!(refs(signalled), 2, "held signal must retain its fence");

        // Title releases its own reference while the wait is still queued:
        // the fence stays alive until the wait is drained.
        assert_eq!(release_com(gate), 1);
        assert_eq!(crate::fence::value(gate), 0);

        crate::fence::set(gate, 1);
        let mut unpin = UnpinQueues::default();
        let mut evicted = crate::host::RecycledBindBuffers::default();
        {
            let _guard = releasing(Releaser::Fence);
            drain_held_with(false, &mut evicted, &mut unpin, |_, _| {});
        }
        drop(evicted);
        unpin.flush();
        assert_eq!(crate::fence::value(signalled), 3);
        assert_eq!(refs(signalled), 1, "drained signal must drop its fence reference");
        assert!(lock(&queue(q).held).is_empty());
        assert_eq!(release_com(signalled), 0);
        assert_eq!(release_com(q), 0);

        // Releasing a queue that still holds a pending wait drops its fence reference.
        let (q, gate) = (make_queue(), make_fence(0));
        assert_eq!(wait(q, gate, 1), S_OK);
        assert_eq!(refs(gate), 2);
        assert_eq!(release_com(q), 0);
        assert_eq!(refs(gate), 1, "releasing the queue must drop held fence references");
        assert_eq!(release_com(gate), 0);
    }

    #[test]
    fn signal_and_wait_reject_null_and_non_fence_objects_without_side_effects() {
        static NON_FENCE_TABLE: Table<1> = Table([std::ptr::null()]);

        let _serial = QUEUE_GLOBAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let make_fence = |initial: u64| -> This {
            let mut out: This = std::ptr::null();
            assert_eq!(
                crate::fence::create(
                    std::ptr::null(),
                    initial,
                    0,
                    &crate::fence::FENCE_IIDS[0],
                    &mut out,
                ),
                S_OK
            );
            out
        };
        let make_queue = || -> This {
            let desc = QueueDesc {
                kind: 0,
                priority: 0,
                flags: 0,
                nodes: 0,
            };
            let mut q: This = std::ptr::null();
            assert_eq!(
                create(std::ptr::null(), &raw const desc, &QUEUE_IIDS[0], &mut q),
                S_OK
            );
            q
        };
        let release_com = |obj: This| -> u32 {
            let rel: extern "system" fn(This) -> u32 =
                unsafe { std::mem::transmute(*(*obj).table().add(2)) };
            rel(obj)
        };
        let refs = |obj: This| -> u32 {
            object::add_ref(obj);
            object::release(obj)
        };

        let q = make_queue();
        let fake = Object::new(&NON_FENCE_TABLE);
        assert_eq!(object::add_ref(&fake), 1);
        let fake_ptr: This = &raw const fake;

        assert!(!crate::fence::is_fence(std::ptr::null()));
        assert!(!crate::fence::is_fence(fake_ptr));
        assert!(!crate::fence::is_fence(q));

        // Immediate path: reject null, mock non-fence Object, and a Queue passed as fence.
        for bad in [std::ptr::null(), fake_ptr, q] {
            assert_eq!(signal(q, bad, 7), E_INVALIDARG);
            assert_eq!(signal2_x(q, bad, 7, std::ptr::null(), std::ptr::null()), E_INVALIDARG);
            assert_eq!(wait(q, bad, 7), E_INVALIDARG);
        }
        assert_eq!(refs(fake_ptr), 1);
        assert_eq!(refs(q), 1);
        assert!(lock(&queue(q).held).is_empty());
        assert!(!lock(&WAITING).contains(&(q as usize)));

        // Immediate path: valid fence works with balanced refcount.
        let immediate = make_fence(0);
        assert!(crate::fence::is_fence(immediate));
        assert_eq!(signal(q, immediate, 2), S_OK);
        assert_eq!(crate::fence::value(immediate), 2);
        assert_eq!(refs(immediate), 1);
        assert_eq!(wait(q, immediate, 2), S_OK);
        assert_eq!(refs(immediate), 1);
        assert!(lock(&queue(q).held).is_empty());
        assert!(!lock(&WAITING).contains(&(q as usize)));

        // Held path: reject bad pointers without disturbing held queue state or refcounts.
        let gate = make_fence(0);
        let out_fence = make_fence(0);
        assert_eq!(wait(q, gate, 1), S_OK);
        let waiting_before = lock(&WAITING).len();
        assert_eq!(lock(&queue(q).held).len(), 1);
        assert_eq!(refs(gate), 2);

        for bad in [std::ptr::null(), fake_ptr, q] {
            assert_eq!(signal(q, bad, 9), E_INVALIDARG);
            assert_eq!(signal2_x(q, bad, 9, std::ptr::null(), std::ptr::null()), E_INVALIDARG);
            assert_eq!(wait(q, bad, 9), E_INVALIDARG);
        }
        assert_eq!(refs(fake_ptr), 1);
        assert_eq!(refs(q), 1);
        assert_eq!(refs(gate), 2);
        assert_eq!(refs(out_fence), 1);
        assert_eq!(lock(&queue(q).held).len(), 1);
        assert_eq!(lock(&WAITING).len(), waiting_before);

        // Held path: valid fence operations preserve ordering and refcount balance.
        assert_eq!(signal(q, out_fence, 5), S_OK);
        assert_eq!(wait(q, out_fence, 5), S_OK);
        assert_eq!(signal(q, out_fence, 8), S_OK);
        assert_eq!(lock(&queue(q).held).len(), 4);
        assert_eq!(refs(out_fence), 4);
        assert_eq!(crate::fence::value(out_fence), 0);

        crate::fence::set(gate, 1);
        let mut unpin = UnpinQueues::default();
        let mut evicted = crate::host::RecycledBindBuffers::default();
        {
            let _guard = releasing(Releaser::Fence);
            drain_held_with(false, &mut evicted, &mut unpin, |_, _| {});
        }
        drop(evicted);
        unpin.flush();

        assert_eq!(crate::fence::value(out_fence), 8);
        assert_eq!(refs(gate), 1);
        assert_eq!(refs(out_fence), 1);
        assert!(lock(&queue(q).held).is_empty());
        assert!(!lock(&WAITING).contains(&(q as usize)));

        assert_eq!(release_com(immediate), 0);
        assert_eq!(release_com(gate), 0);
        assert_eq!(release_com(out_fence), 0);
        assert_eq!(release_com(q), 0);
        assert_eq!(object::release(fake_ptr), 0);
    }

    /// Suspend returns only once what was sent to the card has landed: with
    /// a flight being landed, it waits for the landing to end.
    #[test]
    fn held_run_coalescing_stops_on_unmet_or_other_queue_increase() {
        use super::can_coalesce_after;
        // Same-queue bump allowed; other_q unchanged.
        assert_eq!(can_coalesce_after([10, 5], &[[12, 4]], [15, 5], 1), Some([15, 5]));
        // Reject when a met wait or next Run raises other_q wait.
        assert_eq!(can_coalesce_after([10, 5], &[[12, 6]], [15, 5], 1), None);
        assert_eq!(can_coalesce_after([10, 5], &[[10, 5]], [10, 6], 1), None);
        // Symmetric when other_q is queue 0.
        assert_eq!(can_coalesce_after([5, 10], &[[5, 14]], [4, 20], 0), Some([5, 20]));
        assert_eq!(can_coalesce_after([5, 10], &[[6, 10]], [5, 10], 0), None);
    }

    #[test]
    fn can_skip_between_runs_gates_wait_to_forced_and_rejects_signal_and_pix() {
        use super::{Held, PixOp, can_skip_between_runs};

        let mut fence: This = std::ptr::null();
        assert_eq!(
            crate::fence::create(
                std::ptr::null(),
                0,
                0,
                &crate::fence::FENCE_IIDS[0],
                &mut fence,
            ),
            S_OK
        );
        let wait_item: Held<u64, u64> = Held::Wait(crate::fence::FenceRef::retain(fence), 1);
        let value_item: Held<u64, u64> = Held::Value(0x1000);
        let signal_item: Held<u64, u64> = Held::Signal(crate::fence::FenceRef::retain(fence), 2);
        let pix_item: Held<u64, u64> = Held::Pix(PixOp::EndEvent);
        let run_item: Held<u64, u64> = Held::Run(vec![1], vec![0], [0; 2]);

        assert!(can_skip_between_runs(false, &value_item));
        assert!(can_skip_between_runs(true, &value_item));
        assert!(!can_skip_between_runs(false, &wait_item));
        assert!(can_skip_between_runs(true, &wait_item));
        assert!(!can_skip_between_runs(false, &signal_item));
        assert!(!can_skip_between_runs(true, &signal_item));
        assert!(!can_skip_between_runs(false, &pix_item));
        assert!(!can_skip_between_runs(true, &pix_item));
        assert!(!can_skip_between_runs(false, &run_item));
        assert!(!can_skip_between_runs(true, &run_item));

        drop(wait_item);
        drop(signal_item);
        let rel: extern "system" fn(This) -> u32 =
            unsafe { std::mem::transmute(*(*fence).table().add(2)) };
        assert_eq!(rel(fence), 0);
    }

    #[test]
    fn forced_present_drain_coalesces_safe_gaps_and_stops_on_barriers_or_writes() {
        use super::{Held, PixOp, coalesce_held_runs};

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        struct FakeWait {
            id: u32,
            met: Option<[u64; 2]>,
            written_by: Option<u32>,
        }

        let make_fence = || -> This {
            let mut f: This = std::ptr::null();
            assert_eq!(
                crate::fence::create(
                    std::ptr::null(),
                    0,
                    0,
                    &crate::fence::FENCE_IIDS[0],
                    &mut f,
                ),
                S_OK
            );
            f
        };
        let release_com = |obj: This| -> u32 {
            let rel: extern "system" fn(This) -> u32 =
                unsafe { std::mem::transmute(*(*obj).table().add(2)) };
            rel(obj)
        };

        // 1. [Run1, Value(met), Run2] merges in forced drain without unmet warnings.
        let mut lists = vec![10u32];
        let mut order = vec![0usize];
        let mut after = [10u64, 5];
        let mut held = vec![
            Held::Value(FakeWait { id: 1, met: Some([12, 5]), written_by: None }),
            Held::Run(vec![20u32], vec![0], [15, 4]),
        ];
        let mut warned = Vec::new();
        let merged = coalesce_held_runs(
            true,
            usize::MAX,
            &mut held,
            &mut lists,
            &mut order,
            &mut after,
            1,
            |w| w.met,
            |ls, w| w.written_by.is_some_and(|id| ls.contains(&id)),
            |w| warned.push(w.id),
        );
        assert_eq!(merged, 1);
        assert_eq!(lists, vec![10, 20]);
        assert_eq!(order, vec![0, 1]);
        assert_eq!(after, [15, 5]);
        assert!(held.is_empty());
        assert!(warned.is_empty());

        // 2. [Run1, Wait, Run2] skips Wait only when forced (and releases FenceRef).
        let fence = make_fence();
        let mut lists = vec![1u32];
        let mut order = vec![0usize];
        let mut after = [2u64, 3];
        let mut held: Vec<Held<FakeWait, u32>> = vec![
            Held::Wait(crate::fence::FenceRef::retain(fence), 9),
            Held::Run(vec![2u32, 3u32], vec![1, 0], [4, 3]),
        ];
        let merged_non_forced = coalesce_held_runs(
            false,
            usize::MAX,
            &mut held,
            &mut lists,
            &mut order,
            &mut after,
            1,
            |w| w.met,
            |_, _| false,
            |_| {},
        );
        assert_eq!(merged_non_forced, 0);
        assert_eq!(held.len(), 2);
        let merged_forced = coalesce_held_runs(
            true,
            usize::MAX,
            &mut held,
            &mut lists,
            &mut order,
            &mut after,
            1,
            |w| w.met,
            |_, _| false,
            |_| {},
        );
        assert_eq!(merged_forced, 1);
        assert_eq!(lists, vec![1, 2, 3]);
        assert_eq!(order, vec![0, 2, 1]);
        assert_eq!(after, [4, 3]);
        assert!(held.is_empty());
        assert_eq!(release_com(fence), 0);

        // 3. [Run1, Value(unmet_disjoint), Run2] merges in forced drain and warns once,
        //    then stops before Value(unmet_written_by_Run2) + Run3 without warning on id=4.
        let mut lists = vec![100u32];
        let mut order = vec![0usize];
        let mut after = [1u64, 1];
        let mut held = vec![
            Held::Value(FakeWait { id: 3, met: None, written_by: None }),
            Held::Run(vec![200u32], vec![0], [2, 1]),
            Held::Value(FakeWait { id: 4, met: None, written_by: Some(200) }),
            Held::Run(vec![300u32], vec![0], [3, 1]),
        ];
        let mut warned = Vec::new();
        let merged = coalesce_held_runs(
            true,
            usize::MAX,
            &mut held,
            &mut lists,
            &mut order,
            &mut after,
            1,
            |w| w.met,
            |ls, w| w.written_by.is_some_and(|id| ls.contains(&id)),
            |w| warned.push(w.id),
        );
        assert_eq!(merged, 1);
        assert_eq!(lists, vec![100, 200]);
        assert_eq!(order, vec![0, 1]);
        assert_eq!(warned, vec![3]);
        assert_eq!(held.len(), 2, "must stop before unmet wait written by coalesced Run2");

        // 4. Stops on other_q wait increase, Held::Signal, and Held::Pix without draining or warning.
        let mut lists = vec![1u32];
        let mut order = vec![0usize];
        let mut after = [10u64, 5];
        let mut held = vec![
            Held::Value(FakeWait { id: 5, met: None, written_by: None }),
            Held::Run(vec![2u32], vec![0], [10, 6]),
        ];
        let mut warned = Vec::new();
        assert_eq!(
            coalesce_held_runs(
                true,
                usize::MAX,
                &mut held,
                &mut lists,
                &mut order,
                &mut after,
                1,
                |w| w.met,
                |_, _| false,
                |w| warned.push(w.id),
            ),
            0
        );
        assert!(warned.is_empty());
        assert_eq!(held.len(), 2);

        let sig_fence = make_fence();
        let mut held = vec![
            Held::Value(FakeWait { id: 6, met: None, written_by: None }),
            Held::Signal(crate::fence::FenceRef::retain(sig_fence), 1),
            Held::Run(vec![2u32], vec![0], [10, 5]),
        ];
        assert_eq!(
            coalesce_held_runs(
                true,
                usize::MAX,
                &mut held,
                &mut lists,
                &mut order,
                &mut after,
                1,
                |w| w.met,
                |_, _| false,
                |w| warned.push(w.id),
            ),
            0
        );
        assert!(warned.is_empty());
        assert_eq!(held.len(), 3);
        drop(held);
        assert_eq!(release_com(sig_fence), 0);

        let mut held = vec![
            Held::Value(FakeWait { id: 7, met: None, written_by: None }),
            Held::Pix(PixOp::SetMarker("Split".to_owned())),
            Held::Run(vec![2u32], vec![0], [10, 5]),
        ];
        assert_eq!(
            coalesce_held_runs(
                true,
                usize::MAX,
                &mut held,
                &mut lists,
                &mut order,
                &mut after,
                1,
                |w| w.met,
                |_, _| false,
                |w| warned.push(w.id),
            ),
            0
        );
        assert!(warned.is_empty());
        assert_eq!(held.len(), 3);

        // 5. M6: Respects `max_lists` flight cap — merges up to the exact boundary,
        //    leaves the next gap and run intact in order, and emits zero premature warnings.
        let mut lists = vec![10u32, 11];
        let mut order = vec![0usize, 1];
        let mut after = [1u64, 1];
        let mut held = vec![
            Held::Value(FakeWait { id: 8, met: None, written_by: None }),
            Held::Run(vec![20u32, 21], vec![1, 0], [2, 1]),
            Held::Value(FakeWait { id: 9, met: None, written_by: None }),
            Held::Run(vec![30u32, 31], vec![0, 1], [3, 1]),
        ];
        let mut warned = Vec::new();
        let merged = coalesce_held_runs(
            true,
            4,
            &mut held,
            &mut lists,
            &mut order,
            &mut after,
            1,
            |w| w.met,
            |_, _| false,
            |w| warned.push(w.id),
        );
        assert_eq!(merged, 1);
        assert_eq!(lists, vec![10, 11, 20, 21]);
        assert_eq!(order, vec![0, 1, 3, 2]);
        assert_eq!(after, [2, 1]);
        assert_eq!(warned, vec![8], "only the merged gap's unmet wait may warn");
        assert_eq!(held.len(), 2, "next gap and run must remain intact when cap would be exceeded");
        assert!(matches!(held[0], Held::Value(FakeWait { id: 9, .. })));
        assert!(matches!(&held[1], Held::Run(ls, ord, a) if ls == &[30, 31] && ord == &[0, 1] && a == &[3, 1]));
    }

    #[test]
    fn queue_snapshot_keeps_up_to_five_inline_and_spills_overflow() {
        let empty = QueueSnapshot::from_slice(&[]);
        assert!(matches!(empty, QueueSnapshot::Inline(_, 0)));
        assert_eq!(empty.as_slice(), &[]);

        let five = QueueSnapshot::from_slice(&[1, 2, 3, 4, 5]);
        assert!(matches!(five, QueueSnapshot::Inline(_, 5)));
        assert_eq!(five.as_slice(), &[1, 2, 3, 4, 5]);

        let six = QueueSnapshot::from_slice(&[1, 2, 3, 4, 5, 6]);
        assert!(matches!(six, QueueSnapshot::Spill(_)));
        assert_eq!(six.as_slice(), &[1, 2, 3, 4, 5, 6]);
    }

    static QUEUE_GLOBAL_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn test_make_fence(initial: u64) -> This {
        let mut out: This = std::ptr::null();
        assert_eq!(
            crate::fence::create(
                std::ptr::null(),
                initial,
                0,
                &crate::fence::FENCE_IIDS[0],
                &mut out,
            ),
            S_OK
        );
        out
    }

    fn test_make_queue(kind: u32) -> This {
        let desc = QueueDesc {
            kind,
            priority: 0,
            flags: 0,
            nodes: 0,
        };
        let mut q: This = std::ptr::null();
        assert_eq!(
            create(std::ptr::null(), &raw const desc, &QUEUE_IIDS[0], &mut q),
            S_OK
        );
        q
    }

    fn test_release_com(obj: This) -> u32 {
        let rel: extern "system" fn(This) -> u32 =
            unsafe { std::mem::transmute(*(*obj).table().add(2)) };
        rel(obj)
    }

    fn test_enqueue_held(q: This, items: Vec<Held>) {
        let q_ref = queue(q);
        {
            let mut held = lock(&q_ref.held);
            held.extend(items);
            ensure_held_pin(q, q_ref, &held);
        }
        let mut waiting = lock(&WAITING);
        if !waiting.contains(&(q as usize)) {
            waiting.push(q as usize);
        }
    }

    #[test]
    fn full_wait_releases_all_locks_and_restarts_without_recheck() {
        use std::sync::{Arc, Condvar, Mutex};
        use std::time::Duration;

        let _serial = QUEUE_GLOBAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        RECHECK.store(false, Ordering::SeqCst);

        let q1 = test_make_queue(0);
        let q2 = test_make_queue(2);
        let f1 = test_make_fence(0);
        let f2 = test_make_fence(0);

        test_enqueue_held(
            q1,
            vec![
                Held::Run(Vec::new(), vec![101], [3, 1]),
                Held::Signal(crate::fence::FenceRef::retain(f1), 11),
                Held::Pix(PixOp::SetMarker("MidQ1".to_owned())),
                Held::Run(Vec::new(), vec![102], [4, 1]),
            ],
        );
        test_enqueue_held(
            q2,
            vec![
                Held::Run(Vec::new(), vec![201], [1, 5]),
                Held::Signal(crate::fence::FenceRef::retain(f2), 22),
            ],
        );

        let submitted = Arc::new(Mutex::new([0u64; 2]));
        let line_state = Arc::new((Mutex::new((0usize, 0usize)), Condvar::new()));
        let events = Arc::new(Mutex::new(Vec::<String>::new()));

        struct MockOps {
            q1: This,
            q2: This,
            submitted: Arc<Mutex<[u64; 2]>>,
            line_state: Arc<(Mutex<(usize, usize)>, Condvar)>,
            events: Arc<Mutex<Vec<String>>>,
            waits: usize,
        }

        impl DrainOps for MockOps {
            fn run_held(
                &mut self,
                _q: &Queue,
                _all: bool,
                _held: &mut Vec<Held>,
                _lists: Vec<crate::list::Detached>,
                order: Vec<usize>,
                after: [u64; 2],
                _evicted: &mut crate::host::RecycledBindBuffers,
            ) -> Option<usize> {
                let id = order[0];
                // Publish under `submitted` -> `LINE`, then drop BOTH before returning Full.
                let mut sub = self.submitted.lock().unwrap();
                sub[0] += 1;
                {
                    let mut line = self.line_state.0.lock().unwrap();
                    match id {
                        101 => {
                            // Landing-before-sleep: published full, then landed before wait enters.
                            *line = (256, 640);
                            *line = (200, 500);
                        }
                        102 => {
                            // Landing-during-sleep: stays over both caps until background thread lands.
                            *line = (256, 640);
                        }
                        _ => {
                            *line = (10, 20);
                        }
                    }
                }
                drop(sub);
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("run:{id}:{}:{}", after[0], after[1]));
                match id {
                    101 | 102 => Some(640),
                    _ => None,
                }
            }

            fn signal_held(&mut self, fence: crate::fence::FenceRef, value: u64) {
                crate::fence::set(fence.as_this(), value);
                self.events.lock().unwrap().push(format!("sig:{value}"));
            }

            fn pix_held(&mut self, _q: &Queue, op: PixOp) {
                self.events.lock().unwrap().push(format!("pix:{op:?}"));
            }

            fn wait_late_room(&mut self, host_cap: usize) {
                self.waits += 1;
                assert_eq!(host_cap, 640);
                // All 4 locks MUST be obtainable during capacity wait!
                assert!(
                    self.line_state.0.try_lock().is_ok(),
                    "LINE must be unlocked during capacity wait"
                );
                assert!(
                    self.submitted.try_lock().is_ok(),
                    "submitted must be unlocked during capacity wait"
                );
                assert!(
                    queue(self.q1).held.try_lock().is_ok(),
                    "q1.held must be unlocked during capacity wait"
                );
                assert!(
                    queue(self.q2).held.try_lock().is_ok(),
                    "q2.held must be unlocked during capacity wait"
                );
                assert!(
                    RELEASING.try_lock().is_ok(),
                    "RELEASING must be unlocked during capacity wait"
                );
                // Restart must occur even when RECHECK is false.
                assert!(!RECHECK.load(Ordering::SeqCst));
                // Nonempty WAITING membership must be preserved on partial drain
                // (`waits == 1`), and removed once `q1.held` is empty (`waits == 2`).
                if self.waits == 1 {
                    assert!(lock(&WAITING).contains(&(self.q1 as usize)));
                } else {
                    assert!(!lock(&WAITING).contains(&(self.q1 as usize)));
                }

                if self.waits == 1 {
                    // Landing-before-sleep: already below both caps.
                    let line = self.line_state.0.lock().unwrap();
                    assert!(line.0 < 256 && line.1 < host_cap);
                } else {
                    // Landing-during-sleep: spawn a thread to drop counts while we sleep.
                    let ls = Arc::clone(&self.line_state);
                    let releaser = std::thread::spawn(move || {
                        std::thread::sleep(Duration::from_millis(15));
                        let mut l = ls.0.lock().unwrap();
                        *l = (255, 639);
                        ls.1.notify_all();
                    });
                    let mut l = self.line_state.0.lock().unwrap();
                    while l.0 >= 256 || l.1 >= host_cap {
                        l = self.line_state.1.wait(l).unwrap();
                    }
                    drop(l);
                    releaser.join().unwrap();
                }
            }
        }

        let mut ops = MockOps {
            q1,
            q2,
            submitted,
            line_state,
            events: Arc::clone(&events),
            waits: 0,
        };
        release_held_with(false, Releaser::Fence, &mut ops);

        assert_eq!(ops.waits, 2);
        let log = events.lock().unwrap().clone();
        // Run101 on q1 hits Full -> restart rotates to q2 (Run201, Sig22),
        // then resumes q1 (Sig11, Pix("MidQ1"), Run102) -> hits Full -> finishes cleanly.
        assert_eq!(
            log,
            vec![
                "run:101:3:1",
                "run:201:1:5",
                "sig:22",
                "sig:11",
                "pix:SetMarker(\"MidQ1\")",
                "run:102:4:1",
            ]
        );
        assert_eq!(crate::fence::value(f1), 11);
        assert_eq!(crate::fence::value(f2), 22);
        assert!(lock(&WAITING).is_empty());
        assert_eq!(test_release_com(q1), 0);
        assert_eq!(test_release_com(q2), 0);
        assert_eq!(test_release_com(f1), 0);
        assert_eq!(test_release_com(f2), 0);
    }

    #[test]
    fn final_release_while_paused_preserves_suffix_runs_and_signals_and_avoids_stale_ptr() {
        let _serial = QUEUE_GLOBAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        RECHECK.store(false, Ordering::SeqCst);

        let q_owned = test_make_queue(0);
        let q_wait_only = test_make_queue(0);
        let gate = test_make_fence(0);
        let done = test_make_fence(0);

        // `q_wait_only` holds ONLY an unmet fence wait (not pinned).
        assert_eq!(wait(q_wait_only, gate, 1), S_OK);
        // `q_owned` holds Run1 -> Signal(done, 7) -> Pix -> Run2 (pinned).
        test_enqueue_held(
            q_owned,
            vec![
                Held::Run(Vec::new(), vec![1], [0, 0]),
                Held::Signal(crate::fence::FenceRef::retain(done), 7),
                Held::Pix(PixOp::SetMarker("AfterRelease".to_owned())),
                Held::Run(Vec::new(), vec![2], [0, 0]),
            ],
        );

        struct ReleaseWhilePausedOps {
            q_owned: This,
            q_wait_only: This,
            title_released: bool,
            runs: Vec<usize>,
            signals: Vec<u64>,
            pix: Vec<PixOp>,
        }

        impl DrainOps for ReleaseWhilePausedOps {
            fn run_held(
                &mut self,
                _q: &Queue,
                _all: bool,
                _held: &mut Vec<Held>,
                _lists: Vec<crate::list::Detached>,
                order: Vec<usize>,
                _after: [u64; 2],
                _evicted: &mut crate::host::RecycledBindBuffers,
            ) -> Option<usize> {
                let id = order[0];
                self.runs.push(id);
                (id == 1).then_some(640)
            }

            fn signal_held(&mut self, fence: crate::fence::FenceRef, value: u64) {
                crate::fence::set(fence.as_this(), value);
                self.signals.push(value);
            }

            fn pix_held(&mut self, _q: &Queue, op: PixOp) {
                self.pix.push(op);
            }

            fn wait_late_room(&mut self, _host_cap: usize) {
                if !self.title_released {
                    self.title_released = true;
                    // Title calls final Release on `q_wait_only` while paused:
                    // freed cleanly and removed from WAITING; fresh snapshot on
                    // restart must never dereference its stale pointer.
                    assert_eq!(test_release_com(self.q_wait_only), 0);
                    assert!(!lock(&WAITING).contains(&(self.q_wait_only as usize)));

                    // Title calls final Release on `q_owned` while suffix Run2 & Signal
                    // are still queued: pin keeps `q_owned` alive (refcount 2 -> 1),
                    // suffix Run2 is NOT dropped and Signal(7) is NOT lost.
                    assert_eq!(test_release_com(self.q_owned), 1);
                    assert!(lock(&WAITING).contains(&(self.q_owned as usize)));
                    assert_eq!(lock(&queue(self.q_owned).held).len(), 3);
                }
            }
        }

        let mut ops = ReleaseWhilePausedOps {
            q_owned,
            q_wait_only,
            title_released: false,
            runs: Vec::new(),
            signals: Vec::new(),
            pix: Vec::new(),
        };
        release_held_with(false, Releaser::Fence, &mut ops);

        assert!(ops.title_released);
        assert_eq!(ops.runs, vec![1, 2], "suffix Run2 must run instead of being dropped");
        assert_eq!(ops.signals, vec![7], "retained signal must fire exactly once");
        assert_eq!(ops.pix, vec![PixOp::SetMarker("AfterRelease".to_owned())]);
        assert_eq!(crate::fence::value(done), 7);
        assert!(lock(&WAITING).is_empty());
        // `q_owned` was freed automatically by `UnpinQueues::flush` once its suffix drained.
        assert_eq!(test_release_com(done), 0);
        assert_eq!(test_release_com(gate), 0);
    }

    #[test]
    fn present_drain_completes_ordinary_then_forced_across_full_waits_before_return() {
        let _serial = QUEUE_GLOBAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        RECHECK.store(false, Ordering::SeqCst);

        let q_ready = test_make_queue(0);
        let q_blocked = test_make_queue(2);
        let unmet = test_make_fence(0);
        let f_ready = test_make_fence(0);
        let f_forced = test_make_fence(0);

        test_enqueue_held(
            q_ready,
            vec![
                Held::Run(Vec::new(), vec![10], [0, 0]),
                Held::Signal(crate::fence::FenceRef::retain(f_ready), 1),
                Held::Run(Vec::new(), vec![11], [0, 0]),
            ],
        );
        test_enqueue_held(
            q_blocked,
            vec![
                Held::Wait(crate::fence::FenceRef::retain(unmet), 99),
                Held::Run(Vec::new(), vec![20], [0, 0]),
                Held::Signal(crate::fence::FenceRef::retain(f_forced), 2),
                Held::Pix(PixOp::SetMarker("ForcedMid".to_owned())),
                Held::Run(Vec::new(), vec![21], [0, 0]),
            ],
        );

        struct PresentOps {
            trace: Vec<String>,
            waits: usize,
        }

        impl DrainOps for PresentOps {
            fn run_held(
                &mut self,
                _q: &Queue,
                all: bool,
                _held: &mut Vec<Held>,
                _lists: Vec<crate::list::Detached>,
                order: Vec<usize>,
                _after: [u64; 2],
                _evicted: &mut crate::host::RecycledBindBuffers,
            ) -> Option<usize> {
                let id = order[0];
                self.trace.push(format!("run:{id}:forced={all}"));
                // Every single run hits Full so both ordinary and forced phases
                // must loop across multiple unlocked capacity waits.
                Some(640)
            }

            fn signal_held(&mut self, fence: crate::fence::FenceRef, value: u64) {
                crate::fence::set(fence.as_this(), value);
                self.trace.push(format!("sig:{value}"));
            }

            fn pix_held(&mut self, _q: &Queue, op: PixOp) {
                self.trace.push(format!("pix:{op:?}"));
            }

            fn wait_late_room(&mut self, _host_cap: usize) {
                assert!(RELEASING.try_lock().is_ok());
                self.waits += 1;
                self.trace.push(format!("wait:{}", self.waits));
            }
        }

        let mut ops = PresentOps {
            trace: Vec::new(),
            waits: 0,
        };
        release_held_at_present_with(true, &mut ops);
        // Simulate present advancing the frame only after drain completes.
        ops.trace.push("frame_inc".to_owned());

        assert_eq!(
            ops.trace,
            vec![
                "run:10:forced=false",
                "wait:1",
                "sig:1",
                "run:11:forced=false",
                "wait:2",
                "run:20:forced=true",
                "wait:3",
                "sig:2",
                "pix:SetMarker(\"ForcedMid\")",
                "run:21:forced=true",
                "wait:4",
                "frame_inc",
            ]
        );
        assert_eq!(crate::fence::value(f_ready), 1);
        assert_eq!(crate::fence::value(f_forced), 2);
        assert!(lock(&WAITING).is_empty());

        assert_eq!(test_release_com(q_ready), 0);
        assert_eq!(test_release_com(q_blocked), 0);
        assert_eq!(test_release_com(unmet), 0);
        assert_eq!(test_release_com(f_ready), 0);
        assert_eq!(test_release_com(f_forced), 0);
    }

    #[test]
    fn recheck_injected_at_unlock_and_sustained_refill_fairness_over_two_queues() {
        let _serial = QUEUE_GLOBAL_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        RECHECK.store(false, Ordering::SeqCst);

        // Part 1: RECHECK injected while RELEASING is held triggers a clean rescan
        // after unlock without dropping the newly enqueued work.
        let q = test_make_queue(0);
        let f_recheck = test_make_fence(0);
        test_enqueue_held(q, vec![Held::Run(Vec::new(), vec![1], [0, 0])]);

        // Inject a second item + RECHECK while RELEASING is held (onto a peer
        // queue `q_peer` since `q.held` is locked during `run_held`).
        let q_peer = test_make_queue(0);
        struct PeerRecheckOps {
            q_peer: This,
            f_recheck: This,
            injected: bool,
            runs: Vec<usize>,
        }
        impl DrainOps for PeerRecheckOps {
            fn run_held(
                &mut self,
                _q: &Queue,
                _all: bool,
                _held: &mut Vec<Held>,
                _lists: Vec<crate::list::Detached>,
                order: Vec<usize>,
                _after: [u64; 2],
                _evicted: &mut crate::host::RecycledBindBuffers,
            ) -> Option<usize> {
                self.runs.push(order[0]);
                if !self.injected {
                    self.injected = true;
                    // Simulate a speculative producer adding work to `q_peer` and
                    // setting RECHECK while RELEASING is held.
                    test_enqueue_held(
                        self.q_peer,
                        vec![Held::Signal(
                            crate::fence::FenceRef::retain(self.f_recheck),
                            42,
                        )],
                    );
                    RECHECK.store(true, Ordering::SeqCst);
                }
                None
            }

            fn signal_held(&mut self, fence: crate::fence::FenceRef, value: u64) {
                crate::fence::set(fence.as_this(), value);
            }

            fn pix_held(&mut self, _q: &Queue, _op: PixOp) {}
            fn wait_late_room(&mut self, _host_cap: usize) {}
        }

        let mut peer_ops = PeerRecheckOps {
            q_peer,
            f_recheck,
            injected: false,
            runs: Vec::new(),
        };
        release_held_with(false, Releaser::Fence, &mut peer_ops);
        assert_eq!(peer_ops.runs, vec![1]);
        assert_eq!(crate::fence::value(f_recheck), 42);
        assert!(lock(&WAITING).is_empty());
        assert_eq!(test_release_com(q), 0);
        assert_eq!(test_release_com(q_peer), 0);
        assert_eq!(test_release_com(f_recheck), 0);

        // Part 2: Sustained refill on q1 across Full waits must not starve q2.
        let q1 = test_make_queue(0);
        let q2 = test_make_queue(2);
        test_enqueue_held(q1, vec![Held::Run(Vec::new(), vec![100], [0, 0])]);
        test_enqueue_held(q2, vec![Held::Run(Vec::new(), vec![200], [0, 0])]);

        struct FairnessOps {
            q1: This,
            refills_left: usize,
            next_id: usize,
            served: Vec<usize>,
        }
        impl DrainOps for FairnessOps {
            fn run_held(
                &mut self,
                _q: &Queue,
                _all: bool,
                _held: &mut Vec<Held>,
                _lists: Vec<crate::list::Detached>,
                order: Vec<usize>,
                _after: [u64; 2],
                _evicted: &mut crate::host::RecycledBindBuffers,
            ) -> Option<usize> {
                self.served.push(order[0]);
                Some(640)
            }
            fn signal_held(&mut self, _: crate::fence::FenceRef, _: u64) {}
            fn pix_held(&mut self, _: &Queue, _: PixOp) {}
            fn wait_late_room(&mut self, _: usize) {
                if self.refills_left > 0 {
                    self.refills_left -= 1;
                    self.next_id += 1;
                    test_enqueue_held(
                        self.q1,
                        vec![Held::Run(Vec::new(), vec![self.next_id], [0, 0])],
                    );
                }
            }
        }

        let mut fair_ops = FairnessOps {
            q1,
            refills_left: 3,
            next_id: 100,
            served: Vec::new(),
        };
        release_held_with(false, Releaser::Fence, &mut fair_ops);
        assert_eq!(fair_ops.served[0], 100);
        assert_eq!(
            fair_ops.served[1], 200,
            "q2 must be serviced on the very next restart instead of starving behind q1 refills"
        );
        assert_eq!(fair_ops.served.len(), 5);
        assert!(lock(&WAITING).is_empty());
        assert_eq!(test_release_com(q1), 0);
        assert_eq!(test_release_com(q2), 0);
    }

    #[test]
    fn prefix_value_after_maxima_and_tracked_detached_list_safety() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::Arc;

        #[derive(Clone, Copy, Debug)]
        struct FakeWait {
            met: Option<[u64; 2]>,
        }

        struct TrackedList {
            id: usize,
            consumed: bool,
            unsubmitted_drops: Arc<AtomicUsize>,
        }
        impl Drop for TrackedList {
            fn drop(&mut self) {
                if !self.consumed {
                    self.unsubmitted_drops.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        let unsubmitted_drops = Arc::new(AtomicUsize::new(0));
        let make_list = |id: usize| TrackedList {
            id,
            consumed: false,
            unsubmitted_drops: Arc::clone(&unsubmitted_drops),
        };

        let sig_fence = test_make_fence(0);
        let mut held: Vec<Held<FakeWait, TrackedList>> = vec![
            Held::Value(FakeWait { met: Some([10, 4]) }),
            Held::Value(FakeWait { met: Some([6, 9]) }),
            Held::Run(vec![make_list(1)], vec![0], [2, 3]),
            Held::Signal(crate::fence::FenceRef::retain(sig_fence), 55),
            Held::Pix(PixOp::SetMarker("BetweenRuns".to_owned())),
            Held::Run(vec![make_list(2)], vec![0], [1, 1]),
        ];

        let mut log = Vec::new();
        // Pass 1: Value([10,4]) + Value([6,9]) -> Run(1) gets merged after [10,9],
        // returns Full(640), stopping BEFORE Signal/Pix/Run(2).
        let p1 = drain_queue_prefix(
            false,
            &mut held,
            &mut log,
            |_, w| w.met,
            |_, _| unreachable!(),
            |log, _rem, mut lists, _order, after| {
                for l in &mut lists {
                    l.consumed = true;
                }
                log.push(format!("run:{}:{}:{}", lists[0].id, after[0], after[1]));
                Some(640)
            },
            |log, f, v| {
                crate::fence::set(f.as_this(), v);
                log.push(format!("sig:{v}"));
            },
            |log, op| log.push(format!("pix:{op:?}")),
        );
        assert!(p1.moved);
        assert!(!p1.at_value);
        assert_eq!(p1.wait_host_cap, Some(640));
        assert_eq!(held.len(), 3, "suffix [Signal, Pix, Run2] must remain untouched in held");
        assert_eq!(unsubmitted_drops.load(Ordering::Relaxed), 0);

        // Pass 2: resumes from Signal -> Pix -> Run(2), zero unsubmitted drops, single delivery.
        let p2 = drain_queue_prefix(
            false,
            &mut held,
            &mut log,
            |_, w| w.met,
            |_, _| unreachable!(),
            |log, _rem, mut lists, _order, after| {
                for l in &mut lists {
                    l.consumed = true;
                }
                log.push(format!("run:{}:{}:{}", lists[0].id, after[0], after[1]));
                None
            },
            |log, f, v| {
                crate::fence::set(f.as_this(), v);
                log.push(format!("sig:{v}"));
            },
            |log, op| log.push(format!("pix:{op:?}")),
        );
        assert!(p2.moved);
        assert!(!p2.at_value);
        assert_eq!(p2.wait_host_cap, None);
        assert!(held.is_empty());
        assert_eq!(unsubmitted_drops.load(Ordering::Relaxed), 0);
        assert_eq!(
            log,
            vec![
                "run:1:10:9",
                "sig:55",
                "pix:SetMarker(\"BetweenRuns\")",
                "run:2:1:1",
            ]
        );
        assert_eq!(crate::fence::value(sig_fence), 55);
        assert_eq!(test_release_com(sig_fence), 0);

        // Unmet Value wait marks `at_value == true` and stops without popping the wait.
        let mut unmet_held: Vec<Held<FakeWait, TrackedList>> = vec![
            Held::Value(FakeWait { met: None }),
            Held::Run(vec![make_list(3)], vec![0], [0, 0]),
        ];
        let p3 = drain_queue_prefix(
            false,
            &mut unmet_held,
            &mut (),
            |_, w| w.met,
            |_, _| unreachable!(),
            |_, _, _, _, _| unreachable!(),
            |_, _, _| unreachable!(),
            |_, _| unreachable!(),
        );
        assert!(!p3.moved);
        assert!(p3.at_value);
        assert_eq!(p3.wait_host_cap, None);
        assert_eq!(unmet_held.len(), 2);
        // Cleanly mark list 3 consumed before dropping test fixture.
        if let Held::Run(mut ls, _, _) = unmet_held.pop().unwrap() {
            ls[0].consumed = true;
        }
        assert_eq!(unsubmitted_drops.load(Ordering::Relaxed), 0);
    }

    #[test]
    #[ignore = "requires a D3D12 adapter"]
    fn suspend_returns_once_the_flights_in_the_air_have_landed() {
        use std::time::{Duration, Instant};
        const LANDING: Duration = Duration::from_millis(150);
        crate::host::host().expect("a D3D12 device");
        assert!(crate::host::late(), "flights are settled only with late submission (LARP_GPU_TIMING unset)");
        crate::host::set_line_landing(true);
        let landed = std::thread::spawn(|| {
            std::thread::sleep(LANDING);
            crate::host::set_line_landing(false);
        });
        let asked = Instant::now();
        assert_eq!(suspend(std::ptr::null_mut()), S_OK);
        assert!(asked.elapsed() >= LANDING, "suspend returned while a flight was still landing");
        landed.join().unwrap();
        // Nothing in the air: it does not wait (a wait with nothing to land
        // would never end, so a loose bound tells; a tight one could fail
        // on a busy machine).
        let asked = Instant::now();
        assert_eq!(suspend(std::ptr::null_mut()), S_OK);
        assert!(asked.elapsed() < Duration::from_secs(2));
    }
}
