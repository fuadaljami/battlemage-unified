//! The title's view slots go back to its pool only when no list in flight
//! can name them, and their host slots keep what they showed until then.
//!
//! The title gives a view slot back with `desc_view_pool_free`, a lock-free
//! push onto a list that is last in, first out, with no frame count and no
//! fence: the slot freed last is the next one handed out.
//! Two of its paths free a slot
//! while frames in flight still pick it by the index in their data (a
//! material's parameter change, the mip record's release): lists recorded
//! before the free, and for the mip record's release lists of the frame
//! being recorded at the free, recorded after it, carry the index (the same
//! section). On the console that shows nothing: at most one frame is in
//! flight, and a slot handed out again names nothing until its texture's
//! reads are complete, then complete memory. Here the slot's next view is of
//! a host texture whose bytes are copied in at the next submission, and a
//! list sent before reads the texture's piece of the heap as it was left.
//!
//! Only send stamps a free, immediately before advance_started. Wait one
//! frame beyond the presentation depth (at least four), then wait for
//! that next submission to finish. A concurrent defer may drain completed
//! stamps but cannot know which recorded lists still name a slot.
//! Until the push no view can be written in the slot: the pool does not have it. The
//! layer's own state is as before: the detour tells it at the title's call
//! that the slot is freed (`crate::descriptor` `view_slot_freeing`,
//! `view_slot_freed`), and its record reads as no view from then
//! ([`defer`] clears the word the push will overwrite with the list's link;
//! no title code reads a freed slot's record).
//!
//! The same wait keeps the host slot: a slot freed while it showed a texture
//! of `crate::texevents`' registry keeps showing it while the slot waits here
//! (`crate::texevents::freed_held`), for the lists above, which may run up to
//! the push. Just before the push [`send`] ends that hold, and the host slot
//! is made from its record, null (`crate::texevents::slot_returning`): after
//! the push the pool may give the slot to a view on any thread at once, and
//! that view's making must find the hold over. So no record is ever written
//! in a slot whose hold stands, and one clock, this module's, ends both.
//!
//! The pool has no count of its own and `desc_view_pool_alloc` returns 0
//! from an empty list, untested by its callers. More than [`LIMIT`] slots
//! waiting triggers a warning but never bypasses either wait.
//!
//! What the push calls is the title's function as it was, which is a
//! compare-and-exchange loop on the pool's globals and may run on any
//! thread.

use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::{Acquire, Relaxed, Release}};

pub(crate) fn swap_buffers() -> u64 {
    let generating = crate::xefg::presents()
        || crate::slfg::live()
        || crate::dlssfg::running().is_some();
    u64::from(crate::host::swap_buffers()) + u64::from(generating)
}

fn frames_for(buffers: u64) -> u64 {
    buffers.max(3) + 1
}

/// Warning threshold only.
const LIMIT: usize = 65_536;

struct Waiting {
    slot: u64,
    /// Deferred freed buffer-slot identity (R2), if this slot held a buffer view.
    buffer: Option<crate::descriptor::FreedBufferSlot>,
    /// The frame of the free.
    frame: u64,
    /// Next submission after the frame wait, or zero until stamped.
    stamp: u64,
    /// `stage::live_window().0` latched when stamped (0 until stamped). Drain
    /// holds back until both `finished >= stamp` and `oldest_live > live_serial`.
    live_serial: u64,
}

struct Queue {
    entries: VecDeque<Waiting>,
    /// Length of the stamped prefix `entries[0..stamped]` whose entries all
    /// have `stamp != 0`; every entry at `stamped..` still has `stamp == 0`.
    /// Advancing this cursor avoids rescanning thousands of already-stamped
    /// entries on every `defer` / `send`.
    stamped: usize,
}

impl Queue {
    const fn new() -> Self {
        Self {
            entries: VecDeque::new(),
            stamped: 0,
        }
    }

