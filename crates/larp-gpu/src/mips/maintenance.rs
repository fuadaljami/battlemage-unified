//! Background sparse-heap compaction producer paired with submission-thread
//! revalidation and publication (Astra Gate #4A).
//!
//! Design invariants:
//! - Single bounded producer worker with coalesced wakes: never builds a queue
//!   of stale budgets, and stops/joins cleanly before device/allocator teardown.
//! - Worker snapshots sparse candidates under `MIPS`, clones strong source
//!   `Arc<Hosted>`s, releases `MIPS`, drops evicted kept textures off-lock, and
//!   runs `crate::texheap::relocate` with NO locks held (`READY`, `MIPS`, `OPS`,
//!   registry, `GATE`, submission all unlocked).
//! - Strict submission lock order:
//!   `submission -> GATE.try_lock -> READY.try_lock -> MIPS.try_lock`.
//!   Leaves `READY` intact on contention; takes the batch and releases `READY`
//!   before revalidation; then `MIPS -> OPS -> registry` via `exchange`;
//!   releases `MIPS` before deferred drops and `push_ahead`.
//! - Revalidates ALL aliases of a group together under `MIPS` without unlocking
//!   before publication, using a non-reused `u64` `mutation_epoch` covering
//!   exposure, writes, release, upload completion, and handle recycling.
//! - Publishes one `Op::Copy` with all `(i, i)` subresources before the first
//!   `Op::Shows`, then one `Op::Shows` per alias; charges the flight that
//!   actually publishes; drops stale destinations outside all locks.

use std::sync::{Condvar, LazyLock};

use super::*;

/// Maximum number of emptiest unblocked sparse heaps allowed to drop kept
/// textures per compaction look (matches the move budget so compaction never
/// churns kept textures out of pinned/unemptiable heaps).
pub(super) const COMPACT_DROP_HEAPS: usize = 6;

static GATE: LazyLock<Mutex<CompactionGate>> = LazyLock::new(Default::default);
static READY: Mutex<Vec<Placement>> = Mutex::new(Vec::new());
/// Frame on which the worker found no movable candidates or sparse heaps;
/// submission folds this into `GATE` without the worker ever locking `GATE`.
static WORKER_EMPTY_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);

#[derive(Default)]
struct WakeState {
    pending: Option<(u64, bool)>,
    stopping: bool,
}

static WAKE: LazyLock<(Mutex<WakeState>, Condvar)> =
    LazyLock::new(|| (Mutex::new(WakeState::default()), Condvar::new()));
static WORKER_EXITED: LazyLock<(Mutex<bool>, Condvar)> =
    LazyLock::new(|| (Mutex::new(true), Condvar::new()));
static WORKER_THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
static WORKER_STARTED: AtomicBool = AtomicBool::new(false);
/// Permanently latched once `stop()` or fatal teardown runs; never cleared
/// outside explicit `#[cfg(test)]` resets.
static WORKER_STOPPING: AtomicBool = AtomicBool::new(false);

struct Member {
    handle: u64,
    next_change: u64,
    mutation_epoch: u64,
    first: u32,
    shape: Arc<Shape>,
}

struct Group {
    rank: usize,
    hosted: Arc<Hosted>,
    name: Option<Name>,
    handles: Vec<Member>,
}

pub(super) struct Placement {
    source: Group,
    destination: Arc<Hosted>,
    count: u32,
    bytes: u64,
}

/// Picks at most `cap` emptiest unblocked sparse heaps eligible for kept-mip
/// eviction in a single compaction look.
pub(super) fn select_compact_drop_heaps(
    active_sparse: &[u64],
    blocked_heaps: &HashSet<u64>,
    cap: usize,
) -> HashSet<u64> {
    active_sparse
        .iter()
        .copied()
        .filter(|h| !blocked_heaps.contains(h))
        .take(cap)
        .collect()
}

fn movable(r: &Record, hosted: &Arc<Hosted>) -> bool {
    // Reject any loaded or cpu_read texture (and its entire alias group) so `level_image`
    // direct readback can never observe an uncopied `COPY_DEST` relocation
    // destination between `MIPS` unlock and `Host::mips_send` submission (A1).
    r.changes.is_empty() && hosted.settled() && r.loaded.is_none() && !r.range.cpu_read
}

fn users_all_shown(store: &Store, g: &Group) -> bool {
    match g.name {
        Some(name) => store.by_name.get(&name).is_some_and(|s| {
            Arc::ptr_eq(&s.hosted, &g.hosted) && s.users as usize == g.handles.len()
        }),
        None => g.handles.len() == 1,
    }
}

fn still_movable(m: &mut Mips, g: &Group) -> bool {
    !m.reclaim
        .is_texture_draining(Arc::as_ptr(&g.hosted) as usize, g.hosted.heap())
        && users_all_shown(&m.store, g)
        && g.handles.iter().all(|member| {
            record(m, member.handle).is_ok_and(|r| {
                r.next_change == member.next_change
                    && r.mutation_epoch == member.mutation_epoch
                    && r.shown_name == g.name
                    && r.shown.as_ref().is_some_and(|(first, shape, h)| {
                        *first == member.first
                            && Arc::ptr_eq(shape, &member.shape)
                            && Arc::ptr_eq(h, &g.hosted)
                    })
                    && movable(r, &g.hosted)
            })
        })
}