    fn push(&mut self, slot: u64, buffer: Option<crate::descriptor::FreedBufferSlot>, frame: u64) {
        self.entries.push_back(Waiting {
            slot,
            buffer,
            frame,
            stamp: 0,
            live_serial: 0,
        });
    }

    fn stamp(&mut self, frame: u64, started: u64, frames: u64, live_serial: u64) {
        let (min_stamp, min_live) = self
            .stamped
            .checked_sub(1)
            .and_then(|i| self.entries.get(i))
            .map_or((0, 0), |prev| (prev.stamp, prev.live_serial));
        let stamp_value = started.saturating_add(1).max(min_stamp);
        let live_value = live_serial.max(min_live);
        while let Some(w) = self.entries.get_mut(self.stamped) {
            if frame.saturating_sub(w.frame) < frames {
                break;
            }
            w.stamp = stamp_value;
            w.live_serial = live_value;
            self.stamped += 1;
        }
    }

    fn drain(
        &mut self,
        frame: u64,
        finished: u64,
        oldest_live: u64,
    ) -> (Vec<(u64, Option<crate::descriptor::FreedBufferSlot>)>, u64, u64) {
        let mut ready = Vec::new();
        let mut waited_frames = 0u64;
        while let Some(w) = self.entries.front() {
            if w.stamp == 0 || finished < w.stamp || oldest_live <= w.live_serial {
                break;
            }
            waited_frames += frame.saturating_sub(w.frame);
            ready.push((w.slot, w.buffer));
            self.entries.pop_front();
            self.stamped -= 1;
        }
        (ready, u64::from(self.entries.len() > LIMIT), waited_frames)
    }
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue::new());
/// Lock-free mirror of `!QUEUE.entries.is_empty()` so [`send`] skips locking
/// `QUEUE` when idle.
static HAS_WAITING: AtomicBool = AtomicBool::new(false);

/// `desc_view_pool_free` as it was (`apps/larp` `hooks`), as an address;
/// 0 until the detour is placed.
static PUSH: AtomicUsize = AtomicUsize::new(0);

const DEFERRED: usize = 0;
const PUSHED: usize = 1;
const PRESSURE: usize = 2;
const WAITED_FRAMES: usize = 3;
/// Host slots made null while their slot waits here: of texture and other
/// views (must be 0: `crate::texevents::freed_held` keeps a registry
/// texture's), of buffer views (the draws' pass over the buffer views picked
/// by index, `crate::draw`, looks at a freed one again and makes it null).
#[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
const NULLED_WAITING: usize = 4;
const COUNTS: usize = 6;
static FRAME: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];
static MOST: AtomicU64 = AtomicU64::new(0);
static PRESSURE_SAID: AtomicU64 = AtomicU64::new(0);
/// Diagnostics: the slots in [`QUEUE`], by their record's address, for
/// [`nulled`].
#[cfg(feature = "diagnostics")]
static WAITING: Mutex<Option<std::collections::HashSet<u64>>> = Mutex::new(None);

/// Diagnostics: whether the slot at `slot` (its record's address) waits
/// here for its push.
#[cfg(feature = "diagnostics")]
pub(crate) fn waits(slot: u64) -> bool {
    WAITING.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|w| w.contains(&slot))
}

/// The detour is placed: `push` is `desc_view_pool_free` as it was.
pub fn placed(push: usize) {
    PUSH.store(push, Relaxed);
}

/// The title freed the view slot at `slot` (its record's address), and the
/// layer has been told: the record reads as no view from here on, and the
/// slot goes back to the title's pool when no list in flight can name it
/// (module comment). Draining runs strictly on the serialized submission path
/// ([`send`]) so no stale `live_window()` snapshot can release a newer slot.
pub fn defer(slot: u64) {
    // Publish the per-heap freed-buffer pending bit under the slot's maker
    // stripe BEFORE clearing the record tag word, holding the stripe across
    // that clear (R2). Never blocks inside `descriptor::writing`.
    let buffer = crate::descriptor::defer_clear_slot(slot);
    FRAME[DEFERRED].fetch_add(1, Relaxed);
    #[cfg(feature = "diagnostics")]
    WAITING.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).insert(slot);
    enqueue_deferred(slot, buffer, crate::frame::current());
}

fn enqueue_deferred(slot: u64, buffer: Option<crate::descriptor::FreedBufferSlot>, frame: u64) {
    let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    q.push(slot, buffer, frame);
    MOST.fetch_max(q.entries.len() as u64, Relaxed);
    HAS_WAITING.store(true, Release);
}

/// Pushes the slots whose wait is over (module comment), each after the
/// layer's hold on its host slot is ended; called once per serialized
/// submission (`Host::submit_locked`). The holds are ended outside the queue's
/// lock: ending one takes the registry's lock and makes the host slot.
pub(crate) fn send() {
    let push = PUSH.load(Relaxed);
    if push == 0 || !HAS_WAITING.load(Acquire) {
        return;
    }
    let frames = frames_for(swap_buffers());
    // Sample active-recording serials once per batch outside `QUEUE` lock so
    // lock ordering stays acyclic and delayed recordings hold back drain
    // without blocking submission.
    let (live_serial, oldest_live) = crate::descriptor::stage::live_window();
    let (ready, pressure, waited_frames) = {
        let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        if q.entries.is_empty() {
            HAS_WAITING.store(false, Release);
            return;
        }
        let frame = crate::frame::current();
        let (started, finished) = (crate::host::started(), crate::host::finished());
        q.stamp(frame, started, frames, live_serial);
        let out = q.drain(frame, finished, oldest_live);
        if q.entries.is_empty() {
            HAS_WAITING.store(false, Release);
        }
        out
    };
    finish_send(push, ready, pressure, waited_frames);
}

fn finish_send(
    push: usize,
    ready: Vec<(u64, Option<crate::descriptor::FreedBufferSlot>)>,
    pressure: u64,
    waited_frames: u64,
) {
    if waited_frames > 0 {
        FRAME[WAITED_FRAMES].fetch_add(waited_frames, Relaxed);
    }
    if pressure > 0 {
        FRAME[PRESSURE].fetch_add(pressure, Relaxed);
        if PRESSURE_SAID.swap(1, Relaxed) == 0 {
            tracing::warn!(
                "freed view slots: more than {LIMIT} waiting, retaining until submission completes"
            );
        }
    }
    if ready.is_empty() {
        return;
    }
    FRAME[PUSHED].fetch_add(ready.len() as u64, Relaxed);
    #[cfg(feature = "diagnostics")]
    if let Some(w) = WAITING.lock().unwrap_or_else(|e| e.into_inner()).as_mut() {
        for &(slot, _) in &ready {
            w.remove(&slot);
        }
    }
    // SAFETY: `desc_view_pool_free(slot)` as it was, for a slot the title
    // freed and nothing has taken since; a compare-and-exchange loop on the
    // pool's list, on any thread.
    let push: extern "system" fn(u64) -> u64 = unsafe { std::mem::transmute(push) };
    for (slot, buffer) in ready {
        // Before the push: once the pool has the slot, a view written there
        // on another thread is made at once and must find no hold.
        crate::texevents::slot_returning(slot);
        if let Some(target) = buffer {
            crate::descriptor::complete_freed_buffer_slot(slot, target);
        }
        crate::descriptor::view_slot_returning(slot);
        push(slot);
    }
}