/// Revalidation and all exchanges happen under one `MIPS` critical section.
/// Publishes one `Op::Copy` with every `(i, i)` subresource before the first
/// `Op::Shows`, then one `Op::Shows` per alias sharing `p.destination`.
fn publish_group(
    m: &mut Mips,
    p: &Placement,
    ahead: &mut Vec<Weak<Hosted>>,
    mut show: impl FnMut(u64, &Record, u32, Arc<Shape>, Arc<Hosted>, Vec<Op>, &mut Vec<Weak<Hosted>>),
) {
    let g = &p.source;
    let new = &p.destination;
    let mut ops = vec![Op::Copy {
        from: g.hosted.clone(),
        into: new.clone(),
        subresources: (0..p.count).map(|i| (i, i)).collect(),
    }];
    for member in &g.handles {
        let r = record_in(&mut m.slots, member.handle).expect("validated compaction handle");
        let (first, shape, _) = r.shown.clone().expect("validated compaction source");
        show(
            member.handle,
            r,
            first,
            shape.clone(),
            new.clone(),
            std::mem::take(&mut ops),
            ahead,
        );
        r.shown = Some((first, shape, new.clone()));
        r.bump_mutation_epoch();
    }
    if let Some(name) = g.name
        && let Some(entry) = m.store.by_name.get_mut(&name)
        && Arc::ptr_eq(&entry.hosted, &g.hosted)
    {
        entry.hosted = new.clone();
    }
    m.reclaim.note_drain(
        Arc::as_ptr(&g.hosted) as usize,
        Arc::as_ptr(new) as usize,
        g.hosted.heap(),
        p.bytes,
        crate::host::started_fences().next_submission(),
    );
}

/// Submission-thread entry point (`Host::mips_send` -> `mips::submission()`).
/// Enforces strict lock order: `submission -> GATE.try_lock -> READY.try_lock -> MIPS.try_lock`.
/// Returns stale `Placement`s so the caller drops them strictly AFTER releasing
/// the submission mutex (A3).
pub(super) fn submit(frame: u64) -> Vec<Placement> {
    if worker_stopping() {
        return Vec::new();
    }
    let figures = crate::cardmem::figures().map(|f| (f.used, f.target()));
    let Some(card_over) = compaction_pressure(figures) else {
        return Vec::new();
    };
    let Ok(mut gate) = GATE.try_lock() else {
        return Vec::new();
    };
    if POOLED_FREED.swap(false, Relaxed) {
        gate.notify_freed();
    }
    let empty_frame = WORKER_EMPTY_FRAME.swap(u64::MAX, Ordering::Acquire);
    if empty_frame != u64::MAX {
        gate.scanned(empty_frame, 0, 0);
    }
    let finished = crate::host::finished();
    if !gate.ready(frame, finished, card_over) {
        return Vec::new();
    }

    let (published, moved, bytes, stale, ahead) =
        publish_ready_with(&READY, &MIPS, exchange);
    if published {
        // Charge the flight that actually publishes the copies.
        let flight = crate::host::started();
        gate.scanned(frame, flight, moved);
        drop(gate);
        push_ahead(ahead);
        if moved > 0 {
            COMPACTED[0].fetch_add(moved as u64, Relaxed);
            COMPACTED[1].fetch_add(bytes, Relaxed);
        }
        return stale;
    }
    drop(gate);
    // `READY` was empty (or contended); if empty, wake the single bounded worker.
    wake_worker(frame, card_over);
    Vec::new()
}

/// Attempts to publish any prepared batch from `ready` into `mips_lock` without
/// blocking. Returns `(took_batch, moved_count, moved_bytes, stale_batch, ahead)`:
/// - On lock contention (`READY` or `MIPS` busy), returns `(false, ...)` and
///   leaves `ready` intact.
/// - When `ready` is empty, returns `(false, ...)` without touching `mips_lock`.
/// - When `ready` is non-empty and both locks succeed, takes the batch and
///   releases `ready` BEFORE revalidation, then revalidates all aliases under
///   `mips_lock` without unlocking, publishes validated moves, and returns the
///   taken batch so stale destinations drop outside all locks.
fn publish_ready_with(
    ready: &Mutex<Vec<Placement>>,
    mips_lock: &Mutex<Option<Mips>>,
    mut show: impl FnMut(u64, &Record, u32, Arc<Shape>, Arc<Hosted>, Vec<Op>, &mut Vec<Weak<Hosted>>),
) -> (bool, usize, u64, Vec<Placement>, Vec<Weak<Hosted>>) {
    let Ok(mut batch) = ready.try_lock() else {
        return (false, 0, 0, Vec::new(), Vec::new());
    };
    if batch.is_empty() {
        return (false, 0, 0, Vec::new(), Vec::new());
    }
    let Ok(mut guard) = mips_lock.try_lock() else {
        // Leave `READY` intact on contention.
        return (false, 0, 0, Vec::new(), Vec::new());
    };
    let placed = std::mem::take(&mut *batch);
    drop(batch);

    let mut moved = 0usize;
    let mut bytes = 0u64;
    let mut ahead = Vec::new();
    if let Some(m) = guard.as_mut() {
        let _zone = larp_tracy::zone!("mips: publish compacted sparse heaps");
        for p in &placed {
            if still_movable(m, &p.source) {
                publish_group(m, p, &mut ahead, &mut show);
                moved += 1;
                bytes += p.bytes;
            }
        }
    }
    drop(guard);
    (true, moved, bytes, placed, ahead)
}