/// Diagnostics: the host slot of the title slot at `handle` was made null;
/// `buffer`: it held a buffer view. Counted if the slot waits here; of
/// texture and other views, counted by `what` it showed (the texture's
/// description) for the periodic line, and the first [`SAID`] since the
/// start or the title's last frame reset ([`frame_reset`]) said with `how`
/// (who made it null). What it showed, if it was so counted.
#[cfg_attr(not(feature = "diagnostics"), allow(unused_variables))]
pub(crate) fn nulled(handle: u64, buffer: bool, what: impl FnOnce() -> String, how: impl FnOnce() -> String) -> Option<String> {
    #[cfg(feature = "diagnostics")]
    if PUSH.load(Relaxed) != 0
        && WAITING.lock().unwrap_or_else(|e| e.into_inner()).as_ref().is_some_and(|w| w.contains(&handle))
    {
        FRAME[NULLED_WAITING + usize::from(buffer)].fetch_add(1, Relaxed);
        if !buffer {
            let what = what();
            if NULLED_SAID.fetch_add(1, Relaxed) < SAID {
                tracing::trace!(
                    "freed view slots: the host slot of {handle:#x} made null while the slot is held back: it showed \
                     {what}; {} (frame {})",
                    how(),
                    crate::frame::current()
                );
            }
            *NULLED_BY.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert_with(Default::default).entry(what.clone()).or_insert(0) += 1;
            return Some(what);
        }
    }
    None
}

/// The title's frame reset begins (`crate::dlss::resetting`): diagnostics
/// builds say the next [`SAID`] nulls of [`nulled`] again, those of what the
/// reset releases.
pub(crate) fn frame_reset() {
    #[cfg(feature = "diagnostics")]
    {
        NULLED_SAID.store(0, Relaxed);
        tracing::debug!("freed view slots: the title's frame reset begins (frame {})", crate::frame::current());
    }
}

/// The nulls [`nulled`] says at most, from the start and from each frame
/// reset.
#[cfg(feature = "diagnostics")]
const SAID: u64 = 200;
#[cfg(feature = "diagnostics")]
static NULLED_SAID: AtomicU64 = AtomicU64::new(0);
/// Since the last line: the nulls [`nulled`] counted of texture and other
/// views, by what the slot showed.
#[cfg(feature = "diagnostics")]
static NULLED_BY: Mutex<Option<std::collections::HashMap<String, u64>>> = Mutex::new(None);