fn ensure_worker_started() {
    if worker_stopping() || WORKER_STARTED.load(Ordering::Acquire) {
        return;
    }
    let mut slot = WORKER_THREAD.lock().unwrap_or_else(|e| e.into_inner());
    if slot.is_some() {
        WORKER_STARTED.store(true, Ordering::Release);
        return;
    }
    {
        let mut state = WAKE.0.lock().unwrap_or_else(|e| e.into_inner());
        if state.stopping || worker_stopping() {
            return;
        }
        state.pending = None;
    }
    {
        let mut exited = WORKER_EXITED.0.lock().unwrap_or_else(|e| e.into_inner());
        *exited = false;
    }
    match std::thread::Builder::new()
        .name("larp-mip-compaction".into())
        .spawn(worker_loop)
    {
        Ok(handle) => {
            *slot = Some(handle);
            WORKER_STARTED.store(true, Ordering::Release);
        }
        Err(e) => {
            let mut exited = WORKER_EXITED.0.lock().unwrap_or_else(|e| e.into_inner());
            *exited = true;
            WORKER_EXITED.1.notify_all();
            tracing::warn!(error = %e, "mips: failed to spawn compaction worker");
        }
    }
}

fn wake_worker(frame: u64, card_over: bool) {
    if worker_stopping() {
        return;
    }
    // Skip waking if a prepared batch is already waiting for submission.
    if let Ok(ready) = READY.try_lock() {
        if !ready.is_empty() {
            return;
        }
    } else {
        return;
    }
    ensure_worker_started();
    let mut state = WAKE.0.lock().unwrap_or_else(|e| e.into_inner());
    if state.stopping || worker_stopping() {
        return;
    }
    // Coalesce into at most one pending wake (latest frame & pressure).
    state.pending = Some((frame, card_over));
    WAKE.1.notify_one();
}

/// Lock-free one-way admission seal for fatal run-ending paths (`ending::raise`).
pub(super) fn seal() {
    WORKER_STOPPING.store(true, Ordering::Release);
}

fn wait_worker_exit(signal: &(Mutex<bool>, Condvar), limit: std::time::Duration) -> bool {
    let deadline = std::time::Instant::now() + limit;
    let mut exited = signal.0.lock().unwrap_or_else(|e| e.into_inner());
    while !*exited {
        let Some(rem) = deadline.checked_duration_since(std::time::Instant::now()) else {
            return false;
        };
        let (guard, result) = signal
            .1
            .wait_timeout(exited, rem)
            .unwrap_or_else(|e| e.into_inner());
        exited = guard;
        if result.timed_out() && !*exited {
            return false;
        }
    }
    true
}

/// Stops and joins the background compaction worker cleanly before device or
/// allocator teardown, dropping any unpublished destinations outside all locks.
/// Permanently seals worker admission (never reopened outside `#[cfg(test)]`).
pub(super) fn stop() {
    let _ = stop_bounded(None);
}

/// Stops the background compaction worker, optionally bounding the wait for it
/// to exit to `timeout`. When `timeout` is `Some(d)` and the worker does not
/// signal exit in time, detaches the thread handle so process exit cannot
/// deadlock and skips draining `READY`.
pub(super) fn stop_bounded(timeout: Option<std::time::Duration>) -> bool {
    WORKER_STOPPING.store(true, Ordering::Release);
    {
        let mut state = WAKE.0.lock().unwrap_or_else(|e| e.into_inner());
        state.stopping = true;
        state.pending = None;
        WAKE.1.notify_all();
    }
    let handle = WORKER_THREAD
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take();
    WORKER_STARTED.store(false, Ordering::Release);
    let worker_exited = match handle {
        None => *WORKER_EXITED.0.lock().unwrap_or_else(|e| e.into_inner()),
        Some(handle) => match timeout {
            None => {
                let _ = handle.join();
                true
            }
            Some(limit) => {
                let exited = wait_worker_exit(&WORKER_EXITED, limit);
                if exited {
                    let _ = handle.join();
                } else {
                    tracing::warn!(
                        timeout_ms = limit.as_millis() as u64,
                        "mips: compaction worker did not exit within timeout; detaching handle"
                    );
                    drop(handle);
                }
                exited
            }
        },
    };
    if worker_exited {
        let leftover = {
            let mut ready = READY.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *ready)
        };
        drop(leftover);
    }
    WORKER_EMPTY_FRAME.store(u64::MAX, Ordering::Release);
    worker_exited
}