/// The periodic line (diagnostics builds): per frame, the frees held back
/// and the slots pushed, their wait, pressure events and slots made null
/// ([`nulled`]), then those of texture and other views by what they showed.
pub(crate) fn line(frames: f64) {
    #[cfg(feature = "diagnostics")]
    {
        let c: [f64; COUNTS] = std::array::from_fn(|i| FRAME[i].swap(0, Relaxed) as f64);
        let waiting = QUEUE.lock().unwrap_or_else(|e| e.into_inner()).entries.len();
        if c[DEFERRED] > 0.0 || waiting > 0 {
            tracing::debug!(
                "freed view slots per frame: {:.1} held back from the title's pool, {:.1} given back (after {:.1} frames \
                 on average), {:.2} pressure events above the limit of {LIMIT} waiting (expected 0); host slots made \
                 null while their slot was held back: of texture and other views {:.2} (expected 0), of buffer views \
                 {:.2}; now {waiting} wait, the most since the start {}",
                c[DEFERRED] / frames,
                c[PUSHED] / frames,
                if c[PUSHED] > 0.0 { c[WAITED_FRAMES] / c[PUSHED] } else { 0.0 },
                c[PRESSURE] / frames,
                c[NULLED_WAITING] / frames,
                c[NULLED_WAITING + 1] / frames,
                MOST.load(Relaxed),
            );
        }
        let by = NULLED_BY.lock().unwrap_or_else(|e| e.into_inner()).take().unwrap_or_default();
        if !by.is_empty() {
            let mut by: Vec<(String, u64)> = by.into_iter().collect();
            by.sort_unstable_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            let kinds = by.len();
            let most: Vec<String> = by.iter().take(16).map(|(what, n)| format!("{n} of {what}")).collect();
            tracing::debug!(
                "freed view slots: host slots of texture and other views made null while held back since the last \
                 line, by what they showed ({kinds} kinds, the 16 most): {}",
                most.join("; ")
            );
        }
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = frames;
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAMES: u64 = 4;

    #[test]
    fn slotfree_frames_for_counts_xefg_and_slfg_generating_frame() {
        assert_eq!(frames_for(4 + 1), 6);
        assert_eq!(frames_for(2), 4);
        assert_eq!(frames_for(3 + 1), 5);
    }

    #[test]
    fn slotfree_defer_never_stamps_and_limit_never_pushes_early() {
        let mut q = Queue::new();
        for slot in 0..=LIMIT {
            q.push(slot as u64, None, 1);
        }
        assert_eq!(q.drain(10, 7, u64::MAX), (vec![], 1, 0));
        assert_eq!(q.stamped, 0);
        q.stamp(10, 7, FRAMES, 5);
        assert!(q.drain(10, 7, u64::MAX).0.is_empty());
        // Even with fences finished, an active recording at/before `live_serial`
        // holds back the entire batch despite `> LIMIT` pressure.
        assert_eq!(q.drain(11, 8, 5), (vec![], 1, 0));
        assert_eq!(q.drain(11, 8, 6).0.len(), LIMIT + 1);
    }

    impl Queue {
        fn take_ready(
            &mut self,
            frame: u64,
            started: u64,
            finished: u64,
            live_serial: u64,
            oldest_live: u64,
        ) -> (Vec<(u64, Option<crate::descriptor::FreedBufferSlot>)>, u64, u64) {
            self.stamp(frame, started, FRAMES, live_serial);
            self.drain(frame, finished, oldest_live)
        }
    }

    fn ref_take_ready(
        q: &mut VecDeque<Waiting>,
        frame: u64,
        started: u64,
        finished: u64,
        live_serial: u64,
        oldest_live: u64,
    ) -> (Vec<(u64, Option<crate::descriptor::FreedBufferSlot>)>, u64, u64) {
        if q.is_empty() {
            return (Vec::new(), 0, 0);
        }
        let mut min_stamp = 0u64;
        let mut min_live = 0u64;
        for w in q.iter_mut() {
            if w.stamp != 0 {
                min_stamp = min_stamp.max(w.stamp);
                min_live = min_live.max(w.live_serial);
                continue;
            }
            if frame < w.frame.saturating_add(FRAMES) {
                break;
            }
            w.stamp = started.saturating_add(1).max(min_stamp);
            w.live_serial = live_serial.max(min_live);
        }
        let mut ready = Vec::new();
        let mut waited_frames = 0u64;
        while let Some(w) = q.front() {
            if w.stamp == 0 || finished < w.stamp || oldest_live <= w.live_serial {
                break;
            }
            waited_frames += frame.saturating_sub(w.frame);
            ready.push((w.slot, w.buffer));
            q.pop_front();
        }
        (ready, u64::from(q.len() > LIMIT), waited_frames)
    }

    #[test]
    fn queue_stamp_cursor_matches_full_scan_and_limit_pressure() {
        let mut fast = Queue::new();
        let mut reference: VecDeque<Waiting> = VecDeque::new();
        let mut slot = 0x1000u64;
        let mut frame = 1u64;
        let mut started = 1u64;
        let mut finished = 0u64;
        let mut live_serial = 1u64;
        let mut oldest_live = u64::MAX;

        let check_invariant = |q: &Queue, r: &VecDeque<Waiting>| {
            assert_eq!(q.entries.len(), r.len());
            assert!(q.stamped <= q.entries.len());
            for (i, (a, b)) in q.entries.iter().zip(r.iter()).enumerate() {
                assert_eq!(
                    (a.slot, a.buffer, a.frame, a.stamp, a.live_serial),
                    (b.slot, b.buffer, b.frame, b.stamp, b.live_serial)
                );
                if i < q.stamped {
                    assert_ne!(a.stamp, 0, "prefix index {i} must be stamped");
                } else {
                    assert_eq!(a.stamp, 0, "suffix index {i} must be unstamped");
                }
            }
        };

        // Steady-state frames with staggered submissions, finishes, and live serials.
        for step in 0..400u64 {
            if step % 20 == 0 {
                frame += 1;
            }
            if step % 7 == 0 {
                started += 1;
            }
            if step % 11 == 0 && finished < started {
                finished += 1;
            }
            if step % 13 == 0 {
                live_serial += 1;
                oldest_live = if step % 26 == 0 { live_serial } else { u64::MAX };
            }
            for _ in 0..5 {
                slot += 0x20;
                fast.push(slot, None, frame);
                reference.push_back(Waiting { slot, buffer: None, frame, stamp: 0, live_serial: 0 });
                let got = fast.take_ready(frame, started, finished, live_serial, oldest_live);
                let exp = ref_take_ready(&mut reference, frame, started, finished, live_serial, oldest_live);
                assert_eq!(got, exp);
                check_invariant(&fast, &reference);
            }
        }

        // Drain everything.
        frame += FRAMES + 1;
        started += 1;
        finished = started + 1;
        oldest_live = u64::MAX;
        let got = fast.take_ready(frame, started, finished, live_serial, oldest_live);
        let exp = ref_take_ready(&mut reference, frame, started, finished, live_serial, oldest_live);
        assert_eq!(got, exp);
        assert!(fast.entries.is_empty());
        assert_eq!(fast.stamped, 0);

        // Pressure leaves the entire unstamped suffix intact.
        for _ in 0..=LIMIT + 10 {
            slot += 0x20;
            fast.push(slot, None, frame);
            reference.push_back(Waiting { slot, buffer: None, frame, stamp: 0, live_serial: 0 });
        }
        let got = fast.take_ready(frame, started, finished, live_serial, oldest_live);
        let exp = ref_take_ready(&mut reference, frame, started, finished, live_serial, oldest_live);
        assert_eq!(got, exp);
        assert_eq!(got.1, 1);
        assert_eq!(fast.stamped, 0);
        check_invariant(&fast, &reference);

        // Exceed LIMIT with a mix of stamped (unfinished) and unstamped entries.
        frame += FRAMES;
        started += 10;
        let got = fast.take_ready(frame, started, finished, live_serial, oldest_live);
        let exp = ref_take_ready(&mut reference, frame, started, finished, live_serial, oldest_live);
        assert_eq!(got, exp);
        assert_eq!(fast.stamped, LIMIT + 11);
        for _ in 0..5 {
            slot += 0x20;
            fast.push(slot, None, frame);
            reference.push_back(Waiting { slot, buffer: None, frame, stamp: 0, live_serial: 0 });
        }
        let got = fast.take_ready(frame, started, finished, live_serial, oldest_live);
        let exp = ref_take_ready(&mut reference, frame, started, finished, live_serial, oldest_live);
        assert_eq!(got, exp);
        assert_eq!(got.1, 1);
        assert_eq!(fast.stamped, LIMIT + 11);
        check_invariant(&fast, &reference);
    }

    #[test]
    fn slotfree_delayed_recording_spanning_stamp_holds_back_drain_until_live_end() {
        use crate::descriptor::{FreedBufferSlot, stage};

        let _serial = stage::LIVE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut q = Queue::new();
        let target = FreedBufferSlot { heap_gen: 7, index: 42, slot_gen: 1 };
        let slot = 0x2000u64;

        // A delayed direct-index recording begins before the slot is stamped.
        let mut delayed = stage::Live::default();
        let delayed_serial = delayed.begin();
        assert_ne!(delayed_serial, 0);

        // Slot freed at frame 1; stamped at frame 1 + FRAMES with started = 20.
        q.push(slot, Some(target), 1);
        let (live_serial, oldest_live) = stage::live_window();
        assert!(oldest_live <= delayed_serial);
        assert!(live_serial >= delayed_serial);
        q.stamp(1 + FRAMES, 20, FRAMES, live_serial);
        assert_eq!(q.stamped, 1);

        // Even after submitted fences complete (finished = 25 >= stamp 21),
        // the delayed recording spanning stamp holds back drain without blocking.
        let (_, oldest_live) = stage::live_window();
        let (ready, _, _) = q.drain(10, 25, oldest_live);
        assert!(ready.is_empty(), "delayed recording must hold back drain until Live::end");
        assert_eq!(q.entries.len(), 1);

        // Ending the delayed recording allows drain to proceed immediately.
        delayed.end();
        let (_, oldest_live) = stage::live_window();
        assert!(oldest_live > live_serial);
        let (ready, _, _) = q.drain(10, 25, oldest_live);
        assert_eq!(ready, vec![(slot, Some(target))]);
        assert!(q.entries.is_empty());

        // Immediate reuse after drain with a new slot generation, testing the
        // reverse order: Live::end finishes first, while GPU fence still lags
        // (e.g. slower graphics or compute submission).
        let target2 = FreedBufferSlot { heap_gen: 7, index: 42, slot_gen: 2 };
        let mut recording2 = stage::Live::default();
        recording2.begin();
        q.push(slot, Some(target2), 11);
        let (live_serial2, _) = stage::live_window();
        q.stamp(11 + FRAMES, 30, FRAMES, live_serial2);
        recording2.end();
        // Live recording ended, but fence 31 has not completed yet (finished = 30).
        let (_, oldest_live2) = stage::live_window();
        assert!(q.drain(16, 30, oldest_live2).0.is_empty());
        // A brand-new recording started strictly AFTER stamp does NOT block
        // draining the already-stamped entry once fence 31 completes.
        let mut newer = stage::Live::default();
        let newer_serial = newer.begin();
        assert!(newer_serial > live_serial2);
        let (_, oldest_live3) = stage::live_window();
        assert_eq!(q.drain(16, 31, oldest_live3).0, vec![(slot, Some(target2))]);
        newer.end();
    }

    #[test]
    fn paused_defer_interleaving_cannot_drain_slot_covered_by_newer_live_list() {
        use crate::descriptor::{FreedBufferSlot, stage};
        use std::sync::atomic::Ordering::SeqCst;

        let _serial = stage::LIVE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());

        // Save and restore global QUEUE/HAS_WAITING/PUSH so this test is isolated.
        struct QueueGuard {
            prev_queue: Queue,
            prev_has: bool,
            prev_push: usize,
        }
        impl Drop for QueueGuard {
            fn drop(&mut self) {
                PUSH.store(self.prev_push, SeqCst);
                let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                *q = std::mem::replace(&mut self.prev_queue, Queue::new());
                HAS_WAITING.store(self.prev_has, SeqCst);
            }
        }
        let _guard = {
            let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            let prev_queue = std::mem::replace(&mut *q, Queue::new());
            let prev_has = HAS_WAITING.swap(false, SeqCst);
            let prev_push = PUSH.swap(0, SeqCst);
            QueueGuard { prev_queue, prev_has, prev_push }
        };

        // 1. Thread A begins defer while the system is idle (`oldest_live == u64::MAX`),
        //    then stalls before locking `QUEUE`.
        let (_, idle_oldest) = stage::live_window();
        assert_eq!(idle_oldest, u64::MAX);

        // 2. Thread B opens live list `S`, records a use of slot `B`, and `B` is deferred.
        let mut live_s = stage::Live::default();
        let serial_s = live_s.begin();
        let target_b = FreedBufferSlot { heap_gen: 11, index: 99, slot_gen: 3 };
        let slot_b = 0x3000u64;
        enqueue_deferred(slot_b, Some(target_b), 1);

        // 3. Unrelated frames age `B` and stamp it with `S`'s serial; the stamped fence
        //    (`started + 1 = 41`) completes (`finished = 50`) while `S` remains open.
        {
            let (live_serial, _) = stage::live_window();
            assert!(live_serial >= serial_s);
            let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            q.stamp(1 + FRAMES, 40, FRAMES, live_serial);
            assert_eq!(q.stamped, 1);
        }

        // 4. Thread A resumes its paused `defer()` with a real dummy slot word.
        //    Because `defer()` never drains opportunistically, `B` MUST remain queued
        //    even though `B`'s fence (41) is already satisfied and Thread A originally
        //    observed `idle_oldest == u64::MAX`.
        let mut slot_a_word: u32 = 0xDEAD_BEEF;
        let slot_a = (&mut slot_a_word as *mut u32) as u64;
        defer(slot_a);
        assert_eq!(slot_a_word, 0, "defer must still clear the freed record tag word");

        {
            let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            assert_eq!(q.entries.len(), 2, "defer must not drain B while S is live");
            assert_eq!(q.entries.front().map(|w| w.slot), Some(slot_b));
            // Serialized send-path drain with a fresh live window also keeps B queued while S is live.
            let (_, oldest_live) = stage::live_window();
            assert!(oldest_live <= serial_s);
            let (ready, _, _) = q.drain(10, 50, oldest_live);
            assert!(ready.is_empty(), "B must stay queued until S ends");
        }

        // 5. Once `S` ends, the serialized drain releases `B`.
        live_s.end();
        {
            let (_, oldest_live) = stage::live_window();
            let mut q = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            let (ready, _, _) = q.drain(10, 50, oldest_live);
            assert_eq!(ready, vec![(slot_b, Some(target_b))]);
            assert_eq!(q.entries.len(), 1);
            assert_eq!(q.entries.front().map(|w| w.slot), Some(slot_a));
        }
    }

    #[test]
    #[ignore = "benchmark"]
    fn benchmark_slotfree_cursor_vs_full_scan() {
        use std::time::Instant;

        // Driven run: ~2,800 frees/frame x 3+ frames queued (~8,400 entries, first 2,800 stamped waiting on GPU finish).
        let mut fast = Queue::new();
        let mut old: VecDeque<Waiting> = VecDeque::new();
        for f in 1..=4u64 {
            for i in 0..2_800u64 {
                let s = (f << 20) + i * 32;
                fast.push(s, None, f);
                old.push_back(Waiting { slot: s, buffer: None, frame: f, stamp: 0, live_serial: 0 });
            }
        }
        // Frame 5: frame-1 entries get stamped with stamp=11 (still in flight, finished=9).
        let _ = fast.take_ready(5, 10, 9, 1, u64::MAX);
        let _ = ref_take_ready(&mut old, 5, 10, 9, 1, u64::MAX);

        let defers = 2_800u64;
        let t0 = Instant::now();
        for i in 0..defers {
            let s = (5u64 << 20) + i * 32;
            old.push_back(Waiting { slot: s, buffer: None, frame: 5, stamp: 0, live_serial: 0 });
            let (ready, _, _) = ref_take_ready(&mut old, 5, 10, 9, 1, u64::MAX);
            std::hint::black_box(ready);
        }
        let old_dt = t0.elapsed();

        let t1 = Instant::now();
        for i in 0..defers {
            let s = (5u64 << 20) + i * 32;
            fast.push(s, None, 5);
            let (ready, _, _) = fast.take_ready(5, 10, 9, 1, u64::MAX);
            std::hint::black_box(ready);
        }
        let new_dt = t1.elapsed();

        eprintln!(
            "{defers} defers in one frame (2,800 stamped + 8,400 queued): old(O(N^2) rescan)={:.3} ms -> new(O(1) cursor)={:.3} ms, speedup={:.1}x",
            old_dt.as_secs_f64() * 1e3,
            new_dt.as_secs_f64() * 1e3,
            old_dt.as_secs_f64() / new_dt.as_secs_f64(),
        );
    }
}