#[cfg(test)]
pub(super) fn reset_for_test() {
    stop();
    WAKE.0.lock().unwrap_or_else(|e| e.into_inner()).stopping = false;
    WORKER_STOPPING.store(false, Ordering::Release);
}

fn worker_stopping() -> bool {
    WORKER_STOPPING.load(Ordering::Acquire) || crate::host::ending_latched()
}

fn worker_loop() {
    struct WorkerExitSignal;
    impl Drop for WorkerExitSignal {
        fn drop(&mut self) {
            let mut exited = WORKER_EXITED.0.lock().unwrap_or_else(|e| e.into_inner());
            *exited = true;
            WORKER_EXITED.1.notify_all();
        }
    }
    let _exit_signal = WorkerExitSignal;

    // Lower priority once so background relocation never preempts title or list threads.
    // SAFETY: modifies only the current background thread's priority.
    unsafe {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
        };
        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
    }

    loop {
        let (frame, card_over) = {
            let mut state = WAKE.0.lock().unwrap_or_else(|e| e.into_inner());
            while !state.stopping && state.pending.is_none() {
                state = WAKE.1.wait(state).unwrap_or_else(|e| e.into_inner());
            }
            if state.stopping {
                break;
            }
            let Some(work) = state.pending.take() else {
                continue;
            };
            work
        };
        prepare_on_worker(frame, card_over);
    }
}

fn prepare_on_worker(frame: u64, card_over: bool) {
    // Check READY and release it immediately.
    {
        let ready = READY.lock().unwrap_or_else(|e| e.into_inner());
        if !ready.is_empty() {
            return;
        }
    }
    if worker_stopping() {
        return;
    }
    let Some([_, pooled, all, taken_all]) = crate::texheap::block_usage() else {
        return;
    };
    let taken = taken_all.saturating_sub(all.saturating_sub(pooled));
    if !crate::texheap::compaction_wanted(pooled, taken, crate::texheap::block_bytes(), card_over) {
        WORKER_EMPTY_FRAME.store(frame, Ordering::Release);
        return;
    }
    let Some((sparse, free)) = crate::texheap::sparse(SPARSE_MILLI, COMPACT_HEAPS) else {
        return;
    };
    if sparse.is_empty() || free == 0 {
        WORKER_EMPTY_FRAME.store(frame, Ordering::Release);
        return;
    }
    let Some(host) = crate::host::host() else {
        return;
    };

    // Snapshot sparse candidates under `MIPS`, drop kept textures only from
    // genuinely emptiable unblocked sparse heaps (capped at `COMPACT_DROP_HEAPS`),
    // clone strong source `Arc`s, and release `MIPS` before any driver call or COM drop.
    let mut evicted = Vec::new();
    let order = {
        let mut guard = MIPS.lock().unwrap_or_else(|e| e.into_inner());
        let Some(m) = guard.as_mut() else {
            return;
        };
        snapshot_candidates(m, &sparse, frame, &mut evicted)
    };
    drop(evicted);

    if order.is_empty() {
        WORKER_EMPTY_FRAME.store(frame, Ordering::Release);
        return;
    }

    // Relocate with NO locks held (`READY`, `MIPS`, `OPS`, registry, `GATE`, submission unlocked).
    let (most_bytes, most_textures, most_refused) = compact_limits(card_over);
    let mut placed = Vec::new();
    let (mut bytes, mut refused) = (0u64, 0u32);
    for g in order {
        if worker_stopping() {
            break;
        }
        if placed.len() >= most_textures || bytes >= most_bytes || refused >= most_refused {
            break;
        }
        let Some(old) = g.hosted.made() else {
            continue;
        };
        let Some(count) = single_plane_subresources(g.hosted.desc()) else {
            continue;
        };
        let Some((texture, size)) = crate::texheap::relocate(host, old) else {
            refused += 1;
            COMPACTED[3].fetch_add(1, Relaxed);
            continue;
        };
        let destination = g.hosted.moved(texture, size);
        bytes = bytes.saturating_add(size);
        placed.push(Placement {
            source: g,
            destination,
            count,
            bytes: size,
        });
    }

    if placed.is_empty() {
        WORKER_EMPTY_FRAME.store(frame, Ordering::Release);
        return;
    }

    // Recheck stopping and READY ownership before installing; never overwrite
    // an existing pending batch, and drop rejected placements outside locks.
    let mut discarded = Vec::new();
    if worker_stopping() {
        discarded = placed;
    } else {
        let mut ready = READY.lock().unwrap_or_else(|e| e.into_inner());
        if ready.is_empty() && !worker_stopping() {
            *ready = placed;
        } else {
            discarded = placed;
        }
    }
    drop(discarded);
}

fn snapshot_candidates(
    m: &mut Mips,
    sparse: &[u64],
    frame: u64,
    evicted: &mut Vec<Arc<Hosted>>,
) -> Vec<Group> {
    m.retire_reclaim(crate::host::completed_fences(), frame);
    let rank = |heap: u64| sparse.iter().position(|&h| h == heap);
    let mut groups: HashMap<*const Hosted, Group> = HashMap::new();
    let mut blocked: HashSet<*const Hosted> = HashSet::new();
    let mut blocked_heaps: HashSet<u64> = HashSet::new();
    // Exclude any sparse heap currently draining until its last GPU fence retires.
    for &heap in sparse {
        if m.reclaim.is_heap_draining(heap) {
            blocked_heaps.insert(heap);
        }
    }
    for (index, slot) in m.slots.iter().enumerate() {
        let Some(r) = slot.record.as_ref() else {
            continue;
        };
        // Any open change referencing a texture on a sparse heap pins that heap.
        for c in &r.changes {
            if let Some(h) = c.hosted.as_ref() {
                let heap = h.heap();
                if rank(heap).is_some() {
                    blocked.insert(Arc::as_ptr(h));
                    blocked_heaps.insert(heap);
                }
            }
        }
        let Some((first, shape, hosted)) = r.shown.as_ref() else {
            continue;
        };
        let heap = hosted.heap();
        let Some(at) = rank(heap) else {
            continue;
        };
        let key = Arc::as_ptr(hosted);
        if !movable(r, hosted)
            || single_plane_subresources(hosted.desc()).is_none()
            || m.reclaim.is_texture_draining(key as usize, heap)
        {
            blocked.insert(key);
            blocked_heaps.insert(heap);
            continue;
        }
        let handle = handle_of(index as u32, slot.generation);
        let group = groups.entry(key).or_insert_with(|| Group {
            rank: at,
            hosted: hosted.clone(),
            name: r.shown_name,
            handles: Vec::new(),
        });
        if group.name != r.shown_name {
            blocked.insert(key);
            blocked_heaps.insert(heap);
        }
        group.handles.push(Member {
            handle,
            next_change: r.next_change,
            mutation_epoch: r.mutation_epoch,
            first: *first,
            shape: shape.clone(),
        });
    }
    let mut candidates = Vec::with_capacity(groups.len());
    for (key, g) in groups {
        let alias_shared = g.handles.len() > 1
            || g.name
                .and_then(|name| m.store.by_name.get(&name))
                .is_some_and(|s| s.users > 1);
        if blocked.contains(&key) || alias_shared || !users_all_shown(&m.store, &g) {
            blocked_heaps.insert(g.hosted.heap());
        } else {
            candidates.push(g);
        }
    }
    // Drop kept textures only from the top `COMPACT_DROP_HEAPS` emptiest
    // unblocked sparse heaps that can genuinely empty (excluding draining,
    // blocked, pinned, and alias-shared heaps).
    let drop_heaps = select_compact_drop_heaps(sparse, &blocked_heaps, COMPACT_DROP_HEAPS);
    if !drop_heaps.is_empty() {
        let dropped = m
            .store
            .drop_where(frame, |s| drop_heaps.contains(&s.hosted.heap()), evicted);
        COMPACTED[2].fetch_add(dropped, Relaxed);
    }
    let mut order: Vec<Group> = candidates
        .into_iter()
        .filter(|g| !blocked_heaps.contains(&g.hosted.heap()))
        .collect();
    order.sort_unstable_by_key(|g| (g.rank, g.handles[0].handle));
    order
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_shape() -> Arc<Shape> {
        let desc = [3, 0, 0, 0, 64, 0, 64, (1 << 16) | 1, 28, 1, 0, 1, 0, 0];
        let key = crate::resource::placed_desc_key(&desc);
        crate::texevents::handle_shape(&key, 0).expect("valid 64x64 RGBA8 test shape")
    }

    fn make_record(hosted: Arc<Hosted>, shape: Arc<Shape>, name: Option<Name>, loaded: bool) -> Record {
        Record {
            range: Range {
                kind: Kind::Whole,
                texinfo: 0,
                class: 0,
                desc: [0; 14],
                first: 0,
                size: 0,
                cpu_read: false,
                shifted: false,
                content: None,
            },
            key: [0; 14],
            shown: Some((0, shape, hosted)),
            shown_name: name,
            shown_whole: true,
            shown_hashes: None,
            target: 0,
            changes: VecDeque::new(),
            next_change: 0,
            mutation_epoch: next_mutation_epoch(),
            short: 0,
            cpu_slices: BTreeMap::new(),
            cpu_image: None,
            loaded: loaded.then(|| {
                Box::new(Loading {
                    field: true,
                    told: true,
                    objects: 0,
                    row_prefix: None,
                    unsent: None,
                    sent: true,
                })
            }),
            demand_frame: 0,
            return_eligible_seq: 0,
        }
    }

    #[test]
    fn compact_drop_heap_selection_skips_blocked_and_caps_count() {
        let sparse = [10u64, 20, 30, 40, 50, 60, 70, 80];
        let blocked: HashSet<u64> = [20, 50].into_iter().collect();
        let selected = select_compact_drop_heaps(&sparse, &blocked, 4);
        assert_eq!(selected.len(), 4);
        assert!(selected.contains(&10));
        assert!(!selected.contains(&20));
        assert!(selected.contains(&30));
        assert!(selected.contains(&40));
        assert!(!selected.contains(&50));
        assert!(selected.contains(&60));
        assert!(!selected.contains(&70));
        assert!(!selected.contains(&80));
        assert_eq!(COMPACT_DROP_HEAPS, 6);
    }

    #[test]
    fn compact_snapshot_enforces_six_plus_one_drop_cap_and_excludes_draining_pinned_alias_heaps() {
        use crate::host::QueueFences;

        let shape = test_shape();
        let mut m = Mips::default();
        let mut evicted = Vec::new();

        // Heaps 1..=7 are clean eligible sparse heaps with kept textures (6 + 1 candidates).
        // Heap 100: draining; Heap 101: pinned (`cpu_read`); Heap 102: alias-shared (2 handles).
        let mut kept_names = Vec::new();
        for (i, heap) in [100u64, 1, 101, 2, 102, 3, 4, 5, 6, 7].into_iter().enumerate() {
            let name = Name { path: 1, index: i as u32, first: 0 };
            let hosted = Hosted::for_compaction_test(heap);
            m.store.tick += 1;
            let tick = m.store.tick;
            m.store.by_name.insert(
                name,
                Stored {
                    hosted,
                    key: [0; 14],
                    users: 0,
                    since: tick,
                    bytes: 4096,
                    hashes: None,
                },
            );
            m.store.kept.insert(tick, name);
            m.store.kept_bytes += 4096;
            kept_names.push((heap, name));
        }

        // Mark heap 100 as draining with an unretired fence.
        m.reclaim.note_drain(
            1,
            2,
            100,
            4096,
            QueueFences { submission: u64::MAX, copy: 0, early: 0, back: 0 },
        );

        // Pin heap 101 with a `cpu_read` record.
        let mut pinned_rec = make_record(Hosted::for_compaction_test(101), shape.clone(), None, false);
        pinned_rec.range.cpu_read = true;
        insert(&mut m, pinned_rec, &mut evicted);

        // Make heap 102 alias-shared across two handles.
        let shared = Hosted::for_compaction_test(102);
        let shared_name = Name { path: 99, index: 1, first: 0 };
        insert(&mut m, make_record(shared.clone(), shape.clone(), Some(shared_name), false), &mut evicted);
        insert(&mut m, make_record(shared.clone(), shape.clone(), Some(shared_name), false), &mut evicted);
        m.store.by_name.insert(
            shared_name,
            Stored {
                hosted: shared,
                key: [0; 14],
                users: 2,
                since: 0,
                bytes: 4096,
                hashes: None,
            },
        );

        let sparse = [100u64, 1, 101, 2, 102, 3, 4, 5, 6, 7];
        let _order = snapshot_candidates(&mut m, &sparse, 1, &mut evicted);

        // Exactly COMPACT_DROP_HEAPS (6) emptiest eligible heaps (1..=6) had kept textures dropped;
        // the 7th eligible heap (7) and all excluded heaps (100, 101, 102) kept theirs untouched.
        assert_eq!(evicted.len(), COMPACT_DROP_HEAPS);
        for (heap, name) in kept_names {
            let still_present = m.store.by_name.contains_key(&name);
            if (1..=6).contains(&heap) {
                assert!(!still_present, "eligible heap {heap} within cap 6 must drop");
            } else {
                assert!(still_present, "heap {heap} (7th or excluded) must NOT be dropped");
            }
        }
    }

    #[test]
    fn publish_ready_leaves_batch_intact_under_contention() {
        let shape = test_shape();
        let src = Hosted::for_compaction_test(10);
        let dst = Hosted::for_compaction_test(20);
        let mut m = Mips::default();
        let mut evicted = Vec::new();
        let h = insert(&mut m, make_record(src.clone(), shape.clone(), None, false), &mut evicted);
        let epoch = record(&mut m, h).unwrap().mutation_epoch;

        let ready = Mutex::new(vec![Placement {
            source: Group {
                rank: 0,
                hosted: src.clone(),
                name: None,
                handles: vec![Member {
                    handle: h,
                    next_change: 0,
                    mutation_epoch: epoch,
                    first: 0,
                    shape: shape.clone(),
                }],
            },
            destination: dst.clone(),
            count: 1,
            bytes: 4096,
        }]);
        let mips_lock = Mutex::new(Some(m));

        // Contended `MIPS`: must not block and must leave `READY` intact.
        let held_mips = mips_lock.lock().unwrap();
        let (took, moved, _, _, _) = publish_ready_with(&ready, &mips_lock, |_, _, _, _, _, _, _| {
            panic!("must not publish while MIPS is contended");
        });
        assert!(!took && moved == 0);
        assert_eq!(ready.lock().unwrap().len(), 1);
        drop(held_mips);

        // Contended `READY`: must not block and must leave `READY` intact.
        let held_ready = ready.lock().unwrap();
        let (took, moved, _, _, _) = publish_ready_with(&ready, &mips_lock, |_, _, _, _, _, _, _| {
            panic!("must not publish while READY is contended");
        });
        assert!(!took && moved == 0);
        drop(held_ready);
        assert_eq!(ready.lock().unwrap().len(), 1);

        // Uncontended: publishes cleanly and empties `READY`.
        let mut ops_seen = Vec::new();
        let (took, moved, bytes, stale, _) =
            publish_ready_with(&ready, &mips_lock, |handle, _, _, _, hosted, ops, _| {
                ops_seen.push((handle, Arc::ptr_eq(&hosted, &dst), ops.len()));
            });
        assert!(took);
        assert_eq!((moved, bytes, stale.len()), (1, 4096, 1));
        assert!(ready.lock().unwrap().is_empty());
        assert_eq!(ops_seen, [(h, true, 1)]);
    }

    #[test]
    fn alias_revalidation_rejects_whole_group_on_transient_mutation_epoch_bump() {
        let shape = test_shape();
        let src = Hosted::for_compaction_test(10);
        let dst = Hosted::for_compaction_test(20);
        let name = Name { path: 1, index: 2, first: 0 };
        let mut m = Mips::default();
        let mut evicted = Vec::new();
        let h1 = insert(&mut m, make_record(src.clone(), shape.clone(), Some(name), false), &mut evicted);
        let h2 = insert(&mut m, make_record(src.clone(), shape.clone(), Some(name), false), &mut evicted);
        m.store.by_name.insert(
            name,
            Stored {
                hosted: src.clone(),
                key: [0; 14],
                users: 2,
                since: 0,
                bytes: 4096,
                hashes: None,
            },
        );
        let e1 = record(&mut m, h1).unwrap().mutation_epoch;
        let e2 = record(&mut m, h2).unwrap().mutation_epoch;

        // Simulate a transient eligibility-affecting mutation on alias `h2`:
        // visible state returns to movable, but `mutation_epoch` moved forward.
        {
            let r2 = record(&mut m, h2).unwrap();
            r2.bump_mutation_epoch();
            r2.bump_mutation_epoch();
            assert!(movable(r2, &src));
        }

        let ready = Mutex::new(vec![Placement {
            source: Group {
                rank: 0,
                hosted: src.clone(),
                name: Some(name),
                handles: vec![
                    Member { handle: h1, next_change: 0, mutation_epoch: e1, first: 0, shape: shape.clone() },
                    Member { handle: h2, next_change: 0, mutation_epoch: e2, first: 0, shape: shape.clone() },
                ],
            },
            destination: dst.clone(),
            count: 2,
            bytes: 4096,
        }]);
        let mips_lock = Mutex::new(Some(m));

        let mut published_handles = Vec::new();
        let (took, moved, _, stale, _) =
            publish_ready_with(&ready, &mips_lock, |handle, _, _, _, _, _, _| {
                published_handles.push(handle);
            });
        assert!(took);
        assert_eq!(moved, 0, "transient mutation on one alias must reject the whole group");
        assert!(published_handles.is_empty());
        assert_eq!(stale.len(), 1);
        // Both aliases still point to `src`.
        let mut g = mips_lock.lock().unwrap();
        let m = g.as_mut().unwrap();
        assert!(Arc::ptr_eq(&record(m, h1).unwrap().shown.as_ref().unwrap().2, &src));
        assert!(Arc::ptr_eq(&record(m, h2).unwrap().shown.as_ref().unwrap().2, &src));

        // Now retry with fresh epochs: both aliases publish together with 1 Op::Copy before first Shows.
        let e2_new = record(m, h2).unwrap().mutation_epoch;
        drop(g);
        *ready.lock().unwrap() = vec![Placement {
            source: Group {
                rank: 0,
                hosted: src.clone(),
                name: Some(name),
                handles: vec![
                    Member { handle: h1, next_change: 0, mutation_epoch: e1, first: 0, shape: shape.clone() },
                    Member { handle: h2, next_change: 0, mutation_epoch: e2_new, first: 0, shape: shape.clone() },
                ],
            },
            destination: dst.clone(),
            count: 2,
            bytes: 4096,
        }];
        let mut emitted = Vec::new();
        let (took, moved, bytes, _, _) =
            publish_ready_with(&ready, &mips_lock, |handle, _, _, _, hosted, ops, _| {
                emitted.push((handle, Arc::ptr_eq(&hosted, &dst), ops.len()));
            });
        assert!(took);
        assert_eq!((moved, bytes), (1, 4096));
        assert_eq!(emitted, [(h1, true, 1), (h2, true, 0)]);
        let mut g = mips_lock.lock().unwrap();
        let m = g.as_mut().unwrap();
        assert!(Arc::ptr_eq(&record(m, h1).unwrap().shown.as_ref().unwrap().2, &dst));
        assert!(Arc::ptr_eq(&record(m, h2).unwrap().shown.as_ref().unwrap().2, &dst));
        assert!(Arc::ptr_eq(&m.store.by_name.get(&name).unwrap().hosted, &dst));
    }

    #[test]
    fn loaded_record_and_shared_alias_group_are_excluded_from_compaction() {
        let shape = test_shape();
        let src_loaded = Hosted::for_compaction_test(10);
        let src_clean = Hosted::for_compaction_test(20);
        let dst = Hosted::for_compaction_test(30);
        let name = Name { path: 9, index: 4, first: 0 };

        let mut m = Mips::default();
        let mut evicted = Vec::new();
        // Shared alias group: h1 is not loaded, h2 is loaded (objects=0, unsent=None, sent=true).
        let h1 = insert(&mut m, make_record(src_loaded.clone(), shape.clone(), Some(name), false), &mut evicted);
        let h2 = insert(&mut m, make_record(src_loaded.clone(), shape.clone(), Some(name), true), &mut evicted);
        m.store.by_name.insert(
            name,
            Stored {
                hosted: src_loaded.clone(),
                key: [0; 14],
                users: 2,
                since: 0,
                bytes: 4096,
                hashes: None,
            },
        );
        // Clean unloaded texture on another sparse heap remains eligible.
        let h_clean = insert(&mut m, make_record(src_clean.clone(), shape.clone(), None, false), &mut evicted);

        // Selection excludes the entire alias group when any alias is loaded.
        let order = snapshot_candidates(&mut m, &[10, 20], 1, &mut evicted);
        assert_eq!(order.len(), 1);
        assert_eq!(order[0].handles.len(), 1);
        assert_eq!(order[0].handles[0].handle, h_clean);

        // Revalidation also rejects a pre-built placement if any alias is loaded.
        let e1 = record(&mut m, h1).unwrap().mutation_epoch;
        let e2 = record(&mut m, h2).unwrap().mutation_epoch;
        let ready = Mutex::new(vec![Placement {
            source: Group {
                rank: 0,
                hosted: src_loaded.clone(),
                name: Some(name),
                handles: vec![
                    Member { handle: h1, next_change: 0, mutation_epoch: e1, first: 0, shape: shape.clone() },
                    Member { handle: h2, next_change: 0, mutation_epoch: e2, first: 0, shape: shape.clone() },
                ],
            },
            destination: dst.clone(),
            count: 2,
            bytes: 4096,
        }]);
        let mips_lock = Mutex::new(Some(m));
        let (took, moved, _, stale, _) =
            publish_ready_with(&ready, &mips_lock, |_, _, _, _, _, _, _| {
                panic!("loaded alias group must never publish");
            });
        assert!(took);
        assert_eq!(moved, 0);
        assert_eq!(stale.len(), 1);
    }

    #[test]
    fn stop_joins_worker_clears_ready_and_permanently_seals_admission() {
        static STOP_TEST_LOCK: Mutex<()> = Mutex::new(());
        let _lock = STOP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        reset_for_test();

        let shape = test_shape();
        let src = Hosted::for_compaction_test(10);
        let dst = Hosted::for_compaction_test(20);
        {
            let mut ready = READY.lock().unwrap_or_else(|e| e.into_inner());
            ready.push(Placement {
                source: Group {
                    rank: 0,
                    hosted: src.clone(),
                    name: None,
                    handles: vec![Member {
                        handle: 1,
                        next_change: 0,
                        mutation_epoch: 1,
                        first: 0,
                        shape,
                    }],
                },
                destination: dst,
                count: 1,
                bytes: 4096,
            });
        }

        ensure_worker_started();
        assert!(WORKER_STARTED.load(Ordering::Acquire));

        stop();
        assert!(!WORKER_STARTED.load(Ordering::Acquire));
        assert!(worker_stopping(), "stop() must keep admission permanently sealed");
        assert!(READY.lock().unwrap_or_else(|e| e.into_inner()).is_empty());

        // Subsequent wake/start/submit attempts after stop() must remain sealed.
        wake_worker(42, true);
        ensure_worker_started();
        assert!(!WORKER_STARTED.load(Ordering::Acquire));
        assert!(WAKE.0.lock().unwrap_or_else(|e| e.into_inner()).pending.is_none());
        assert!(submit(42).is_empty());

        // Explicit test-only reset restores clean state for sibling tests.
        reset_for_test();
        assert!(!worker_stopping());
    }

    #[test]
    fn wait_worker_exit_times_out_and_stop_bounded_joins_exited_worker() {
        static BOUNDED_TEST_LOCK: Mutex<()> = Mutex::new(());
        let _lock = BOUNDED_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // Timeout path returns false promptly when signal is never raised.
        let never = (Mutex::new(false), Condvar::new());
        let start = std::time::Instant::now();
        assert!(!wait_worker_exit(&never, std::time::Duration::from_millis(20)));
        assert!(start.elapsed() < std::time::Duration::from_secs(1));

        // Signaled path returns true promptly.
        let sig = Arc::new((Mutex::new(false), Condvar::new()));
        let sig_bg = sig.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(10));
            *sig_bg.0.lock().unwrap() = true;
            sig_bg.1.notify_all();
        });
        assert!(wait_worker_exit(&sig, std::time::Duration::from_millis(500)));
        let _ = t.join();

        // Live worker exits and is joined within a bounded timeout.
        reset_for_test();
        ensure_worker_started();
        assert!(stop_bounded(Some(std::time::Duration::from_millis(500))));
        assert!(!WORKER_STARTED.load(Ordering::Acquire));
        reset_for_test();
    }
}
