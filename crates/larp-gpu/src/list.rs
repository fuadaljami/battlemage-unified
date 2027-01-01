//! Command allocators and command lists.
//!
//! The title's inlined code writes packets into a list only while its put
//! pointer is below a limit, and calls the list's method otherwise. Our
//! lists keep the pointer and every limit at zero, so every command reaches
//! the table as a call.
//!
//! Each list records onto a host command list as its methods are called
//! (decision 0007); draw state lives in `crate::draw`. Methods not
//! written yet log once with their caller, so a run lists what to do next.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::mem::offset_of;

use crate::object::{
    self, ALLOCATOR, E_FAIL, E_INVALIDARG, HRESULT, Iid, LIST, Object, S_OK, Table, This, guid,
};
use crate::queue::Written;
use crate::resource::PAGEABLE_IIDS;

const ALLOCATOR_IIDS: [Iid; 4] = [
    guid(
        0x6102dee4,
        0xaf59,
        0x4b09,
        [0xb9, 0x99, 0xb4, 0x4d, 0x73, 0xf0, 0x9b, 0x24],
    ),
    PAGEABLE_IIDS[0],
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

/// The list interfaces up to `ID3D12GraphicsCommandList6` (the table has
/// all their slots): those whose ids are the same as on PC, the console's
/// own List5 and List6 (the title asks for List6), then the
/// device child's.
const LIST_IIDS: [Iid; 10] = [
    guid(
        0x7116d91c,
        0xe7e4,
        0x47ce,
        [0xb8, 0xc6, 0xec, 0x81, 0x68, 0xf4, 0x37, 0xe5],
    ),
    guid(
        0x5b160d0f,
        0xac1b,
        0x4185,
        [0x8b, 0xa8, 0xb3, 0xae, 0x42, 0xa5, 0xa4, 0x55],
    ),
    guid(
        0x553103fb,
        0x1fe7,
        0x4557,
        [0xbb, 0x38, 0x94, 0x6d, 0x7d, 0x0e, 0x7c, 0xa7],
    ),
    guid(
        0x38c3e585,
        0xff17,
        0x412c,
        [0x91, 0x50, 0x4f, 0xc6, 0xf9, 0xd7, 0x2a, 0x28],
    ),
    guid(
        0x6fda83a7,
        0xb84c,
        0x4e38,
        [0x9a, 0xc8, 0xc7, 0xbd, 0x22, 0x01, 0x6b, 0x3d],
    ),
    guid(
        0x8754318e,
        0xd3a9,
        0x4541,
        [0x98, 0xcf, 0x64, 0x5b, 0x50, 0xdc, 0x48, 0x74],
    ),
    guid(
        0x55050859,
        0x4024,
        0x474c,
        [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74],
    ),
    guid(
        0xc3827890,
        0x4024,
        0x474c,
        [0x98, 0xcf, 0x64, 0x5b, 0x51, 0xdc, 0x48, 0x74],
    ),
    PAGEABLE_IIDS[1],
    PAGEABLE_IIDS[2],
];

#[repr(C)]
struct Allocator {
    object: Object,
    kind: u32,
}

/// The layout the title's inlined code reads.
#[repr(C)]
struct List {
    object: Object,
    kind: u32,
    /// The put pointer, then the plain, draw, API and unbiased API limits:
    /// all zero, so every inline check fails.
    put: [u64; 5],
    reserved: [u32; 64],
    /// State the inline code keeps for building packets; unused by us.
    graphics_root_headers: [u32; 128],
    compute_root_headers: [u32; 128],
    pipeline_shadow: [u32; 8],
    /// Newer titles' lists are larger: the title's state flush
    /// (title+0x32786) copies a pipeline's 32 bytes to +0x544..+0x564 and
    /// tests +0x548, so its layout runs past 0x560. Its size is unknown;
    /// this keeps our fields clear of whatever the title writes there.
    newer: [u32; 256],
    /// Ours, after the console layout: memory handed out by
    /// [`allocate_upload`], kept until the list is reset; the host list the
    /// calls record into (decision 0007), and the draw state the title set.
    uploads: std::sync::Mutex<Vec<Vec<u8>>>,
    host: Option<crate::host::HostList>,
    state: std::sync::Mutex<crate::draw::State>,
    /// The parts of the recording before `host`, in order, each closed: the
    /// list is cut at its waits for memory values ([`cut`]).
    earlier: Vec<Part>,
    /// The waits recorded before the first work of `host`: the queue stands
    /// at them before it runs `host`.
    gate: Vec<ValueWait>,
    /// A submission took the host side since the title last reset the
    /// list; then whether what it took did work besides the title's
    /// pipeline syncs (`crate::host::HostList::untouched`).
    taken: std::sync::atomic::AtomicBool,
    worked: std::sync::atomic::AtomicBool,
    /// The title's waits for earlier work (pipeline sync 0x420) recorded
    /// since its last reset ([`sync_wait`]).
    syncs: std::sync::atomic::AtomicU32,
    /// Open PIX `BeginEvent` names and overflow count currently active on this
    /// title list, kept when `pix::forward_enabled()` so host list splits
    /// (`cut` / `end_at_write`) preserve the event stack on the replacement host
    /// list and excess `EndEvent`s consume overflowed `BeginEvent`s first.
    open_events: std::sync::Mutex<OpenEvents>,
    /// Work units recorded into the current host list since its open or last
    /// length cut (`LARP_LIST_CUT`).
    cut_units: u32,
    /// The kinds of work recorded since the reset ([`note_work`]).
    work: std::sync::atomic::AtomicU8,
    /// Guest-level closed flag so duplicate `Close()` returns `E_FAIL` even
    /// when `host` is `None`. Reopened only after a successful `reset()`.
    closed: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct OpenEvents {
    names: Vec<String>,
    overflow: u32,
}

impl OpenEvents {
    fn clear(&mut self) {
        self.names.clear();
        self.overflow = 0;
    }
}

/// Only poisoned recordings whose Close failed. D3D12 cannot reset those.
/// Submitted recordings stay on the host flight line until fence retirement.
static KEPT_DROPPED: std::sync::Mutex<Vec<Idle>> = std::sync::Mutex::new(Vec::new());

/// Read-only snapshot of [`KEPT_DROPPED`] and [`IDLE`] host-list pool sizes
/// and retained GPU/upload buffer bytes for the 30 s `hostmem` summary line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct PoolStats {
    pub(crate) kept_dropped_len: usize,
    pub(crate) kept_dropped_bytes: u64,
    pub(crate) idle_len: usize,
    pub(crate) idle_retained_bytes: u64,
}

fn sum_kept_bytes(items: impl IntoIterator<Item = (u64, u64)>) -> (usize, u64) {
    items.into_iter().fold((0usize, 0u64), |(len, bytes), (scratch, indirect)| {
        (len + 1, bytes.saturating_add(scratch.saturating_add(indirect)))
    })
}

fn idle_stats(pool: &IdlePool) -> (usize, u64) {
    let idle = pool.lock().unwrap_or_else(|e| e.into_inner());
    (idle.0.len(), idle.1)
}

/// Lightweight read-only snapshot of [`KEPT_DROPPED`] `(len, retained_bytes)`
/// and the exact byte total used for [`IDLE`] admission.
pub(crate) fn pool_stats() -> PoolStats {
    let (kept_dropped_len, kept_dropped_bytes) = {
        let kept = KEPT_DROPPED.lock().unwrap_or_else(|e| e.into_inner());
        sum_kept_bytes(
            kept.iter()
                .map(|item| (item.0.scratch_kept(), item.0.indirect_capacity())),
        )
    };
    let (idle_len, idle_retained_bytes) = idle_stats(&IDLE);
    PoolStats {
        kept_dropped_len,
        kept_dropped_bytes,
        idle_len,
        idle_retained_bytes,
    }
}

// Async submissions transfer ownership to Detached, borrowed submissions
// wait before returning. Only cancelled or already retired lists reach here.
fn return_cancelled(mut host: crate::host::HostList) {
    if !host.released() || !host.is_closed() {
        crate::xess::discard_sanitize_slots(host.id());
        if let Err(error) = host.close_cancelled() {
            tracing::warn!(%error, "cannot recycle a failed command list");
            KEPT_DROPPED.lock().unwrap_or_else(|e| e.into_inner()).push(Idle(host, 0));
            return;
        }
        host.release_for_idle_collecting(&mut Default::default());
    }
    let pool = idle_pool(host.is_compute());
    Idle::released(host).admit(&mut pool.lock().unwrap_or_else(|e| e.into_inner()), true);
}

impl Drop for List {
    fn drop(&mut self) {
        crate::dlssfg::discard_recording(std::ptr::from_ref(self).cast());
        if keep_command_memory() {
            if let Some(host) = self.host.take() {
                return_cancelled(host);
            }
            for part in self.earlier.drain(..) {
                return_cancelled(part.host);
            }
        }
    }
}

/// One part of a title list cut at its waits: the waits the queue stands
/// at, then the host list that runs once they are met.
struct Part {
    waits: Vec<ValueWait>,
    host: crate::host::HostList,
}
const _: () = assert!(offset_of!(List, put) == 0x18);
const _: () = assert!(offset_of!(List, pipeline_shadow) + 32 == 0x560);

/// Kinds of work a title list recorded since its reset, for `crate::host::HostList::set_work`.
pub(crate) const W_DRAW: u8 = 1;
pub(crate) const W_BARRIER: u8 = 2;
pub(crate) const W_COPY: u8 = 4;
pub(crate) const W_QUERY: u8 = 8;
pub(crate) const W_WRITE: u8 = 16;
pub(crate) const W_OTHER: u8 = 32;

#[inline(always)]
fn note_work_bits(work: &std::sync::atomic::AtomicU8, kind: u8) {
    let cur = work.load(std::sync::atomic::Ordering::Relaxed);
    if (cur & kind) != kind {
        work.fetch_or(kind, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The title recorded work of kind `kind` into `this` (a `W_` bit).
#[inline(always)]
fn note_work(this: This, kind: u8) {
    if !this.is_null() {
        // SAFETY: the title passes one of our lists.
        note_work_bits(&unsafe { &*this.cast::<List>() }.work, kind);
    }
}

/// Runs `f` with the host list and draw state of a title list, if there
/// is a host GPU, marking the draw state dirty unless `reset` is skipping
/// a redundant clear on a recycled spare. Releases `List::state` before
/// returning `f`'s output so deferred drops (such as evicted spare bind
/// buffers) execute strictly off-lock.
#[inline]
fn with_state_raw<R>(
    this: This,
    mark_used: bool,
    f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State) -> R,
) -> Option<R> {
    let list = host_list(this)?;
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    // SAFETY: the title passes one of our lists.
    let state = unsafe { &(*this.cast::<List>()).state };
    let out = {
        let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
        if mark_used {
            guard.mark_used();
        }
        f(list, &mut guard)
    };
    #[cfg(feature = "diagnostics")]
    crate::copystat::recorded(started);
    Some(out)
}

/// Runs `f` with the host list and draw state of a title list, if there
/// is a host GPU. Marks the list as having layer work (`W_OTHER`) so
/// external layer callers (upscalers, etc.) are never folded away, and
/// charges cut units before recording so upscaler/FG work cannot push a
/// near-full host list past Intel's 64 KiB command-memory budget.
pub(crate) fn with_state(this: This, f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State)) {
    note_work(this, W_OTHER);
    maybe_cut(this, with_state_units(crate::host::is_intel()));
    state_only(this, f);
}

/// [`with_state`] for a call that only sets state (or has already noted its
/// own `W_` kind): the list's work bits are not modified here.
#[inline]
fn state_only(this: This, f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State)) {
    let _ = with_state_raw(this, true, f);
}

/// The submission of `lists` has run: each gives its descriptor tables'
/// slots back ([`crate::draw::State::tables_done`]). A list cut at waits
/// keeps them: its state goes with its last part.
pub(crate) fn tables_done(lists: &[This]) {
    for &this in lists {
        if this.is_null() {
            continue;
        }
        // SAFETY: the title passes our lists.
        let list = unsafe { &*this.cast::<List>() };
        if !waits_in(list) {
            list.state.lock().unwrap_or_else(|e| e.into_inner()).tables_done();
        }
    }
}

/// The host lists a title list was recorded into, as the addresses the
/// host knows them by: its earlier parts, then the one it records in.
#[cfg(feature = "diagnostics")]
pub(crate) fn host_parts(this: This) -> Vec<usize> {
    if this.is_null() {
        return Vec::new();
    }
    // SAFETY: the title passes one of our lists, closed: nothing records
    // into it.
    let list = unsafe { &*this.cast::<List>() };
    (list.earlier.iter().map(|p| &p.host).chain(list.host.as_ref()))
        .map(|h| h.list_raw() as usize)
        .collect()
}

/// The host list behind a title list, if there is a host GPU.
pub(crate) fn host_list<'a>(this: This) -> Option<&'a crate::host::HostList> {
    if this.is_null() {
        return None;
    }
    // SAFETY: the title passes one of our lists.
    unsafe { (*this.cast::<List>()).host.as_ref() }
}

/// Appends all host lists a closed title list was recorded into, in order:
/// its earlier parts (cut at its value writes and waits), then its current
/// one, without allocating an intermediate `Vec`.
pub(crate) fn push_host_lists_of<'a>(this: This, out: &mut Vec<&'a crate::host::HostList>) {
    if this.is_null() {
        return;
    }
    // SAFETY: the title passes one of our lists, closed: nothing records
    // into it.
    let list = unsafe { &*this.cast::<List>() };
    out.extend(list.earlier.iter().map(|p| &p.host));
    if let Some(host) = list.host.as_ref() {
        out.push(host);
    }
}

/// All the host lists a closed title list was recorded into, in order: its
/// earlier parts (cut at its value writes and waits), then its current
/// one. For a submission that runs them at once, which takes only lists
/// without waits.
pub(crate) fn host_lists_of<'a>(this: This) -> Vec<&'a crate::host::HostList> {
    let mut out = Vec::new();
    push_host_lists_of(this, &mut out);
    out
}

/// Cut units charged for [`with_recording_units`] on an RT build/copy batch:
/// scales proportionally with `jobs` and `copies` on Intel (capped at `96` so
/// one batch stays well inside `effective_cut_limit(192, true) == 168`) and
/// remains constant `16` off-Intel.
pub(crate) const fn rt_record_units(jobs: usize, copies: usize, is_intel: bool) -> u32 {
    if !is_intel {
        return 16;
    }
    let j = if jobs > u32::MAX as usize { u32::MAX } else { jobs as u32 };
    let c = if copies > u32::MAX as usize { u32::MAX } else { copies as u32 };
    let units = 16u32
        .saturating_add(4u32.saturating_mul(j))
        .saturating_add(2u32.saturating_mul(c));
    if units > 96 { 96 } else { units }
}

/// Cut units charged by [`with_state`] (upscaler / external layer dispatches):
/// `80` on Intel, `4` off-Intel. First XeSS frame measured ~25 KB of command
/// memory on B580 (80 * 340 = 27,200 B).
pub(crate) const fn with_state_units(is_intel: bool) -> u32 {
    if is_intel { 80 } else { 4 }
}

/// Runs `f` on the host list and draw state of the title's list `this`, if it is one of
/// ours (its function table is ours) and has a host list: for work of the layer's that a
/// hooked call of the title records in the middle of the list (`crate::rt`), charging
/// `units` toward [`list_cut`] before recording.
pub(crate) fn with_recording_units<R>(
    this: This,
    units: u32,
    f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State) -> R,
) -> Option<R> {
    if this.is_null() {
        return None;
    }
    // SAFETY: the title passes a command list, ours or not: an object whose first field is
    // its function table.
    let table = unsafe { this.cast::<*const ()>().read() };
    if table != LIST_FUNCTIONS.0.as_ptr().cast() && table != NEWER_LIST_FUNCTIONS.0.as_ptr().cast() {
        return None;
    }
    note_work(this, W_OTHER);
    // Charge RT build/copy recordings toward `LARP_LIST_CUT` so they cannot push
    // a near-full host list past Intel's 64 KiB command-memory budget.
    maybe_cut(this, units);
    // SAFETY: one of our lists, by its table.
    let list = unsafe { &*this.cast::<List>() };
    let host = list.host.as_ref()?;
    host.leave_mesh();
    let mut state = list.state.lock().unwrap_or_else(|e| e.into_inner());
    state.mark_used();
    Some(f(host, &mut state))
}

/// Runs `f` on the host list and draw state of the title's list `this`, if it is one of
/// ours (its function table is ours) and has a host list: for work of the layer's that a
/// hooked call of the title records in the middle of the list (`crate::rt`).
pub(crate) fn with_recording<R>(
    this: This,
    f: impl FnOnce(&crate::host::HostList, &mut crate::draw::State) -> R,
) -> Option<R> {
    with_recording_units(this, 16, f)
}

/// The host side of a submitted list, taken from it: a queue that waits
/// for a fence runs it later, and the title may reset the list meanwhile.
/// With it go the upload memory and the dynamic descriptor slots its
/// commands name, kept until it has run.
pub(crate) struct Detached {
    host: crate::host::HostList,
    _uploads: Vec<Vec<u8>>,
    /// The recording's draw state; none with an earlier part of a list cut
    /// at waits (the state goes with the list's last part).
    _state: Option<crate::draw::State>,
}

impl Detached {
    pub(crate) fn host(&self) -> &crate::host::HostList {
        &self.host
    }

    /// True on the final host-list part of a detached title list (the part
    /// carrying its draw state and dynamic descriptor slots); false on earlier
    /// cut fragments (`LARP_LIST_CUT`, wait cuts, or value-write cuts).
    pub(crate) fn has_draw_state(&self) -> bool {
        self._state.is_some()
    }
}

/// A closed host and its charge to IDLE (zero for KEPT_DROPPED).
struct Idle(crate::host::HostList, u64);

impl Idle {
    fn released(mut host: crate::host::HostList) -> Self {
        let bytes = host.idle_bytes();
        Self(host, bytes)
    }

    fn admit(self, idle: &mut (Vec<Idle>, u64), keep_all: bool) {
        if keep_all || (idle.0.len() < IDLE_MOST.0 && self.1 <= IDLE_MOST.1.saturating_sub(idle.1)) {
            idle.1 += self.1;
            idle.0.push(self);
        } else {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::HostListsOver, 1);
        }
    }
}

// SAFETY: D3D12 objects are free-threaded, and an idle list is touched by
// nobody until it is taken out again.
unsafe impl Send for Idle {}

type IdlePool = std::sync::Mutex<(Vec<Idle>, u64)>;

/// Host lists that have run, given back (`crate::host::HostList::release`:
/// closed, holding no allocator): the host side of a list a queue held, or
/// of a part of a list cut at a wait, is taken from the title's list at its
/// submission, and the title's list needs another. Each was made new and
/// thrown away after its run: a hundred a frame in gameplay, each two
/// command allocators and two lists, and for four in ten a budget and an
/// argument buffer (one run: "104 host lists made 21.2 ms" a frame, and the
/// graphics kernel's time to free them).
static IDLE: IdlePool = std::sync::Mutex::new((Vec::new(), 0));
static IDLE_COMPUTE: IdlePool = std::sync::Mutex::new((Vec::new(), 0));

/// The most host lists kept idle, and the most buffer bytes they may keep
/// between them (a list keeps no scratch chunks over a reset). The count is
/// above what a frame's flights hold at once, not a budget: a list dropped
/// here is made again at the next need, with its prelude's list and its
/// budget and argument buffers, and on Microsoft's runtime each
/// of those is an allocation of the graphics kernel's own, mapped into the
/// card's address space and unmapped again (one run, native Windows, at
/// 128: 45 host lists made a frame, 250 allocations a second, the card
/// running packets 8% of the time; under vkd3d-proton they are pieces of
/// larger allocations and 7 lists a frame were made).
const IDLE_MOST: (usize, u64) = (1024, 256 << 20);

/// Whether host command lists and their command memory are never released
/// (`LARP_COMMAND_MEMORY`, default `keep` on an Intel card under Windows,
/// `crate::host::is_intel`, `release` on every other host). By MaxiMaster3557's
/// cnf-larp-arc-b580 (`ed0a635e`), on Intel Arc Battlemage (`32.0.101.9175`) releasing
/// command lists or allocators that recorded title draws causes `0x8000...` GPU page
/// faults in other running lists (#2246).
pub(crate) fn keep_command_memory() -> bool {
    static KEEP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *KEEP.get_or_init(|| {
        let keep = match std::env::var("LARP_COMMAND_MEMORY").ok().as_deref().map(str::trim) {
            Some("release" | "0" | "off") => false,
            Some("keep" | "1" | "on") => true,
            _ => crate::host::is_intel(),
        };
        if keep {
            tracing::warn!(
                "host lists and their command allocators are never released on this card: an Intel Arc card loses its device once command memory the title's draws were recorded into is released (LARP_COMMAND_MEMORY=release: as on other cards)"
            );
        }
        keep
    })
}

const INTEL_LIST_CUT_MAX: u32 = 192;
const INTEL_ALCHEMIST_LIST_CUT: u32 = 512;
const INTEL_BUDGET_BYTES: u64 = 65_536;
const ESTIMATED_BYTES_PER_UNIT: u64 = 340;
const INTEL_REPLAY_OVERHEAD: u32 = 8;
const BARRIER_MAX_UNITS: u32 = 64;

fn default_list_cut(is_intel: bool, is_xe_hpg: bool) -> u32 {
    if is_intel && !is_xe_hpg {
        INTEL_LIST_CUT_MAX
    } else if is_intel && is_xe_hpg {
        INTEL_ALCHEMIST_LIST_CUT
    } else {
        0
    }
}

fn list_cut_for(asked: Option<&str>, is_intel: bool, is_xe_hpg: bool) -> u32 {
    let clamp_intel = is_intel && !is_xe_hpg;
    let default = default_list_cut(is_intel, is_xe_hpg);
    match asked.map(str::trim) {
        Some(v) => match v.parse::<u32>() {
            Ok(asked) if clamp_intel && asked > INTEL_LIST_CUT_MAX => INTEL_LIST_CUT_MAX,
            Ok(asked) => asked,
            Err(_) => default,
        },
        None => default,
    }
}

#[cfg(test)]
std::thread_local! {
    static TEST_LIST_CUT: std::cell::Cell<Option<u32>> = const { std::cell::Cell::new(None) };
}

/// Work-unit cap per host list (`LARP_LIST_CUT`, default `192` on Intel Arc Battlemage
/// Xe2 and Meteor Lake UMA under Windows (`is_intel && !is_xe_hpg`), `512` on discrete
/// Intel Arc Alchemist Xe-HPG (`0x56xx`), `0` = no cut on every other host) so no
/// Battlemage host list / allocator runs past the first 64 KiB piece of its command
/// memory (the fork's `ed0a635e`, as [`keep_command_memory`]). On Battlemage, an explicit
/// override above `192` is clamped down to `192` (`0` still disables; malformed values fall
/// back to the host default). With 0, [`maybe_cut`] returns at once: a title's list is
/// recorded into the host lists it was before.
fn list_cut() -> u32 {
    #[cfg(test)]
    if let Some(override_units) = TEST_LIST_CUT.with(std::cell::Cell::get) {
        return override_units;
    }
    static UNITS: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *UNITS.get_or_init(|| {
        let is_intel = crate::host::is_intel();
        let is_xe_hpg = crate::host::is_intel_xe_hpg();
        let raw = std::env::var("LARP_LIST_CUT").ok();
        let units = list_cut_for(raw.as_deref(), is_intel, is_xe_hpg);
        if let Some(ref asked) = raw {
            let trimmed = asked.trim();
            if trimmed.parse::<u32>().is_err() {
                tracing::warn!(
                    asked = %asked,
                    fallback = units,
                    "ignoring invalid LARP_LIST_CUT value; falling back to host default"
                );
            } else if units == 0 && is_intel && !is_xe_hpg {
                tracing::warn!(
                    "LARP_LIST_CUT=0 disables command-list cutting on Intel Battlemage/UMA (diagnostic override only; may trigger 64 KiB command-memory GPU page faults)"
                );
            }
        }
        if units > 0 {
            let eff = effective_cut_limit(units, is_intel);
            tracing::warn!(
                units,
                eff,
                mesh = list_cut_mesh(),
                kept = crate::mesh_rest::kept_units(),
                "title lists are cut into host lists of this many units (4 a draw, `mesh` a mesh dispatch, `kept` a kept mesh draw, 1 a title call), so that none runs past the first piece of its command memory (LARP_LIST_CUT=0: not; LARP_LIST_CUT_MESH / LARP_LIST_CUT_MESH_KEPT)"
            );
        }
        units
    })
}

/// Clamps a single mesh/kept draw charge against the active Intel cut budget so
/// `replay_overhead_units(true) + single_op < effective_cut_limit(limit, true)`.
/// Leaves non-Intel and disabled (`limit == 0`) charges unchanged.
fn budget_clamped_mesh_units(raw: u32, limit: u32, is_intel: bool) -> u32 {
    if !is_intel || limit == 0 {
        return raw;
    }
    let eff = effective_cut_limit(limit, is_intel);
    let max_single_op = eff.saturating_sub(replay_overhead_units(is_intel) + 1).max(4);
    raw.min(max_single_op)
}

fn list_cut_mesh_for(asked: Option<&str>) -> u32 {
    asked
        .and_then(|v| v.trim().parse::<u32>().ok())
        .map_or(16, |n| n.clamp(4, 256))
}

/// Units charged for a mesh dispatch / indirect mesh draw under [`list_cut`]
/// (`LARP_LIST_CUT_MESH`, default `16`, clamped `4..=256`).
fn list_cut_mesh() -> u32 {
    static UNITS: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *UNITS.get_or_init(|| list_cut_mesh_for(std::env::var("LARP_LIST_CUT_MESH").ok().as_deref()))
}

static LONG_CUTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn effective_cut_limit(limit: u32, is_intel: bool) -> u32 {
    if limit == 0 {
        return 0;
    }
    if is_intel {
        let margin = (limit / 8).max(1).min(limit.saturating_sub(1));
        limit - margin
    } else {
        limit
    }
}

fn replay_overhead_units(is_intel: bool) -> u32 {
    if is_intel { INTEL_REPLAY_OVERHEAD } else { 0 }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CutDecision {
    Keep(u32),
    Cut { next_units: u32 },
}

fn decide_cut(current_units: u32, add_units: u32, limit: u32, is_intel: bool) -> CutDecision {
    let eff = effective_cut_limit(limit, is_intel);
    if eff == 0 {
        return CutDecision::Keep(current_units);
    }
    let next = current_units.saturating_add(add_units);
    if next < eff {
        CutDecision::Keep(next)
    } else {
        CutDecision::Cut {
            next_units: replay_overhead_units(is_intel).saturating_add(add_units),
        }
    }
}

fn decide_cut_before_mesh(current_units: u32, mesh_units: u32, limit: u32, is_intel: bool) -> Option<u32> {
    let eff = effective_cut_limit(limit, is_intel);
    if eff > 0 && current_units.saturating_add(mesh_units) >= eff {
        Some(replay_overhead_units(is_intel))
    } else {
        None
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ImmediateStateOp {
    Topology,
    Viewports,
    Scissors,
    BlendFactor,
    StencilRef,
    DepthBounds,
    Targets,
    SyncWait,
    CopyMemory,
}

/// Units of a copy, clear, resolve, or viewport/copy-memory state write.
/// Measured on B580 (driver 32.0.101.9261, donor probe): copy 1,024 B,
/// clear 1,110 B, viewport 1,456 B.
pub(crate) const fn copy_units(is_intel: bool) -> u32 {
    if is_intel { 5 } else { 1 }
}

fn immediate_state_units(op: ImmediateStateOp, is_intel: bool) -> u32 {
    if !is_intel {
        return 0;
    }
    match op {
        ImmediateStateOp::Topology
        | ImmediateStateOp::Scissors
        | ImmediateStateOp::BlendFactor
        | ImmediateStateOp::StencilRef
        | ImmediateStateOp::DepthBounds => 1,
        ImmediateStateOp::Targets | ImmediateStateOp::SyncWait => 2,
        ImmediateStateOp::CopyMemory => copy_units(true),
        // Dearest immediate state measured on B580 (1,456 B).
        ImmediateStateOp::Viewports => copy_units(true),
    }
}

fn barrier_groups_units(group_count: u32, host_commands: u32, is_intel: bool) -> u32 {
    if group_count == 0 {
        0
    } else if !is_intel {
        1
    } else {
        host_commands.min(BARRIER_MAX_UNITS)
    }
}

fn copy_resource_units(bracketed_textures: u32, is_intel: bool) -> u32 {
    let copy = copy_units(is_intel);
    if bracketed_textures == 0 {
        copy
    } else {
        // 1 CopyResource + 2 Barrier calls (pre/post bracket).
        let per_call = barrier_groups_units(1, bracketed_textures, is_intel);
        copy.saturating_add(per_call.saturating_mul(2))
    }
}

fn legacy_barrier_units(count: u32, is_intel: bool) -> u32 {
    if !is_intel {
        1
    } else {
        count.clamp(1, BARRIER_MAX_UNITS)
    }
}

fn begin_query_units(is_intel: bool) -> u32 {
    if is_intel { 2 } else { 1 }
}

#[inline]
fn maybe_cut_state(this: This, op: ImmediateStateOp) {
    let units = immediate_state_units(op, crate::host::is_intel());
    if units > 0 {
        maybe_cut(this, units);
    }
}

#[inline]
const fn setter_dedup_enabled_for(is_intel: bool) -> bool {
    is_intel
}

#[inline]
fn setter_dedup_enabled() -> bool {
    setter_dedup_enabled_for(crate::host::is_intel())
}

const DEDUP_KINDS: usize = 7;
static DEDUP_SKIPPED: [std::sync::atomic::AtomicU64; DEDUP_KINDS] =
    [const { std::sync::atomic::AtomicU64::new(0) }; DEDUP_KINDS];
static ZERO_WORK_SKIPPED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

#[inline(always)]
fn record_zero_work_skip() {
    ZERO_WORK_SKIPPED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

fn dedup_slot(op: ImmediateStateOp) -> Option<usize> {
    match op {
        ImmediateStateOp::Topology => Some(0),
        ImmediateStateOp::Viewports => Some(1),
        ImmediateStateOp::Scissors => Some(2),
        ImmediateStateOp::BlendFactor => Some(3),
        ImmediateStateOp::StencilRef => Some(4),
        ImmediateStateOp::DepthBounds => Some(5),
        ImmediateStateOp::Targets => Some(6),
        ImmediateStateOp::SyncWait | ImmediateStateOp::CopyMemory => None,
    }
}

fn record_dedup_skip(op: ImmediateStateOp) {
    if let Some(slot) = dedup_slot(op) {
        DEDUP_SKIPPED[slot].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Checks whether an immediate fixed-function state call matches what is
/// already live on the active host list (Intel only); if so, skips both
/// `cut_units` charging and DX12 command emission. Otherwise charges
/// `cut_units` (cutting onto a fresh list with replay first if needed) and
/// emits the new state.
fn record_immediate_state(
    this: This,
    op: ImmediateStateOp,
    charge: bool,
    matches_host: impl FnOnce(&crate::host::HostList, &mut crate::draw::State) -> bool,
    emit: impl FnOnce(&crate::host::HostList, &mut crate::draw::State),
) {
    if this.is_null() {
        return;
    }
    // SAFETY: the title passes one of our lists; a list is recorded by one
    // thread at a time and is not submitted while it records.
    let list = unsafe { &mut *this.cast_mut().cast::<List>() };
    if list.host.is_none() {
        return;
    }
    #[cfg(feature = "diagnostics")]
    let started = std::time::Instant::now();
    let is_intel = crate::host::is_intel();
    let units = if charge {
        immediate_state_units(op, is_intel)
    } else {
        0
    };
    let limit = if units > 0 { list_cut() } else { 0 };
    {
        let Some(host) = list.host.as_ref() else {
            return;
        };
        let mut state = list.state.lock().unwrap_or_else(|e| e.into_inner());
        state.mark_used();
        if matches_host(host, &mut state) {
            record_dedup_skip(op);
            #[cfg(feature = "diagnostics")]
            crate::copystat::recorded(started);
            return;
        }
        if limit == 0 {
            emit(host, &mut state);
            #[cfg(feature = "diagnostics")]
            crate::copystat::recorded(started);
            return;
        }
        match decide_cut(list.cut_units, units, limit, is_intel) {
            CutDecision::Keep(next) => {
                list.cut_units = next;
                emit(host, &mut state);
                #[cfg(feature = "diagnostics")]
                crate::copystat::recorded(started);
                return;
            }
            CutDecision::Cut { .. } => {
                // Drop `state` lock before `cut_long_list` locks `list.state` to replay prior state.
            }
        }
    }
    cut_long_list(list, units);
    if let Some(host) = list.host.as_ref() {
        let mut state = list.state.lock().unwrap_or_else(|e| e.into_inner());
        state.mark_used();
        emit(host, &mut state);
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::recorded(started);
}

const HIST_BUCKETS: usize = 8;
static CUT_HIST: [std::sync::atomic::AtomicU64; HIST_BUCKETS] =
    [const { std::sync::atomic::AtomicU64::new(0) }; HIST_BUCKETS];
static CUT_CLOSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CUT_SPLITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CUT_SUM_UNITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static CUT_MAX_UNITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static CUT_PEAK_UNITS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
static CUT_OVERSHOOTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn histogram_bucket(units: u32) -> usize {
    match units {
        0 => 0,
        1..=32 => 1,
        33..=64 => 2,
        65..=96 => 3,
        97..=128 => 4,
        129..=168 => 5,
        169..=192 => 6,
        _ => 7,
    }
}

fn record_closed_list(units: u32, was_split: bool) {
    use std::sync::atomic::Ordering::Relaxed;
    let limit = list_cut();
    if limit == 0 {
        return;
    }
    if units > limit {
        let hits = CUT_OVERSHOOTS.fetch_add(1, Relaxed) + 1;
        if hits.is_power_of_two() {
            tracing::warn!(
                units,
                limit,
                was_split,
                overshoots = hits,
                "command list closed above LARP_LIST_CUT budget (e.g. after a failed fresh-list acquisition)"
            );
        }
    }
    CUT_HIST[histogram_bucket(units)].fetch_add(1, Relaxed);
    let closed = CUT_CLOSED.fetch_add(1, Relaxed) + 1;
    if was_split {
        CUT_SPLITS.fetch_add(1, Relaxed);
    }
    CUT_SUM_UNITS.fetch_add(u64::from(units), Relaxed);
    CUT_MAX_UNITS.fetch_max(units, Relaxed);
    CUT_PEAK_UNITS.fetch_max(units, Relaxed);

    if closed & 0xFFF == 0 && !crate::cardzones::times() {
        static LAST_REPORT: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
        let should_emit = {
            let mut last = LAST_REPORT.lock().unwrap_or_else(|e| e.into_inner());
            let now = std::time::Instant::now();
            match *last {
                None => {
                    *last = Some(now);
                    true
                }
                Some(prev) if now.duration_since(prev) >= std::time::Duration::from_secs(30) => {
                    *last = Some(now);
                    true
                }
                _ => false,
            }
        };
        if should_emit {
            report_cut_stats();
        }
    }
}

pub(crate) fn report_cut_stats() {
    use std::sync::atomic::Ordering::Relaxed;
    let closed = CUT_CLOSED.swap(0, Relaxed);
    if closed == 0 {
        return;
    }
    let splits = CUT_SPLITS.swap(0, Relaxed);
    let sum = CUT_SUM_UNITS.swap(0, Relaxed);
    let max_u = CUT_MAX_UNITS.swap(0, Relaxed);
    let peak_u = CUT_PEAK_UNITS.load(Relaxed);
    let hist: [u64; HIST_BUCKETS] = std::array::from_fn(|i| CUT_HIST[i].swap(0, Relaxed));
    let dedup: [u64; DEDUP_KINDS] = std::array::from_fn(|i| DEDUP_SKIPPED[i].swap(0, Relaxed));
    let dedup_total: u64 = dedup.iter().sum();
    let zero_work = ZERO_WORK_SKIPPED.swap(0, Relaxed);

    let limit = list_cut();
    let eff = effective_cut_limit(limit, crate::host::is_intel());
    let avg = sum as f64 / closed as f64;
    let max_bytes = u64::from(max_u) * ESTIMATED_BYTES_PER_UNIT;
    let peak_bytes = u64::from(peak_u) * ESTIMATED_BYTES_PER_UNIT;
    let pct = max_bytes as f64 * 100.0 / INTEL_BUDGET_BYTES as f64;
    tracing::info!(
        "list cut_units (limit={limit}, eff={eff}, budget={INTEL_BUDGET_BYTES}B): closed={closed} splits={splits} avg={avg:.1} max={max_u} (est {max_bytes}B/{INTEL_BUDGET_BYTES}B, {pct:.1}%) peak={peak_u} (est {peak_bytes}B) hist[0:{} 1-32:{} 33-64:{} 65-96:{} 97-128:{} 129-168:{} 169-192:{} >192:{}] dedup_skipped={dedup_total} (topo={} vp={} sc={} blend={} st={} db={} rt={}) zero_work_skipped={zero_work}",
        hist[0],
        hist[1],
        hist[2],
        hist[3],
        hist[4],
        hist[5],
        hist[6],
        hist[7],
        dedup[0],
        dedup[1],
        dedup[2],
        dedup[3],
        dedup[4],
        dedup[5],
        dedup[6],
    );
}

/// Preserves the still-open host list's accumulated unit cost when acquiring a
/// fresh host list fails, so subsequent calls keep retrying the cut on the next
/// boundary instead of zeroing `cut_units` and silently overfilling past 64 KiB.
fn cut_units_after_failed_fresh_list(current_units: u32, after_units: u32) -> u32 {
    current_units.saturating_add(after_units)
}

/// Splits `list` onto a fresh host list, replaying draw state and handing over
/// open queries and PIX scopes, then sets `list.cut_units` for the next
/// recording (`after_units` plus any Intel replay preamble overhead).
fn cut_long_list(list: &mut List, after_units: u32) {
    let Some(current) = list.host.as_ref() else {
        return;
    };
    // untouched() ignores global barriers. On Intel a run of buffer-only
    // calls must actually cut instead of just resetting its accumulated cost.
    let budgeted_barriers = list.cut_units != 0
        && list.work.load(std::sync::atomic::Ordering::Relaxed) & W_BARRIER != 0
        && crate::host::is_intel();
    if !budgeted_barriers && current.untouched() {
        list.cut_units = after_units;
        return;
    }
    let Some(fresh) = fresh_list_of(list.kind) else {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!("command lists: no host list for cutting a long list (said once)");
        });
        list.cut_units = cut_units_after_failed_fresh_list(list.cut_units, after_units);
        return;
    };
    let open = crate::query::hand_over(current);
    record_closed_list(list.cut_units, true);
    current.set_work(list.work.load(std::sync::atomic::Ordering::Relaxed) | W_OTHER);
    current.close();
    current.carry_entries_to(&fresh);
    let total = LONG_CUTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
    if total <= 4 || total.is_power_of_two() {
        tracing::info!(
            parts = list.earlier.len() + 2,
            "a long list is cut into host lists (LARP_LIST_CUT), since the start: {total}"
        );
    }
    if let Some(done) = list.host.replace(fresh) {
        let waits = std::mem::take(&mut list.gate);
        list.earlier.push(Part { waits, host: done });
    }
    let mut next_units = after_units;
    if let Some(host) = list.host.as_ref() {
        list.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replay(host);
        crate::query::take_over(host, open);
        replay_open_pix_if(list, host, crate::pix::forward_enabled());
        next_units = replay_overhead_units(crate::host::is_intel()).saturating_add(after_units);
    }
    list.cut_units = next_units;
}

/// Cuts title list `this` onto a fresh host list when recording `units` more
/// work would reach [`list_cut`] (with Intel safety margin), keeping each host
/// list (and its dedicated allocator under `LARP_ALLOCATOR_PER_LIST`) inside
/// the first piece of its command memory.
fn maybe_cut(this: This, units: u32) {
    charge_list(this, units, false);
}

fn charge_list(this: This, units: u32, force_cut: bool) {
    let limit = list_cut();
    if limit == 0 || this.is_null() {
        return;
    }
    // SAFETY: the title passes one of our lists; a list is recorded by one
    // thread at a time and is not submitted while it records.
    let list = unsafe { &mut *this.cast_mut().cast::<List>() };
    if force_cut {
        cut_long_list(list, units);
    } else {
        match decide_cut(list.cut_units, units, limit, crate::host::is_intel()) {
            CutDecision::Keep(next) => list.cut_units = next,
            CutDecision::Cut { .. } => cut_long_list(list, units),
        }
    }
}

const fn mesh_pre_cut_probe_units(kept_probe: bool, kept_units: u32, mesh_units: u32) -> u32 {
    if kept_probe {
        if kept_units < mesh_units { kept_units } else { mesh_units }
    } else {
        mesh_units
    }
}

/// Returns whether [`maybe_cut_before_mesh`] must lock `list.state` to check
/// `would_keep_mesh(host)`.
///
/// The actual probe is `mesh_units` or `min(kept_units, mesh_units)`, both
/// `<= max(mesh_units, kept_units)`. When `cut_units.saturating_add(max)` is
/// strictly below `effective_cut_limit` (or cutting is disabled), neither
/// branch can cut and the state lock can be skipped. Equality (`== eff`)
/// returns `true` so the locked check decides whether a kept draw stays.
fn maybe_cut_before_mesh_needs_state_lock(
    cut_units: u32,
    mesh_units: u32,
    kept_units: u32,
    limit: u32,
    is_intel: bool,
) -> bool {
    decide_cut_before_mesh(cut_units, mesh_units.max(kept_units), limit, is_intel).is_some()
}

/// Before a mesh dispatch or indirect mesh draw: cuts onto a fresh host list if the
/// upcoming draw would reach [`list_cut`] (with Intel safety margin). Probes with
/// `kept_units()` when the upcoming draw will keep the currently bound mesh pipeline
/// and graphics root signature (`State::would_keep_mesh`), and falls back to full
/// `list_cut_mesh()` on any pipeline/root/heap switch or ambiguity so a switch never
/// overshoots `effective_cut_limit`. Actual units are charged after the draw via
/// [`maybe_cut_mesh`].
fn maybe_cut_before_mesh(this: This) {
    let limit = list_cut();
    if limit == 0 || this.is_null() {
        return;
    }
    // SAFETY: the title passes one of our lists; single-threaded recording.
    let list = unsafe { &mut *this.cast_mut().cast::<List>() };
    let is_intel = crate::host::is_intel();
    let mesh_units = budget_clamped_mesh_units(list_cut_mesh(), limit, is_intel);
    let kept_units = budget_clamped_mesh_units(crate::mesh_rest::kept_units(), limit, is_intel);
    if !maybe_cut_before_mesh_needs_state_lock(list.cut_units, mesh_units, kept_units, limit, is_intel) {
        return;
    }
    let kept_probe = list.host.as_ref().is_some_and(|host| {
        let state = list.state.lock().unwrap_or_else(|e| e.into_inner());
        state.would_keep_mesh(host)
    });
    let probe_units = mesh_pre_cut_probe_units(kept_probe, kept_units, mesh_units);
    if decide_cut_before_mesh(list.cut_units, probe_units, limit, is_intel).is_some() {
        cut_long_list(list, 0);
    }
}

/// Charges a recorded mesh draw toward [`list_cut`]: `kept_units()` when the
/// draw kept the pipeline bound before it (`LARP_MESH_RUN`), else `list_cut_mesh()`.
fn maybe_cut_mesh(this: This, kept: bool) {
    let limit = list_cut();
    if limit == 0 || this.is_null() {
        return;
    }
    // SAFETY: the title passes one of our lists; single-threaded recording.
    let list = unsafe { &mut *this.cast_mut().cast::<List>() };
    let is_intel = crate::host::is_intel();
    let mesh_units = budget_clamped_mesh_units(list_cut_mesh(), limit, is_intel);
    let units = if kept {
        budget_clamped_mesh_units(crate::mesh_rest::kept_units(), limit, is_intel).min(mesh_units)
    } else {
        mesh_units
    };
    list.cut_units = list.cut_units.saturating_add(units);
}

/// Draw states of lists that have run, cleared (`State::clear`), for the
/// title's lists whose state goes with their submission ([`detach`]): a
/// state taken new there grew its vectors and maps again in every
/// recording. At most [`IDLE_MOST`]'s count of them.
static SPARE_STATES: std::sync::Mutex<Vec<crate::draw::State>> = std::sync::Mutex::new(Vec::new());

/// A cleared draw state ([`SPARE_STATES`]), or a new one.
fn spare_state() -> crate::draw::State {
    SPARE_STATES.lock().unwrap_or_else(|e| e.into_inner()).pop().unwrap_or_default()
}

/// Direct and compute lists return to separate pools.
fn idle_pool(compute: bool) -> &'static IdlePool {
    if compute { &IDLE_COMPUTE } else { &IDLE }
}

#[test]
fn released_spares_return_to_their_own_pool() {
    assert!(std::ptr::eq(idle_pool(true), &IDLE_COMPUTE));
    assert!(std::ptr::eq(idle_pool(false), &IDLE));
}

fn idle_list_of(kind: u32, may_wait: bool) -> Option<crate::host::HostList> {
    let pool = idle_pool(crate::queues::alloc_kind_for_title(kind) == crate::allocators::COMPUTE);
    // take_idle returns before the wait, releasing the pool guard. Recording
    // cuts and detach_parts enter before taking any resource locks. Locked
    // submissions preflight separately, before Host::send_late.
    take_idle(pool).or_else(|| {
        if may_wait && crate::pileup::list_wait(|| !pool.lock().unwrap_or_else(|e| e.into_inner()).0.is_empty()) {
            take_idle(pool)
        } else {
            None
        }
    })
}

pub(crate) fn wait_before_submit(lists: &[This]) {
    if !crate::pileup::GUARD.waiting() {
        return;
    }
    if let Some(host) = lists.iter().find_map(|&this| host_list(this)) {
        let pool = idle_pool(host.is_compute());
        crate::pileup::list_wait(|| !pool.lock().unwrap_or_else(|e| e.into_inner()).0.is_empty());
    }
}

fn take_idle(pool: &IdlePool) -> Option<crate::host::HostList> {
    let mut idle = pool.lock().unwrap_or_else(|e| e.into_inner());
    let Idle(list, bytes) = idle.0.pop()?;
    idle.1 -= bytes;
    Some(list)
}

/// A host list open for recording on one of this thread's allocators (for
/// the part after a cut): one that has run, or a new one.
fn fresh_list_of(kind: u32) -> Option<crate::host::HostList> {
    match idle_list_of(kind, true) {
        Some(list) => {
            list.open();
            Some(list)
        }
        None => crate::host::host().and_then(|h| {
            let alloc_kind = crate::queues::alloc_kind_for_title(kind);
            let mut list = h.new_list_of(alloc_kind).ok()?;
            list.mark_title();
            Some(list)
        }),
    }
}

/// A closed host list on no allocator, for a title list whose host side a
/// submission takes: the title's next call on its list is a reset, which
/// opens it on the thread that records ([`reset`]). One that has run, or a
/// new one.
fn spare_list_of(kind: u32, may_wait: bool) -> Option<crate::host::HostList> {
    idle_list_of(kind, may_wait).or_else(|| {
        crate::host::host().and_then(|h| {
            let alloc_kind = crate::queues::alloc_kind_for_title(kind);
            let mut list = h.new_closed_list_of(alloc_kind).ok()?;
            list.mark_title();
            Some(list)
        })
    })
}

/// The host sides of lists whose submission has run (submissions are
/// waited for; `ran` names the ones it ran, by their place in `lists`):
/// what they held is let go, as before, and the host lists are given back
/// (their allocators with them) and kept for [`fresh_list`] and
/// [`spare_list`].
pub(crate) fn recycle(lists: Vec<Detached>, ran: &[usize]) {
    let mut evicted = crate::host::RecycledBindBuffers::default();
    recycle_into(lists, ran, &mut evicted);
    drop(evicted);
}

/// Fast path for every detached list having run in duplicate-free order.
fn all_ran_in_order(count: usize, ran: &[usize]) -> bool {
    count >= 8 && ran.len() == count && ran.iter().copied().eq(0..count)
}

#[cfg(test)]
#[test]
fn recycle_identity_fast_path_preserves_exact_membership() {
    for count in [0, 1, 7, 8, 9, 32, 127, 128, 129, 256] {
        let identity: Vec<_> = (0..count).collect();
        assert_eq!(all_ran_in_order(count, &identity), count >= 8);
        let mut cases = vec![identity.clone(), Vec::new(), vec![usize::MAX], vec![0; count]];
        let mut reverse = identity.clone();
        reverse.reverse();
        cases.push(reverse);
        for at in 0..count {
            let mut gap = identity.clone();
            gap.remove(at);
            cases.push(gap.clone());
            gap.push(usize::MAX);
            cases.push(gap);
            let mut duplicate = identity.clone();
            duplicate.insert(at, at);
            cases.push(duplicate);
        }
        for ran in cases {
            for keep_all in [false, true] {
                let all_ran = keep_all || all_ran_in_order(count, &ran);
                for i in 0..count {
                    assert_eq!(
                        all_ran || ran.get(i) == Some(&i) || ran.contains(&i),
                        keep_all || ran.contains(&i)
                    );
                }
            }
        }
    }
}

/// [`recycle`] collecting evicted bind buffers into caller-owned `evicted`
/// (declared strictly outside any outer mutex) so COM resources drop off-lock
/// even on unwind.
pub(crate) fn recycle_into(
    lists: Vec<Detached>,
    ran: &[usize],
    evicted: &mut crate::host::RecycledBindBuffers,
) {
    let keep_all = keep_command_memory();
    let reuse = crate::perf_flags::opt_list_reuse();
    if lists.iter().any(|d| d.host.alloc_kind() == crate::allocators::COMPUTE) {
        let all_in_order = all_ran_in_order(lists.len(), ran);
        let mut direct = Vec::new();
        let mut direct_ran = Vec::new();
        let mut compute = Vec::new();
        let mut compute_ran = Vec::new();
        for (i, d) in lists.into_iter().enumerate() {
            let was_ran = all_in_order || ran.get(i) == Some(&i) || ran.contains(&i);
            if d.host.alloc_kind() == crate::allocators::COMPUTE {
                let idx = compute.len();
                compute.push(d);
                if was_ran {
                    compute_ran.push(idx);
                }
            } else {
                let idx = direct.len();
                direct.push(d);
                if was_ran {
                    direct_ran.push(idx);
                }
            }
        }
        if !direct.is_empty() {
            recycle_into_pool(&IDLE, direct, &direct_ran, keep_all, reuse, evicted);
        }
        if !compute.is_empty() {
            recycle_into_pool(&IDLE_COMPUTE, compute, &compute_ran, keep_all, reuse, evicted);
        }
        return;
    }
    recycle_into_pool(&IDLE, lists, ran, keep_all, reuse, evicted);
}

fn recycle_into_pool(
    pool: &IdlePool,
    lists: Vec<Detached>,
    ran: &[usize],
    keep_all: bool,
    reuse: bool,
    evicted: &mut crate::host::RecycledBindBuffers,
) {
    let all_in_order = all_ran_in_order(lists.len(), ran);
    // Detached owns closed recordings. Entries absent from the order
    // never ran, while all others have passed the relay's fence check.
    let landed = |i: usize, mut host: crate::host::HostList, evicted: &mut crate::host::RecycledBindBuffers| {
        if !all_in_order && ran.get(i) != Some(&i) && !ran.contains(&i) {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::HostListsNotRun, 1);
            if !keep_all {
                return None;
            }
            crate::xess::discard_sanitize_slots(host.id());
        }
        host.release_for_idle_collecting(evicted);
        Some(Idle::released(host))
    };
    if reuse {
        let mut states = Vec::with_capacity(lists.len());
        let mut to_idle = Vec::with_capacity(lists.len());
        let idle_len = pool.lock().unwrap_or_else(|e| e.into_inner()).0.len();
        let mut projected = idle_len;
        for (i, Detached { host, _uploads, _state }) in lists.into_iter().enumerate() {
            if let Some(mut state) = _state {
                state.clear_for_recycle();
                states.push(state);
            }
            drop(_uploads);
            if !keep_all && projected >= IDLE_MOST.0 {
                #[cfg(feature = "diagnostics")]
                crate::copystat::add(crate::copystat::C::HostListsOver, 1);
                continue;
            }
            if let Some(item) = landed(i, host, evicted) {
                to_idle.push(item);
                projected += 1;
            }
        }
        if !states.is_empty() {
            let mut spare = SPARE_STATES.lock().unwrap_or_else(|e| e.into_inner());
            for state in states {
                if spare.len() < IDLE_MOST.0 {
                    spare.push(state);
                } else {
                    break;
                }
            }
        }
        if !to_idle.is_empty() {
            let mut idle = pool.lock().unwrap_or_else(|e| e.into_inner());
            for item in to_idle {
                item.admit(&mut idle, keep_all);
            }
        }
        return;
    }
    for (i, Detached { host, _uploads, _state }) in lists.into_iter().enumerate() {
        // The descriptor slots and the upload memory its commands named
        // (the state cleared as dropping it did, and kept for another).
        if let Some(mut state) = _state {
            state.clear_for_recycle();
            let mut spare = SPARE_STATES.lock().unwrap_or_else(|e| e.into_inner());
            if spare.len() < IDLE_MOST.0 {
                spare.push(state);
            }
        }
        drop(_uploads);
        if !keep_all && pool.lock().unwrap_or_else(|e| e.into_inner()).0.len() >= IDLE_MOST.0 {
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::HostListsOver, 1);
            continue;
        }
        if let Some(item) = landed(i, host, evicted) {
            let mut idle = pool.lock().unwrap_or_else(|e| e.into_inner());
            item.admit(&mut idle, keep_all);
        }
    }
}

/// A wait for a memory value recorded into list `this`: the list is cut
/// there (`crate::queue`). On the console the queue runs the
/// list up to the wait, stands there until the value is in memory, and
/// runs on; the list's bottom-of-pipe writes before the wait are done by
/// then, and other queues may be waiting for exactly those. So the
/// recording is cut here: the host list so far is closed and kept as a
/// part of its own ([`Part`]), the title's calls record into a new host
/// list from here on, and the wait stands before that one. A submission
/// then gives the queue the parts in order ([`detach_parts`]).
///
/// A wait before any work (the first call after a reset, or a wait right
/// after another) cuts nothing: it joins the waits before the current
/// host list.
///
/// The host list after a wait begins with no barrier: what another queue
/// wrote before the value, ordered on the console by the signal and the
/// wait alone, ran in an earlier `ExecuteCommandLists` call, whose
/// completion orders it (`crate::barriers`, the module header).
///
/// A bottom-of-pipe value write that a queue may wait for ends its host
/// list too ([`end_at_write`]), so that a waiter goes behind what was
/// recorded before the write and nothing after it.
fn cut(this: This, wait: ValueWait) {
    // SAFETY: if non-null, `this` is one of our lists.
    let kind = if this.is_null() { 0 } else { unsafe { (*this.cast::<List>()).kind } };
    cut_with(this, wait, crate::pix::forward_enabled(), || fresh_list_of(kind));
}

fn cut_with(
    this: This,
    wait: ValueWait,
    forward_pix: bool,
    make_fresh: impl FnOnce() -> Option<crate::host::HostList>,
) {
    waited_at(&wait);
    if this.is_null() {
        return;
    }
    // SAFETY: the title passes one of our lists; a list is recorded by one
    // thread at a time and is not submitted while it records.
    let list = unsafe { &mut *this.cast_mut().cast::<List>() };
    let Some(current) = list.host.as_ref() else {
        return;
    };
    if current.untouched() {
        list.gate.push(wait);
        return;
    }
    let Some(fresh) = make_fresh() else {
        // shortcut: without a new host list the wait stands before the part
        // it was recorded in.
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| tracing::warn!("command lists: no host list for the part after a wait; the wait moves to the part's start (said once)"));
        list.gate.push(wait);
        return;
    };
    // The title's queries open here go on in the next part.
    let open = crate::query::hand_over(current);
    record_closed_list(list.cut_units, false);
    current.set_work(list.work.load(std::sync::atomic::Ordering::Relaxed) | W_OTHER);
    current.close();
    current.carry_entries_to(&fresh);
    static CUTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if CUTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4 {
        tracing::debug!(parts = list.earlier.len() + 2, "command lists: a list is cut at a wait for a memory value");
    }
    if let Some(done) = list.host.replace(fresh) {
        let waits = std::mem::replace(&mut list.gate, vec![wait]);
        list.earlier.push(Part { waits, host: done });
    }
    list.cut_units = replay_overhead_units(crate::host::is_intel());
    // What the title set so far, on the new host list.
    if let Some(host) = list.host.as_ref() {
        list.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replay(host);
        crate::query::take_over(host, open);
        replay_open_pix_if(list, host, forward_pix);
    }
}

/// The memory value waits have named, as the 8-byte words they read: a
/// bottom-of-pipe value write into one of them ends its host list
/// ([`end_at_write`]). The title waits for values in slots it keeps for
/// the purpose and writes them every frame (its cross-queue fences), so a
/// slot is named by the first frame's waits; a write into a slot no wait
/// has named yet counts when its flight has run, later than its place,
/// never earlier.
static WAITED: std::sync::Mutex<Option<std::collections::HashSet<u64>>> = std::sync::Mutex::new(None);

/// Notes the memory `wait` reads ([`WAITED`]).
fn waited_at(wait: &ValueWait) {
    let (address, bytes) = wait.place();
    if address == 0 {
        return;
    }
    let mut waited = WAITED.lock().unwrap_or_else(|e| e.into_inner());
    let words = waited.get_or_insert_with(Default::default);
    for word in (address as u64 & !7..address as u64 + bytes as u64).step_by(8) {
        words.insert(word);
    }
}

/// Whether a value wait has named any of the `bytes` at `address`
/// ([`WAITED`]).
fn waited(address: u64, bytes: usize) -> bool {
    let waited = WAITED.lock().unwrap_or_else(|e| e.into_inner());
    let Some(words) = waited.as_ref() else {
        return false;
    };
    (address & !7..address + bytes as u64).step_by(8).any(|word| words.contains(&word))
}

/// A bottom-of-pipe value write into memory a value wait has named
/// ([`WAITED`]), recorded into list `this`: on the console it is made when
/// the work recorded before it in the queue has run, and a queue waiting
/// for it goes on from there, while the work recorded after it runs on.
/// So the host list so far takes the write as its last thing, is closed
/// and kept as a part of its own ([`Part`], with no wait before the part
/// after it), and the title's calls record into a new host list from here
/// on, which takes what the title set so far, as at a wait ([`cut`]). The
/// submission sends the lists in groups, a fence signal behind each list
/// that ends at such a write (`crate::host::Host::submit`), and a queue
/// waiting for the value goes behind that signal.
///
/// With nothing recorded since a part that ended at a write, and no wait
/// between, the write joins that part: nothing lies between the two
/// places. Without a new host list the write stays in the host list it was
/// recorded in and counts when that one has run (said once, counted).
fn end_at_write(this: This, address: u64, what: Written, bytes: usize) {
    // SAFETY: if non-null, `this` is one of our lists.
    let kind = if this.is_null() { 0 } else { unsafe { (*this.cast::<List>()).kind } };
    end_at_write_with(
        this,
        address,
        what,
        bytes,
        crate::pix::forward_enabled(),
        || fresh_list_of(kind),
    );
}

fn end_at_write_with(
    this: This,
    address: u64,
    what: Written,
    bytes: usize,
    forward_pix: bool,
    make_fresh: impl FnOnce() -> Option<crate::host::HostList>,
) {
    use crate::queues::{WRITE_ENDED, WRITE_JOINED, WRITE_NO_LIST, write};
    // SAFETY: the title passes one of our lists; a list is recorded by one
    // thread at a time and is not submitted while it records.
    let list = unsafe { &mut *this.cast_mut().cast::<List>() };
    let Some(current) = list.host.as_ref() else {
        return;
    };
    if list.gate.is_empty()
        && current.untouched()
        && let Some(last) = list.earlier.last()
        && last.host.ends_at_write()
    {
        defer_write_on(&last.host, address, what, bytes);
        write(WRITE_JOINED);
        return;
    }
    defer_write_on(current, address, what, bytes);
    let Some(fresh) = make_fresh() else {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!(
                "command lists: no host list for the part after a bottom-of-pipe write; it counts when its list has run \
                 (said once)"
            )
        });
        write(WRITE_NO_LIST);
        return;
    };
    // The title's queries open here go on in the next part.
    let open = crate::query::hand_over(current);
    record_closed_list(list.cut_units, false);
    current.end_at_write();
    current.set_work(list.work.load(std::sync::atomic::Ordering::Relaxed) | W_OTHER);
    current.close();
    current.carry_entries_to(&fresh);
    static ENDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if ENDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4 {
        tracing::debug!(
            parts = list.earlier.len() + 2,
            address = format_args!("{address:#x}"),
            "command lists: a host list ends at a bottom-of-pipe write a queue may wait for"
        );
    }
    if let Some(done) = list.host.replace(fresh) {
        let waits = std::mem::take(&mut list.gate);
        list.earlier.push(Part { waits, host: done });
    }
    list.cut_units = replay_overhead_units(crate::host::is_intel());
    // What the title set so far, on the new host list.
    if let Some(host) = list.host.as_ref() {
        list.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replay(host);
        crate::query::take_over(host, open);
        replay_open_pix_if(list, host, forward_pix);
    }
    write(WRITE_ENDED);
}

/// Whether title list `list` recorded a wait for a memory value: then a
/// submission gives it to its queue part by part ([`detach_parts`]).
fn waits_in(list: &List) -> bool {
    !list.gate.is_empty() || list.earlier.iter().any(|p| !p.waits.is_empty())
}

/// Whether list `this` recorded a wait for a memory value (with waits cut
/// into lists).
pub(crate) fn cut_list(this: This) -> bool {
    if this.is_null() {
        return false;
    }
    // SAFETY: one of our lists, closed and submitted: nothing records
    // into it.
    waits_in(unsafe { &*this.cast::<List>() })
}

/// What a queue is given for submitted lists that were cut at their waits:
/// the waits it stands at, the host lists it runs once they are met, and
/// the order those run in.
pub(crate) type Parts = Vec<(Vec<ValueWait>, Vec<Detached>, Vec<usize>)>;

/// Takes the host sides of the submitted `lists`, part by part ([`cut`]),
/// and leaves each list a closed host list for its next reset, as
/// [`detach`] does. What comes back is in the order the queue runs it: a
/// new entry starts at every part that has waits; host lists without
/// waits join the entry before them. The list's upload memory and draw
/// state (its dynamic descriptor slots) go with its last part, which runs
/// last.
/// shortcut: a list the submission names a second time runs again only if
/// it has no wait and its host lists are in the entry being filled;
/// otherwise the second naming is dropped (logged once).
pub(crate) fn detach_parts(lists: &[This]) -> Parts {
    let mut parts: Parts = vec![(Vec::new(), Vec::new(), Vec::new())];
    // The lists taken: where its host lists are (entry, places), or none
    // for a list with a wait.
    let mut seen: Vec<(This, Option<(usize, Vec<usize>)>)> = Vec::new();
    for &this in lists {
        if this.is_null() {
            continue;
        }
        if let Some((_, at)) = seen.iter().find(|(t, _)| *t == this) {
            match at {
                Some((entry, places)) if entry + 1 == parts.len() => parts[*entry].2.extend_from_slice(places),
                _ => {
                    static ONCE: std::sync::Once = std::sync::Once::new();
                    ONCE.call_once(|| {
                        tracing::warn!(
                            "command lists: a list named twice by a submission that waits for memory values runs once \
                             (said once)"
                        )
                    });
                }
            }
            continue;
        }
        // SAFETY: one of our lists, closed and submitted: read kind before taking spare.
        let kind = unsafe { (*this.cast::<List>()).kind };
        let Some(fresh) = spare_list_of(kind, true) else {
            continue;
        };
        // SAFETY: one of our lists, closed and submitted: nothing records
        // into it until the title resets it.
        let list = unsafe { &mut *this.cast_mut().cast::<List>() };
        let Some(host) = list.host.replace(fresh) else {
            continue;
        };
        taking(list, list.earlier.first().map_or(&host, |part| &part.host));
        let earlier = std::mem::take(&mut list.earlier);
        let gate = std::mem::take(&mut list.gate);
        list.cut_units = 0;
        let uploads = std::mem::take(&mut *list.uploads.lock().unwrap_or_else(|e| e.into_inner()));
        let spare = spare_state();
        let state = std::mem::replace(&mut *list.state.lock().unwrap_or_else(|e| e.into_inner()), spare);
        let single = gate.is_empty() && earlier.iter().all(|part| part.waits.is_empty());
        let mut pieces: Vec<(Vec<ValueWait>, Detached)> = earlier
            .into_iter()
            .map(|part| {
                (
                    part.waits,
                    Detached {
                        host: part.host,
                        _uploads: Vec::new(),
                        _state: None,
                    },
                )
            })
            .collect();
        pieces.push((
            gate,
            Detached {
                host,
                _uploads: uploads,
                _state: Some(state),
            },
        ));
        let mut places = Vec::new();
        for (waits, detached) in pieces {
            if !waits.is_empty() {
                parts.push((waits, Vec::new(), Vec::new()));
            }
            let entry = parts.len() - 1;
            let (_, taken, order) = &mut parts[entry];
            let place = taken.len();
            order.push(place);
            taken.push(detached);
            places.push(place);
        }
        seen.push((this, single.then(|| (parts.len() - 1, places))));
    }
    // (The first entry is empty if the first list begins with a wait.)
    parts.retain(|(_, taken, _)| !taken.is_empty());
    parts
}

/// A submission takes `host`, the first host list of title list `list`:
/// it is told what the title's list holds that the host lists do not show
/// ([`crate::host::Repeat`]). A list submitted again with no reset since
/// (the title's setup lists, recorded once) has a host side given back by
/// then, holding nothing (it is not run): what its first submission ran is
/// not run again, but its pipeline syncs are ([`crate::host::Host`]'s
/// submission).
fn taking(list: &List, host: &crate::host::HostList) {
    use std::sync::atomic::Ordering::Relaxed;
    let again = list.taken.swap(true, Relaxed);
    if !again {
        list.worked.store(!host.untouched(), Relaxed);
    }
    host.mark(crate::host::Repeat {
        syncs: list.syncs.load(Relaxed) > 0,
        again,
        worked: again && list.worked.load(Relaxed),
    });
}

/// Takes the host sides of submitted lists without waits for memory values
/// (each once, however often the submission names it) and leaves each list
/// a closed host list for its next reset ([`spare_list`]): what was taken,
/// and which of them run in what order. A list cut at its bottom-of-pipe
/// writes ([`end_at_write`]) gives its parts in order, its upload memory and
/// draw state going with the last.
pub(crate) fn detach(lists: &[This]) -> (Vec<Detached>, Vec<usize>) {
    let mut taken: Vec<Detached> = Vec::new();
    // The lists taken, with the places of their host lists in `taken`.
    let mut seen: Vec<(This, Vec<usize>)> = Vec::new();
    let mut order = Vec::new();
    for &this in lists {
        if this.is_null() {
            continue;
        }
        if let Some((_, places)) = seen.iter().find(|(t, _)| *t == this) {
            order.extend_from_slice(places);
            continue;
        }
        // SAFETY: one of our lists, closed and submitted: read kind before taking spare.
        let kind = unsafe { (*this.cast::<List>()).kind };
        let Some(fresh) = spare_list_of(kind, false) else {
            continue;
        };
        // SAFETY: one of our lists, closed and submitted: nothing records
        // into it until the title resets it.
        let list = unsafe { &mut *this.cast_mut().cast::<List>() };
        let Some(host) = list.host.replace(fresh) else {
            continue;
        };
        taking(list, list.earlier.first().map_or(&host, |part| &part.host));
        let earlier = std::mem::take(&mut list.earlier);
        list.cut_units = 0;
        let uploads = std::mem::take(&mut *list.uploads.lock().unwrap_or_else(|e| e.into_inner()));
        let spare = spare_state();
        let state = std::mem::replace(&mut *list.state.lock().unwrap_or_else(|e| e.into_inner()), spare);
        let mut places = Vec::with_capacity(earlier.len() + 1);
        for part in earlier {
            places.push(taken.len());
            taken.push(Detached {
                host: part.host,
                _uploads: Vec::new(),
                _state: None,
            });
        }
        places.push(taken.len());
        taken.push(Detached {
            host,
            _uploads: uploads,
            _state: Some(state),
        });
        order.extend_from_slice(&places);
        seen.push((this, places));
    }
    (taken, order)
}

pub(crate) extern "system" fn create_allocator(
    _: This,
    kind: u32,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    let allocator = Box::new(Allocator {
        object: Object::new(&ALLOCATOR_FUNCTIONS),
        kind,
    });
    object::hand_out(ALLOCATOR, allocator, iid, &ALLOCATOR_IIDS, out)
}

/// Lists start open, as in D3D12.
pub(crate) extern "system" fn create_list(
    _: This,
    _nodes: u32,
    kind: u32,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    new_list(kind, allocator, pipeline, iid, out)
}

/// The console's list creation: type, flags, node mask and barrier batch
/// size in a description.
#[repr(C)]
#[derive(Debug)]
pub(crate) struct ListDesc {
    kind: u32,
    flags: u32,
    nodes: u32,
    barrier_batch: u32,
}

pub(crate) extern "system" fn create_list_x(
    _: This,
    desc: *const ListDesc,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    // SAFETY: the title passes a description (null is tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    tracing::debug!(?desc, "command lists: console command list made");
    new_list(desc.kind, allocator, pipeline, iid, out)
}

/// `pipeline` is the list's initial pipeline (null: none), bound until the
/// title sets another, as after a reset.
fn new_list(
    kind: u32,
    allocator: This,
    pipeline: This,
    iid: *const Iid,
    out: *mut This,
) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    tracing::debug!(kind, "command lists: made");
    let list = Box::new(List {
        object: if crate::device::newer() {
            Object::new(&NEWER_LIST_FUNCTIONS)
        } else {
            Object::new(&LIST_FUNCTIONS)
        },
        kind,
        put: [0; 5],
        reserved: [0; 64],
        graphics_root_headers: [0; 128],
        compute_root_headers: [0; 128],
        pipeline_shadow: [0; 8],
        newer: [0; 256],
        uploads: Default::default(),
        host: crate::host::host().and_then(|h| {
            // Reuse on title creation too, otherwise create/drop loops grow
            // the keep pool even at constant concurrent list count.
            if keep_command_memory() {
                if let Some(list) = idle_list_of(kind, false) {
                    list.open();
                    return Some(list);
                }
            }
            match h.new_list_of(crate::queues::alloc_kind_for_title(kind)) {
                Ok(mut list) => {
                    list.mark_title();
                    Some(list)
                }
                Err(e) => {
                    tracing::warn!(error = %e, "command lists: no host command list");
                    None
                }
            }
        }),
        state: {
            let mut state = crate::draw::State::default();
            state.set_pipeline(pipeline);
            std::sync::Mutex::new(state)
        },
        earlier: Vec::new(),
        gate: Vec::new(),
        taken: std::sync::atomic::AtomicBool::new(false),
        worked: std::sync::atomic::AtomicBool::new(false),
        syncs: std::sync::atomic::AtomicU32::new(0),
        open_events: std::sync::Mutex::new(OpenEvents::default()),
        cut_units: 0,
        work: std::sync::atomic::AtomicU8::new(0),
        closed: std::sync::atomic::AtomicBool::new(false),
    });
    object::hand_out(LIST, list, iid, &LIST_IIDS, out)
}

extern "system" fn allocator_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    let found = object::is(iid, &ALLOCATOR_IIDS).then_some(this);
    object::answer(ALLOCATOR, iid, found, out)
}
extern "system" fn allocator_release(this: This) -> u32 {
    object::release_boxed::<Allocator>(this)
}
/// Nothing is recorded, so there is nothing to free.
extern "system" fn allocator_reset(_: This) -> HRESULT {
    S_OK
}

extern "system" fn list_query(this: This, iid: *const Iid, out: *mut This) -> HRESULT {
    object::answer(LIST, iid, object::is(iid, &LIST_IIDS).then_some(this), out)
}
extern "system" fn list_release(this: This) -> u32 {
    object::release_boxed::<List>(this)
}
extern "system" fn list_type(this: This) -> u32 {
    // SAFETY: `this` is one of our lists.
    unsafe { (*this.cast::<List>()).kind }
}
extern "system" fn close(this: This) -> HRESULT {
    let _zone = larp_tracy::zone!("list: close");
    if !this.is_null() {
        // SAFETY: the title passes one of our lists, not recording concurrently.
        let list = unsafe { &*this.cast::<List>() };
        if let Some(host) = list.host.as_ref() {
            if !host.claim_close() {
                return E_FAIL;
            }
            list.closed.store(true, std::sync::atomic::Ordering::Release);
            let work = list.work.load(std::sync::atomic::Ordering::Relaxed);
            // A title list with cut parts (`!earlier.is_empty()`) must never be folded away.
            host.set_work(if list.earlier.is_empty() { work } else { work | W_OTHER });
            if !host.untouched() || list.cut_units > 0 {
                record_closed_list(list.cut_units, false);
            }
            crate::descriptor::host::clear_list_memo(std::ptr::from_ref(host) as usize);
            host.close_claimed();
        } else if list.closed.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return E_FAIL;
        }
    }
    S_OK
}
extern "system" fn reset(this: This, allocator: This, pipeline: This) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    if !this.is_null() {
        // SAFETY: the title passes one of our lists, not recording concurrently.
        let list = unsafe { &*this.cast::<List>() };
        if let Some(host) = list.host.as_ref() {
            if !host.can_reopen() {
                return E_FAIL;
            }
        }
    }
    larp_tracy::title_thread_name("title: records lists");
    let _zone = larp_tracy::zone!("list: reset");
    crate::dlssfg::discard_recording(this);
    // Every submission of the list has run (submissions are waited for).
    // SAFETY: the title passes one of our lists.
    let uploads = unsafe { &(*this.cast::<List>()).uploads };
    uploads.lock().unwrap_or_else(|e| e.into_inner()).clear();
    // The parts of a recording that was cut and never submitted go with it
    // (a submission takes the parts it runs).
    {
        // SAFETY: the title passes one of our lists, and neither records
        // into it nor submits it during its reset.
        let list = unsafe { &mut *this.cast_mut().cast::<List>() };
        if !list.earlier.is_empty() && keep_command_memory() {
            for part in list.earlier.drain(..) {
                return_cancelled(part.host);
            }
        } else {
            list.earlier.clear();
        }
        list.gate.clear();
        list.taken.store(false, std::sync::atomic::Ordering::Relaxed);
        list.worked.store(false, std::sync::atomic::Ordering::Relaxed);
        list.syncs.store(0, std::sync::atomic::Ordering::Relaxed);
        list.work.store(0, std::sync::atomic::Ordering::Relaxed);
        list.open_events
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        list.cut_units = 0;
    }
    let mut evicted = crate::host::RecycledBindBuffers::default();
    let _ = with_state_raw(this, false, |host, state| {
        crate::descriptor::host::clear_list_memo(std::ptr::from_ref(host) as usize);
        host.reset(&mut evicted);
        crate::cardzones::own(host, crate::cardzones::START);
        state.reset(pipeline);
    });
    drop(evicted);
    if !this.is_null() {
        // SAFETY: the title passes one of our lists, not recording concurrently.
        let list = unsafe { &*this.cast::<List>() };
        list.closed.store(false, std::sync::atomic::Ordering::Release);
    }
    S_OK
}

/// A resource barrier as titles pass it: type, flags, then a resource and
/// either a subresource and two states (transition) or a second resource
/// (aliasing). The same layout as the host's.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Barrier {
    kind: u32,
    flags: u32,
    first: This,
    second: u64,
    last: u64,
}

/// The barrier on host resources, or `None` if it names a resource the host
/// GPU does not have (buffers so far), or is a transition of a texture:
/// recorded here as the texture barrier it stands for
/// (`crate::barriers::title_transition`).
fn host_barrier(list: &crate::host::HostList, b: &Barrier) -> Option<Barrier> {
    use windows::core::Interface;
    // A title texture's host texture is named by enhanced barriers alone
    // (`crate::barriers`): a legacy barrier that names one names no
    // resource on the host, which is every resource. A texture of the
    // layer's own (an object at a loaded handle) is named as it is.
    let host = |r: This| -> Option<This> {
        let (copy, _) = crate::resource::host_side(r)?;
        Some(if copy.rest().is_some() { copy.texture.as_raw().cast_const().cast() } else { std::ptr::null() })
    };
    match b.kind {
        0 => {
            // A split barrier's first half: its second half transitions.
            const BEGIN_ONLY: u32 = 1;
            if b.flags & BEGIN_ONLY != 0 {
                return None;
            }
            if crate::resource::host_side(b.first).is_some() {
                let (subresource, before) = (b.second as u32, (b.second >> 32) as u32);
                crate::barriers::title_transition(list, b.first as usize, subresource, before, b.last as u32);
            }
            None
        }
        1 => Some(Barrier {
            first: if b.first.is_null() {
                b.first
            } else {
                host(b.first)?
            },
            second: if b.second == 0 {
                0
            } else {
                host(b.second as This)? as u64
            },
            ..*b
        }),
        2 => Some(Barrier {
            first: if b.first.is_null() {
                b.first
            } else {
                // A depth texture's unordered access is its colour twin's
                // (the host gives the depth texture none): the barrier is
                // on the texture shaders write, one of the layer's own.
                match crate::resource::twin_resource(b.first) {
                    Some(twin) => twin.as_raw().cast_const().cast(),
                    None => host(b.first)?,
                }
            },
            ..*b
        }),
        _ => None,
    }
}

/// An unordered access barrier on every resource: earlier shader writes
/// finish before later work reads or writes.
const UAV_BARRIER: Barrier = Barrier {
    kind: 2,
    flags: 0,
    first: std::ptr::null(),
    second: 0,
    last: 0,
};

/// Returns the console's barrier "actions" (none).
extern "system" fn barrier(this: This, count: u32, barriers: *const Barrier) -> u32 {
    note_work(this, W_BARRIER);
    let _zone = larp_tracy::zone_fine!("list: barrier");
    maybe_cut(this, legacy_barrier_units(count, crate::host::is_intel()));
    if let Some(list) = host_list(this)
        && !barriers.is_null()
    {
        list.leave_mesh();
        // SAFETY: the title passes `count` barriers.
        let barriers = unsafe { std::slice::from_raw_parts(barriers, count as usize) };
        let mut host: Vec<Barrier> = barriers
            .iter()
            .filter_map(|b| host_barrier(list, b))
            .collect();
        // Buffers have host copies, not resources the barrier can name:
        // a barrier on one waits for every shader write before it.
        if barriers.iter().any(|b| {
            b.kind != 1 && !b.first.is_null() && crate::resource::buffer_bytes(b.first).is_some()
        }) {
            host.push(UAV_BARRIER);
            #[cfg(feature = "diagnostics")]
            crate::copystat::add(crate::copystat::C::WaitsForBuffers, 1);
        }
        if !host.is_empty() {
            list.noted_barrier();
            #[cfg(feature = "diagnostics")]
            crate::barriers::other_barrier(list);
            use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_BARRIER;
            const _: () = assert!(size_of::<Barrier>() == size_of::<D3D12_RESOURCE_BARRIER>());
            // SAFETY: the same layout; borrowed resource pointers, never
            // released through this slice.
            let host = unsafe {
                std::slice::from_raw_parts(
                    host.as_ptr().cast::<D3D12_RESOURCE_BARRIER>(),
                    host.len(),
                )
            };
            // SAFETY: an open list and live resources.
            unsafe { list.list().ResourceBarrier(host) };
        }
    }
    0
}

/// A command of the title's about to be recorded into the list uses
/// title texture `resource` in a way that needs legacy state `state`
/// (`crate::host::HostList::uses`): nothing for a resource with no host
/// texture.
#[cfg_attr(feature = "diagnostics", track_caller)]
pub(crate) fn uses(list: &crate::host::HostList, resource: This, state: u32) {
    if let Some((copy, _)) = crate::resource::host_side(resource) {
        list.uses(resource, &copy, state);
    }
}

const COPY_DEST: u32 = 0x400;
const COPY_SOURCE: u32 = 0x800;

/// `len` bytes at `offset` of a title buffer, if they are inside it.
fn buffer_range(buffer: This, offset: u64, len: u64) -> Option<*mut u8> {
    let (data, size) = crate::resource::buffer_bytes(buffer)?;
    let end = offset.checked_add(len)?;
    if end > size {
        tracing::warn!(offset, len, size, "copies: a range reaches outside its buffer");
        return None;
    }
    // SAFETY: inside the buffer, checked above.
    Some(unsafe { data.add(offset as usize) })
}

/// A GPU copy of the title's, `len` bytes from title address `src` to
/// `dst`, of which a side is memory the GPU owns
/// (`crate::regions::owned`), or whose source lies in a buffer object of
/// `crate::bufobj`'s class: recorded where the list stands, on the card,
/// from the source's host copy into the destination's. A side the GPU does
/// not own is handled as a shader's read or write of its copy: the source
/// brought up to date from title memory before the lists, the destination
/// declared written and put back into title memory after the submission. A
/// buffer object's copy holds the object's bytes as they were at the
/// recording (its first use uploads them; `tex_cmd_copy`'s staging buffer
/// is released right after the copy is recorded). False otherwise: the copy
/// is done in title memory at submission, as before.
fn copy_owned(list: &crate::host::HostList, dst: u64, src: u64, len: u64) -> bool {
    let n = len as usize;
    // A buffer object of the class as the destination leaves it first: the
    // copy then finds its mirrored copy.
    crate::bufobj::destination(dst as usize, n);
    // The fed heap (`crate::heapfeed`) as either side: its card buffer holds
    // what the card wrote there, and a copy into it made in title memory
    // would not reach it.
    // A piece (`crate::pieces`) as either side: its bytes are on the card
    // only.
    let owned_side = crate::regions::owned(dst as usize, n)
        || crate::regions::owned(src as usize, n)
        || crate::heapfeed::holds(dst, len)
        || crate::heapfeed::holds(src, len)
        || crate::pieces::holds(dst, len)
        || crate::pieces::holds(src, len);
    if len == 0 || !(owned_side || crate::bufobj::in_one(src as usize, n)) {
        // Partly over a taken buffer (`crate::wcheap`): made in title
        // memory, whose bytes there are not the GPU's (counted).
        if len > 0 && (crate::regions::touches_taken(dst as usize, n) || crate::regions::touches_taken(src as usize, n)) {
            crate::regions::refused(crate::regions::Refused::CopyPart, dst as usize, n);
        }
        return false;
    }
    let (Some(from), Some(to), Some(host)) =
        (crate::shadow::find(src, len), crate::shadow::find(dst, len), crate::host::host())
    else {
        // Only a buffer object's source: done in title memory, which holds
        // its bytes.
        if !owned_side {
            return false;
        }
        crate::regions::refused(crate::regions::Refused::Copy, dst as usize, n);
        return true;
    };
    if from.left(src) < len || to.left(dst) < len {
        if !owned_side {
            return false;
        }
        crate::regions::refused(crate::regions::Refused::Copy, dst as usize, n);
        return true;
    }
    from.refresh(list, src, len, crate::askwhy::Ask::sized(crate::askwhy::Who::CopySource, len));
    to.refresh(list, dst, len, crate::askwhy::Ask::sized(crate::askwhy::Who::CopyDest, len));
    to.gpu_writes(list, dst, len);
    let (at, into) = (from.offset(src), to.offset(dst));
    #[cfg(feature = "diagnostics")]
    if owned_side {
        crate::regions::on_card(dst as usize, src as usize, n);
        list.note_op(|| format!("title copy {src:#x} -> {dst:#x} ({len:#x} bytes) on the card, memory the GPU owns"));
    } else {
        list.note_op(|| format!("title copy {src:#x} -> {dst:#x} ({len:#x} bytes) on the card, from a buffer object's copy"));
    }
    crate::barriers::wait(list, crate::barriers::Wait::CopyBefore);
    // SAFETY: an open list; the ranges lie in the live buffers (checked
    // above), which the list keeps.
    unsafe {
        if std::sync::Arc::ptr_eq(&from, &to) {
            // One buffer: through one of the list's own.
            use windows::Win32::Graphics::Direct3D12::{D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE};
            let Some(through) = host.uav_buffer(crate::hostmem::Pool::Bind, len) else {
                crate::regions::refused(crate::regions::Refused::Copy, dst as usize, n);
                return true;
            };
            let l = list.list();
            l.CopyBufferRegion(&through, 0, &from.buffer, at, len);
            l.ResourceBarrier(&[crate::host::transition(
                &through,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_COPY_SOURCE,
            )]);
            crate::barriers::wait(list, crate::barriers::Wait::CopyBetween);
            l.CopyBufferRegion(&to.buffer, into, &through, 0, len);
            list.keep(&through);
        } else {
            list.list().CopyBufferRegion(&to.buffer, into, &from.buffer, at, len);
        }
    }
    crate::barriers::wait(list, crate::barriers::Wait::CopyAfter);
    true
}

/// Buffer to buffer: both are host memory, copied at submission (on the
/// card where a side is memory the GPU owns, [`copy_owned`]).
extern "system" fn copy_buffer_region(
    this: This,
    dst: This,
    dst_offset: u64,
    src: This,
    src_offset: u64,
    len: u64,
) {
    note_work(this, W_COPY);
    let _zone = larp_tracy::zone_fine!("list: copy buffer region");
    maybe_cut(this, copy_units(crate::host::is_intel()));
    if let Some(list) = host_list(this)
        && let Some(to) = buffer_range(dst, dst_offset, len)
        && let Some(from) = buffer_range(src, src_offset, len)
    {
        list.leave_mesh();
        if !crate::rt::size_copied(list, to as usize, from as usize, len)
            && !copy_owned(list, to as u64, from as u64, len)
        {
            list.defer_copy(to, from, len as usize, crate::host::StepFrom::CopyRegion);
        }
    }
}

/// Whether one of two resources is a target in a stand-in format and the
/// other is not ([`crate::resource::target_format`]): their texels differ
/// in size, so the host cannot copy between them (logged once).
fn unlike(dst: This, src: This) -> bool {
    let unlike = crate::resource::stands_in(dst) != crate::resource::stands_in(src);
    if unlike {
        static ONCE: std::sync::Once = std::sync::Once::new();
        ONCE.call_once(|| {
            tracing::warn!(?dst, ?src, "copies: a copy between a stand-in target and title-format texels skipped (said once)")
        });
    }
    unlike
}

#[inline]
const fn depth_copy_brackets_enabled_for(is_intel: bool, enhanced_barriers_supported: bool) -> bool {
    is_intel && enhanced_barriers_supported
}

#[inline]
fn depth_copy_brackets_enabled() -> bool {
    depth_copy_brackets_enabled_for(
        crate::host::is_intel(),
        crate::host::enhanced_barriers_supported(),
    )
}

/// Resolves whether a `CopyResource` operand (`ACCESS_COPY_DEST` or
/// `ACCESS_COPY_SOURCE`) needs an Enhanced-Barrier layout bracket from
/// per-list `whole_layout_entry` observations (`earlier` cut parts + active
/// `host` list) and, for `ACCESS_COPY_SOURCE` only when no entry in this
/// title list named the texture, the texture's submitted `layouts()` fallback
/// (only when it contains a single `WHOLE` read-only layout).
///
/// Matches [`subresource_copy_bracket_layout`]:
/// - A ranged/subresource barrier in this title list (`Some(None)`) blocks
///   fallback to `submitted_layouts`.
/// - `LAYOUT_UNDEFINED` is never bracketed (avoiding a `[to -> UNDEFINED]`
///   post-copy barrier that discards written contents).
/// - `ACCESS_COPY_DEST` never falls back to stale cross-list `submitted_layouts`.
/// - Off-Intel (`depth_brackets == false`), `ACCESS_COPY_DEST` is always `None`
///   and `ACCESS_COPY_SOURCE` brackets only `LAYOUT_SHADER_RESOURCE`,
///   `LAYOUT_DIRECT_SHADER_RESOURCE`, and `LAYOUT_DEPTH_STENCIL_READ`.
fn resolve_copy_resource_bracket(
    list_entries: impl IntoIterator<Item = Option<Option<u32>>>,
    submitted_layouts: impl FnOnce() -> Vec<([u32; 6], u32)>,
    access: u32,
    depth_brackets: bool,
) -> Option<u32> {
    let mut stated: Option<Option<u32>> = None;
    for entry in list_entries {
        if entry.is_some() {
            stated = entry;
        }
    }
    match stated {
        Some(None) => None,
        Some(Some(layout)) => {
            if layout == crate::barriers::LAYOUT_UNDEFINED {
                return None;
            }
            match access {
                crate::barriers::ACCESS_COPY_DEST => (depth_brackets
                    && !crate::barriers::holds(layout, crate::barriers::ACCESS_COPY_DEST))
                .then_some(layout),
                crate::barriers::ACCESS_COPY_SOURCE => {
                    copy_resource_src_bracket(Some(layout), depth_brackets)
                }
                _ => None,
            }
        }
        None => match access {
            crate::barriers::ACCESS_COPY_DEST => None,
            crate::barriers::ACCESS_COPY_SOURCE => match submitted_layouts().as_slice() {
                [(sub, layout)]
                    if *sub == crate::barriers::WHOLE
                        && crate::barriers::is_read_layout(*layout) =>
                {
                    copy_resource_src_bracket(Some(*layout), depth_brackets)
                }
                _ => None,
            },
            _ => None,
        },
    }
}

/// Resolves the `CopyResource` Enhanced-Barrier layout bracket for `copy`
/// from barriers stated earlier in this title command list (`earlier` cut
/// parts + active `host` list) and, for `ACCESS_COPY_SOURCE` only, a single
/// `WHOLE` read-only `copy.layouts()` fallback.
fn title_list_copy_resource_bracket(
    this: This,
    copy: &std::sync::Arc<crate::resource::HostTexture>,
    access: u32,
    depth_brackets: bool,
) -> Option<u32> {
    if this.is_null() {
        return None;
    }
    // SAFETY: the title passes one of our lists; single-threaded recording.
    let list = unsafe { &*this.cast::<List>() };
    let entries = list
        .earlier
        .iter()
        .map(|part| part.host.whole_layout_entry(copy))
        .chain(list.host.as_ref().map(|host| host.whole_layout_entry(copy)));
    resolve_copy_resource_bracket(entries, || copy.layouts(), access, depth_brackets)
}

/// Resolves whether a `CopyResource` source texture with whole-resource
/// `layout` needs an Enhanced-Barrier `ACCESS_COPY_SOURCE` bracket.
/// On Intel (`depth_brackets == true`), any defined layout that does not hold
/// `ACCESS_COPY_SOURCE` is bracketed. Off-Intel with Enhanced Barriers,
/// only read-only layouts that no longer hold `ACCESS_COPY_SOURCE` after
/// `dea7e7a` (`LAYOUT_SHADER_RESOURCE`, `LAYOUT_DIRECT_SHADER_RESOURCE`,
/// `LAYOUT_DEPTH_STENCIL_READ`) are bracketed so non-Intel hosts do not
/// emit unnecessary depth/write brackets.
fn copy_resource_src_bracket(layout: Option<u32>, depth_brackets: bool) -> Option<u32> {
    let layout = layout?;
    if layout == crate::barriers::LAYOUT_UNDEFINED {
        return None;
    }
    if depth_brackets {
        (!crate::barriers::holds(layout, crate::barriers::ACCESS_COPY_SOURCE)).then_some(layout)
    } else {
        matches!(
            layout,
            crate::barriers::LAYOUT_SHADER_RESOURCE
                | crate::barriers::LAYOUT_DIRECT_SHADER_RESOURCE
                | crate::barriers::LAYOUT_DEPTH_STENCIL_READ
        )
        .then_some(layout)
    }
}

/// Decides whether a `CopyTextureRegion` / `read_back` subresource needs a
/// layout bracket into `access` (`ACCESS_COPY_SOURCE` or `ACCESS_COPY_DEST`).
///
/// - `in_list`: layout stated for `(copy, subresource)` earlier in this title
///   command list (including carried `prior_entries`), or `None`.
/// - `submitted`: `copy.layout_of(subresource)` (`None` when out of range).
///
/// For `ACCESS_COPY_SOURCE`: trusts `in_list` when present; otherwise falls
/// back to `submitted` only when `is_read_layout(submitted)` (so an unsubmitted
/// parallel secondary command list never mis-brackets from a stale write layout).
/// For `ACCESS_COPY_DEST`: brackets only when `in_list` is present and does not
/// hold `ACCESS_COPY_DEST` (never from `submitted` alone).
/// Never brackets `LAYOUT_UNDEFINED`.
fn subresource_copy_bracket_layout(
    in_list: Option<u32>,
    submitted: Option<u32>,
    access: u32,
) -> Option<u32> {
    let submitted = submitted?;
    let resolved = match access {
        crate::barriers::ACCESS_COPY_SOURCE => match in_list {
            Some(layout) => layout,
            None if crate::barriers::is_read_layout(submitted) => submitted,
            None => return None,
        },
        crate::barriers::ACCESS_COPY_DEST => in_list?,
        _ => return None,
    };
    ((resolved != crate::barriers::LAYOUT_UNDEFINED) && !crate::barriers::holds(resolved, access))
        .then_some(resolved)
}

fn resolve_subresource_copy_bracket(
    list: &crate::host::HostList,
    copy: &std::sync::Arc<crate::resource::HostTexture>,
    subresource: u32,
    access: u32,
) -> Option<u32> {
    if copy.rest().is_some() {
        return None;
    }
    subresource_copy_bracket_layout(
        list.in_list_layout_of(copy, subresource),
        copy.layout_of(subresource),
        access,
    )
}

extern "system" fn copy_resource(this: This, dst: This, src: This) {
    note_work(this, W_COPY);
    let _zone = larp_tracy::zone_fine!("list: copy resource");
    if !crate::host::enhanced_barriers_supported() {
        maybe_cut(this, copy_units(crate::host::is_intel()));
        let Some(list) = host_list(this) else {
            return;
        };
        list.leave_mesh();
        if let (Some(to), Some(from)) = (
            crate::resource::host_resource(dst),
            crate::resource::host_resource(src),
        ) {
            if unlike(dst, src) {
                return;
            }
            // A source the title fills holds what its statements put there
            // (diagnostics: a use before any, counted).
            #[cfg(feature = "diagnostics")]
            if crate::texture::title_written(from) {
                crate::texture::used(src);
            }
            uses(list, dst, COPY_DEST);
            uses(list, src, COPY_SOURCE);
            crate::texture::host_written(dst);
            #[cfg(feature = "diagnostics")]
            list.note_op(|| format!("copy resource {src:?} to {dst:?}"));
            // SAFETY: an open list and live textures.
            unsafe { list.list().CopyResource(to, from) };
        } else if let (Some((to, a)), Some((from, b))) = (
            crate::resource::buffer_bytes(dst),
            crate::resource::buffer_bytes(src),
        ) && !copy_owned(list, to as u64, from as u64, a.min(b))
        {
            list.defer_copy(to, from, a.min(b) as usize, crate::host::StepFrom::CopyResource);
        }
        return;
    }

    if let (Some((dst_copy, _)), Some((src_copy, _))) = (
        crate::resource::host_side(dst),
        crate::resource::host_side(src),
    ) {
        if unlike(dst, src) {
            maybe_cut(this, copy_units(crate::host::is_intel()));
            if let Some(list) = host_list(this) {
                list.leave_mesh();
            }
            return;
        }
        if std::sync::Arc::ptr_eq(&dst_copy, &src_copy) {
            return;
        }
        let depth_brackets = depth_copy_brackets_enabled();
        let dst_bracket = (depth_brackets && dst_copy.rest().is_none())
            .then(|| {
                title_list_copy_resource_bracket(
                    this,
                    &dst_copy,
                    crate::barriers::ACCESS_COPY_DEST,
                    depth_brackets,
                )
            })
            .flatten();
        let src_bracket = src_copy
            .rest()
            .is_none()
            .then(|| {
                title_list_copy_resource_bracket(
                    this,
                    &src_copy,
                    crate::barriers::ACCESS_COPY_SOURCE,
                    depth_brackets,
                )
            })
            .flatten();
        let bracket_count = u32::from(dst_bracket.is_some()) + u32::from(src_bracket.is_some());
        maybe_cut(this, copy_resource_units(bracket_count, crate::host::is_intel()));
        let Some(list) = host_list(this) else {
            return;
        };
        list.leave_mesh();
        let mut to_barriers = Vec::with_capacity(2);
        let mut back_barriers = Vec::with_capacity(2);
        #[cfg(feature = "diagnostics")]
        let mut diag_brackets = Vec::with_capacity(2);
        if let Some(layout) = dst_bracket {
            let [to_b, back_b] =
                crate::barriers::around_copy(&dst_copy, layout, crate::barriers::ACCESS_COPY_DEST);
            list.note_barrier_none(
                &dst_copy,
                to_b.sync[0] == crate::barriers::SYNC_NONE,
                back_b.sync[1] == crate::barriers::SYNC_NONE,
            );
            to_barriers.push(to_b);
            back_barriers.push(back_b);
            #[cfg(feature = "diagnostics")]
            diag_brackets.push((dst as usize, crate::barriers::LAYOUT_COPY_DEST));
        }
        if let Some(layout) = src_bracket {
            let [to_b, back_b] =
                crate::barriers::around_copy(&src_copy, layout, crate::barriers::ACCESS_COPY_SOURCE);
            list.note_barrier_none(
                &src_copy,
                to_b.sync[0] == crate::barriers::SYNC_NONE,
                back_b.sync[1] == crate::barriers::SYNC_NONE,
            );
            to_barriers.push(to_b);
            back_barriers.push(back_b);
            #[cfg(feature = "diagnostics")]
            diag_brackets.push((src as usize, crate::barriers::LAYOUT_COPY_SOURCE));
        }
        if !to_barriers.is_empty() {
            list.noted_barrier();
            crate::barriers::record_textures(list.list7(), &to_barriers);
            #[cfg(feature = "diagnostics")]
            {
                crate::passes::by(crate::barriers::stats::SITE_COPY_BEFORE);
                crate::barriers::recorded(list, crate::barriers::stats::SITE_COPY_BEFORE);
            }
        }
        // A source the title fills holds what its statements put there
        // (diagnostics: a use before any, counted).
        #[cfg(feature = "diagnostics")]
        if crate::texture::title_written(&src_copy.texture) {
            crate::texture::used(src);
        }
        #[cfg(feature = "diagnostics")]
        crate::barriers::with_bracketed_layout(list, &diag_brackets, || {
            uses(list, dst, COPY_DEST);
            uses(list, src, COPY_SOURCE);
        });
        #[cfg(not(feature = "diagnostics"))]
        {
            uses(list, dst, COPY_DEST);
            uses(list, src, COPY_SOURCE);
        }
        crate::texture::host_written(dst);
        #[cfg(feature = "diagnostics")]
        list.note_op(|| format!("copy resource {src:?} to {dst:?}"));
        // SAFETY: an open list and live textures.
        unsafe { list.list().CopyResource(&dst_copy.texture, &src_copy.texture) };
        if !back_barriers.is_empty() {
            list.noted_barrier();
            crate::barriers::record_textures(list.list7(), &back_barriers);
            #[cfg(feature = "diagnostics")]
            {
                crate::passes::by(crate::barriers::stats::SITE_COPY_AFTER);
                crate::barriers::recorded(list, crate::barriers::stats::SITE_COPY_AFTER);
            }
        }
    } else {
        maybe_cut(this, copy_units(crate::host::is_intel()));
        let Some(list) = host_list(this) else {
            return;
        };
        list.leave_mesh();
        if let (Some((to, a)), Some((from, b))) = (
            crate::resource::buffer_bytes(dst),
            crate::resource::buffer_bytes(src),
        ) && !copy_owned(list, to as u64, from as u64, a.min(b))
        {
            list.defer_copy(to, from, a.min(b) as usize, crate::host::StepFrom::CopyResource);
        }
    }
}

extern "system" fn copy_resource_x(this: This, dst: This, src: This, _flags: u32) {
    copy_resource(this, dst, src);
}

/// A copy location as titles pass it, laid out as the host's: a resource,
/// then a subresource index (type 0) or a placed footprint (type 1).
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct CopyLocation {
    resource: This,
    kind: u32,
    footprint: crate::resource::PlacedFootprint,
}

/// Texture to texture on the GPU; buffer to texture through an upload
/// buffer filled at submission. Texture to buffer (read back) is not done
/// yet.
extern "system" fn copy_texture_region(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
) {
    note_work(this, W_COPY);
    let _zone = larp_tracy::zone_fine!("list: copy texture region");
    use windows::Win32::Graphics::Direct3D12::{D3D12_BOX, D3D12_TEXTURE_COPY_LOCATION};
    use windows::core::Interface;
    const SUBRESOURCE: u32 = 0;
    const FOOTPRINT: u32 = 1;
    // SAFETY: the title passes both locations (null is tolerated).
    let (Some(&dst), Some(&src)) = (unsafe { dst.as_ref() }, unsafe { src.as_ref() }) else {
        maybe_cut(this, copy_units(crate::host::is_intel()));
        return;
    };
    let enhanced = crate::host::enhanced_barriers_supported();
    let Some(dst_copy) = crate::resource::host_copy(dst.resource) else {
        // Texture to buffer: a read back. The list copies the texels
        // into a host buffer of ours; once it has run they go to the
        // title's buffer (`HostList::defer_read_back`).
        // The title reads two tiny float targets back every frame (5x1
        // and 1x1 RGBA32F, 80 and 16 bytes: one run), and read a buffer
        // nobody wrote.
        let src_brackets = if enhanced && src.kind == SUBRESOURCE {
            host_list(this)
                .zip(crate::resource::host_copy(src.resource))
                .and_then(|(l, sc)| {
                    resolve_subresource_copy_bracket(
                        l,
                        &sc,
                        src.footprint.offset as u32,
                        crate::barriers::ACCESS_COPY_SOURCE,
                    )
                })
                .map_or(0, |_| 1)
        } else {
            0
        };
        maybe_cut(this, copy_resource_units(src_brackets, crate::host::is_intel()));
        let Some(list) = host_list(this) else {
            return;
        };
        list.leave_mesh();
        static COUNT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let made = read_back(list, dst, x, y, z, src, source_box);
        if n <= 16 || n.is_multiple_of(4096) || made.is_err() {
            static REFUSED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            if made.is_err() && REFUSED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 16 {
                return;
            }
            let source = crate::resource::host_resource(src.resource).map(|r| {
                // SAFETY: a live resource.
                let d = unsafe { r.GetDesc() };
                format!("{}x{} f{} mips {}", d.Width, d.Height, d.Format.0, d.MipLevels)
            });
            tracing::debug!(
                copies = n,
                made = ?made,
                source = ?source,
                source_kind = src.kind,
                destination_kind = dst.kind,
                destination_offset = dst.footprint.offset,
                destination_bytes = ?dst.footprint.bytes(),
                "copies: a texture to buffer copy (a read back)"
            );
        }
        return;
    };
    if unlike(dst.resource, src.resource) {
        maybe_cut(this, copy_units(crate::host::is_intel()));
        if let Some(list) = host_list(this) {
            list.leave_mesh();
        }
        return;
    }
    let src_copy = (src.kind != FOOTPRINT)
        .then(|| crate::resource::host_copy(src.resource))
        .flatten();
    let dst_sub = dst.footprint.offset as u32;
    let src_sub = src.footprint.offset as u32;
    let same_sub = src_copy
        .as_ref()
        .is_some_and(|sc| std::sync::Arc::ptr_eq(&dst_copy, sc))
        && dst.kind == SUBRESOURCE
        && src.kind == SUBRESOURCE
        && dst_sub == src_sub;
    let (dst_bracket, src_bracket) = if enhanced && !same_sub {
        if let Some(list) = host_list(this) {
            let dst_b = (dst.kind == SUBRESOURCE)
                .then(|| {
                    resolve_subresource_copy_bracket(
                        list,
                        &dst_copy,
                        dst_sub,
                        crate::barriers::ACCESS_COPY_DEST,
                    )
                })
                .flatten();
            let src_b = (src.kind == SUBRESOURCE)
                .then(|| src_copy.as_ref())
                .flatten()
                .and_then(|sc| {
                    resolve_subresource_copy_bracket(
                        list,
                        sc,
                        src_sub,
                        crate::barriers::ACCESS_COPY_SOURCE,
                    )
                });
            (dst_b, src_b)
        } else {
            (None, None)
        }
    } else {
        (None, None)
    };
    let bracket_count = u32::from(dst_bracket.is_some()) + u32::from(src_bracket.is_some());
    maybe_cut(this, copy_resource_units(bracket_count, crate::host::is_intel()));
    let Some(list) = host_list(this) else {
        return;
    };
    list.leave_mesh();
    let mut from = src;
    let _upload; // keeps the source alive while this call records it
    #[cfg(feature = "diagnostics")]
    let mut read = None;
    if src.kind == FOOTPRINT {
        let (Some(host), Some(bytes)) = (crate::host::host(), src.footprint.bytes()) else {
            return;
        };
        let Some(data) = buffer_range(src.resource, src.footprint.offset, bytes) else {
            return;
        };
        // Memory the GPU owns: from its host copy, on the card.
        let (buffer, offset) = if crate::regions::owned(data as usize, bytes as usize) {
            let Some(placed) = owned_footprint_source(list, host, data as u64, bytes) else {
                return;
            };
            placed
        } else {
            let Some((buffer, staging)) = list.upload(host, bytes) else {
                return;
            };
            // The list owns this mapped D3D12 upload buffer. Wine can report
            // its address as MEM_FREE, so use the host-upload path.
            if crate::hairtables::read_at_recording(dst.kind == FOOTPRINT, dst.resource as usize) {
                // The title may reuse the source for next frame's rows before submission.
                list.fill_now(staging, data, bytes as usize);
            } else {
                list.defer_fill(staging, data, bytes as usize, crate::host::StepFrom::FillFootprint);
            }
            (buffer, 0)
        };
        from.resource = buffer.as_raw().cast_const().cast();
        from.footprint.offset = offset;
        #[cfg(feature = "diagnostics")]
        {
            // SAFETY: a live buffer.
            read = Some((unsafe { buffer.GetGPUVirtualAddress() } + offset, bytes));
        }
        _upload = buffer;
    } else {
        let Some(ref sc) = src_copy else {
            return;
        };
        #[cfg(feature = "diagnostics")]
        if crate::texture::title_written(&sc.texture) {
            crate::texture::used(src.resource);
        }
        from.resource = sc.texture.as_raw().cast_const().cast();
    }
    let mut to_barriers = Vec::with_capacity(2);
    let mut back_barriers = Vec::with_capacity(2);
    #[cfg(feature = "diagnostics")]
    let mut diag_brackets = Vec::with_capacity(2);
    if let Some(layout) = dst_bracket {
        let [to_b, back_b] = crate::barriers::around_copy_sub(
            &dst_copy,
            [dst_sub, 0, 0, 0, 0, 0],
            layout,
            crate::barriers::ACCESS_COPY_DEST,
        );
        list.note_barrier_none(
            &dst_copy,
            to_b.sync[0] == crate::barriers::SYNC_NONE,
            back_b.sync[1] == crate::barriers::SYNC_NONE,
        );
        to_barriers.push(to_b);
        back_barriers.push(back_b);
        #[cfg(feature = "diagnostics")]
        diag_brackets.push((dst.resource as usize, crate::barriers::LAYOUT_COPY_DEST));
    }
    if let (Some(layout), Some(sc)) = (src_bracket, src_copy.as_ref()) {
        let [to_b, back_b] = crate::barriers::around_copy_sub(
            sc,
            [src_sub, 0, 0, 0, 0, 0],
            layout,
            crate::barriers::ACCESS_COPY_SOURCE,
        );
        list.note_barrier_none(
            sc,
            to_b.sync[0] == crate::barriers::SYNC_NONE,
            back_b.sync[1] == crate::barriers::SYNC_NONE,
        );
        to_barriers.push(to_b);
        back_barriers.push(back_b);
        #[cfg(feature = "diagnostics")]
        diag_brackets.push((src.resource as usize, crate::barriers::LAYOUT_COPY_SOURCE));
    }
    if !to_barriers.is_empty() {
        list.noted_barrier();
        crate::barriers::record_textures(list.list7(), &to_barriers);
        #[cfg(feature = "diagnostics")]
        {
            crate::passes::by(crate::barriers::stats::SITE_COPY_BEFORE);
            crate::barriers::recorded(list, crate::barriers::stats::SITE_COPY_BEFORE);
        }
    }
    #[cfg(feature = "diagnostics")]
    crate::barriers::with_bracketed_layout(list, &diag_brackets, || {
        if src.kind != FOOTPRINT {
            uses(list, src.resource, COPY_SOURCE);
        }
        uses(list, dst.resource, COPY_DEST);
    });
    #[cfg(not(feature = "diagnostics"))]
    {
        if src.kind != FOOTPRINT {
            uses(list, src.resource, COPY_SOURCE);
        }
        uses(list, dst.resource, COPY_DEST);
    }
    crate::texture::host_written(dst.resource);
    let mut to_location = dst;
    to_location.resource = dst_copy.texture.as_raw().cast_const().cast();
    let host_box = (!source_box.is_null()).then(|| source_box.cast::<D3D12_BOX>());
    #[cfg(feature = "diagnostics")]
    {
        let text = || {
            // SAFETY: a live texture; the box is the title's or null.
            let (d, b) = unsafe { (dst_copy.texture.GetDesc(), host_box.map(|b| *b)) };
            format!(
                "copy to {:?} {}x{} f{} sub/kind {} at {x},{y},{z} from {:?} kind {} footprint {:?} box {b:?}",
                dst.resource,
                d.Width,
                d.Height,
                d.Format.0,
                dst.kind,
                src.resource,
                src.kind,
                (src.kind == FOOTPRINT).then_some(src.footprint)
            )
        };
        match read {
            Some(range) => list.note_read(text, range),
            None => list.note_op(text),
        }
    }
    const _: () = assert!(size_of::<CopyLocation>() == size_of::<D3D12_TEXTURE_COPY_LOCATION>());
    // SAFETY: an open list; both locations in the host's layout, naming
    // live resources; the box is the title's (same layout).
    unsafe {
        list.list().CopyTextureRegion(
            (&raw const to_location).cast(),
            x,
            y,
            z,
            (&raw const from).cast(),
            host_box,
        )
    };
    if !back_barriers.is_empty() {
        list.noted_barrier();
        crate::barriers::record_textures(list.list7(), &back_barriers);
        #[cfg(feature = "diagnostics")]
        {
            crate::passes::by(crate::barriers::stats::SITE_COPY_AFTER);
            crate::barriers::recorded(list, crate::barriers::stats::SITE_COPY_AFTER);
        }
    }
}

/// The buffer and offset a buffer-to-texture copy reads `bytes` of title
/// memory at `data` from, memory the GPU owns: its host copy, where the
/// offset suits a placed footprint (512 bytes); else a buffer of the list's
/// own the bytes are first copied into on the card. `None` (said once) if
/// there is no host copy.
fn owned_footprint_source(
    list: &crate::host::HostList,
    host: &crate::host::Host,
    data: u64,
    bytes: u64,
) -> Option<(windows::Win32::Graphics::Direct3D12::ID3D12Resource, u64)> {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT,
    };
    let Some(shadow) = crate::shadow::find(data, bytes).filter(|s| s.left(data) >= bytes) else {
        crate::regions::refused(crate::regions::Refused::Copy, data as usize, bytes as usize);
        return None;
    };
    shadow.refresh(list, data, bytes, crate::askwhy::Ask::sized(crate::askwhy::Who::CopySource, bytes));
    #[cfg(feature = "diagnostics")]
    crate::regions::on_card(0, data as usize, bytes as usize);
    let at = shadow.offset(data);
    crate::barriers::wait(list, crate::barriers::Wait::CopyBefore);
    if at.is_multiple_of(u64::from(D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT)) {
        return Some((shadow.buffer.clone(), at));
    }
    let Some(through) = host.uav_buffer(crate::hostmem::Pool::Bind, bytes) else {
        crate::regions::refused(crate::regions::Refused::Copy, data as usize, bytes as usize);
        return None;
    };
    // SAFETY: an open list; the range lies in the live copy (checked
    // above); `through` is fresh, so in the common state until this copy.
    unsafe {
        let l = list.list();
        l.CopyBufferRegion(&through, 0, &shadow.buffer, at, bytes);
        l.ResourceBarrier(&[crate::host::transition(
            &through,
            D3D12_RESOURCE_STATE_COPY_DEST,
            D3D12_RESOURCE_STATE_COPY_SOURCE,
        )]);
    }
    list.keep(&through);
    Some((through, 0))
}

/// Records a texture to buffer copy (a read back) of [`copy_texture_region`]
/// into `list`, or says why not.
#[allow(clippy::too_many_arguments)] // the method's own arguments
fn read_back(
    list: &crate::host::HostList,
    dst: CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: CopyLocation,
    source_box: *const [u32; 6],
) -> Result<(), &'static str> {
    use windows::Win32::Graphics::Direct3D12::D3D12_BOX;
    use windows::core::Interface;
    const FOOTPRINT: u32 = 1;
    if dst.kind != FOOTPRINT || src.kind == FOOTPRINT {
        return Err("not a texture subresource into a placed footprint");
    }
    if (x, y, z) != (0, 0, 0) {
        return Err("a destination corner other than the footprint's");
    }
    let host = crate::host::host().ok_or("no host")?;
    let (footprint, [size, row, rows, pitch]) = dst.footprint.host_rows().ok_or("an unknown format")?;
    // The title's buffer holds every row at its own pitch.
    let bytes = pitch * (rows - 1) + row;
    let data = buffer_range(dst.resource, dst.footprint.offset, bytes).ok_or("a destination outside its buffer")?;
    // A buffer object of `crate::bufobj`'s class there leaves it: the texels
    // go to title memory.
    crate::bufobj::destination(data as usize, bytes as usize);
    let src_copy = crate::resource::host_copy(src.resource).ok_or("no host texture")?;
    let texture = &src_copy.texture;
    let src_sub = src.footprint.offset as u32;
    let src_bracket = (crate::host::enhanced_barriers_supported() && src.kind == 0)
        .then(|| {
            resolve_subresource_copy_bracket(
                list,
                &src_copy,
                src_sub,
                crate::barriers::ACCESS_COPY_SOURCE,
            )
        })
        .flatten()
        .map(|layout| {
            crate::barriers::around_copy_sub(
                &src_copy,
                [src_sub, 0, 0, 0, 0, 0],
                layout,
                crate::barriers::ACCESS_COPY_SOURCE,
            )
        });
    // Memory the GPU owns: straight into its host copy, on the card, where
    // the title's rows are pitched as the host's and the offset suits a
    // placed footprint; else not made (said once).
    let owned = if crate::regions::owned(data as usize, bytes as usize) {
        use windows::Win32::Graphics::Direct3D12::D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT;
        let mut title = dst.footprint;
        title.offset = 0;
        let copy = crate::shadow::find(data as u64, bytes).filter(|s| s.left(data as u64) >= bytes);
        let Some(copy) = copy.filter(|c| {
            title == footprint && c.offset(data as u64).is_multiple_of(u64::from(D3D12_TEXTURE_DATA_PLACEMENT_ALIGNMENT))
        }) else {
            crate::regions::refused(crate::regions::Refused::ReadBack, data as usize, bytes as usize);
            return Err("into memory the GPU owns, with rows or an offset the host cannot copy to");
        };
        copy.refresh(list, data as u64, bytes, crate::askwhy::Ask::sized(crate::askwhy::Who::CopyDest, bytes as u64));
        copy.gpu_writes(list, data as u64, bytes);
        #[cfg(feature = "diagnostics")]
        crate::regions::on_card(data as usize, 0, bytes as usize);
        title.offset = copy.offset(data as u64);
        Some((copy.buffer.clone(), title))
    } else {
        None
    };
    if let Some((buffer, placed)) = owned {
        #[cfg(feature = "diagnostics")]
        if crate::texture::title_written(texture) {
            crate::texture::used(src.resource);
        }
        crate::barriers::wait(list, crate::barriers::Wait::CopyBefore);
        if let Some([to_b, back_b]) = src_bracket {
            list.note_barrier_none(
                &src_copy,
                to_b.sync[0] == crate::barriers::SYNC_NONE,
                back_b.sync[1] == crate::barriers::SYNC_NONE,
            );
            list.noted_barrier();
            crate::barriers::record_textures(list.list7(), &[to_b]);
            #[cfg(feature = "diagnostics")]
            {
                crate::passes::by(crate::barriers::stats::SITE_COPY_BEFORE);
                crate::barriers::recorded(list, crate::barriers::stats::SITE_COPY_BEFORE);
            }
        }
        #[cfg(feature = "diagnostics")]
        if src_bracket.is_some() {
            crate::barriers::with_bracketed_layout(
                list,
                &[(src.resource as usize, crate::barriers::LAYOUT_COPY_SOURCE)],
                || uses(list, src.resource, COPY_SOURCE),
            );
        } else {
            uses(list, src.resource, COPY_SOURCE);
        }
        #[cfg(not(feature = "diagnostics"))]
        uses(list, src.resource, COPY_SOURCE);
        let mut from = src;
        from.resource = texture.as_raw().cast_const().cast();
        let mut to = dst;
        to.resource = buffer.as_raw().cast_const().cast();
        to.footprint = placed;
        let host_box = (!source_box.is_null()).then(|| source_box.cast::<D3D12_BOX>());
        // SAFETY: an open list; both locations in the host's layout, naming
        // a live texture and the live host copy, which the list keeps; the
        // footprint lies in the copy (checked above); the box is the
        // title's.
        unsafe {
            list.list()
                .CopyTextureRegion((&raw const to).cast(), 0, 0, 0, (&raw const from).cast(), host_box)
        };
        if let Some([_, back_b]) = src_bracket {
            list.noted_barrier();
            crate::barriers::record_textures(list.list7(), &[back_b]);
            #[cfg(feature = "diagnostics")]
            {
                crate::passes::by(crate::barriers::stats::SITE_COPY_AFTER);
                crate::barriers::recorded(list, crate::barriers::stats::SITE_COPY_AFTER);
            }
        }
        crate::barriers::wait(list, crate::barriers::Wait::CopyAfter);
        return Ok(());
    }
    let buffer = host.read_back_buffer(crate::hostmem::Pool::ReadBack, size).ok_or("no read-back buffer")?;
    #[cfg(feature = "diagnostics")]
    if crate::texture::title_written(texture) {
        crate::texture::used(src.resource);
    }
    if let Some([to_b, back_b]) = src_bracket {
        list.note_barrier_none(
            &src_copy,
            to_b.sync[0] == crate::barriers::SYNC_NONE,
            back_b.sync[1] == crate::barriers::SYNC_NONE,
        );
        list.noted_barrier();
        crate::barriers::record_textures(list.list7(), &[to_b]);
        #[cfg(feature = "diagnostics")]
        {
            crate::passes::by(crate::barriers::stats::SITE_COPY_BEFORE);
            crate::barriers::recorded(list, crate::barriers::stats::SITE_COPY_BEFORE);
        }
    }
    #[cfg(feature = "diagnostics")]
    if src_bracket.is_some() {
        crate::barriers::with_bracketed_layout(
            list,
            &[(src.resource as usize, crate::barriers::LAYOUT_COPY_SOURCE)],
            || uses(list, src.resource, COPY_SOURCE),
        );
    } else {
        uses(list, src.resource, COPY_SOURCE);
    }
    #[cfg(not(feature = "diagnostics"))]
    uses(list, src.resource, COPY_SOURCE);
    let mut from = src;
    from.resource = texture.as_raw().cast_const().cast();
    let mut to = dst;
    to.resource = buffer.as_raw().cast_const().cast();
    to.footprint = footprint;
    let host_box = (!source_box.is_null()).then(|| source_box.cast::<D3D12_BOX>());
    #[cfg(feature = "diagnostics")]
    list.note_op(|| {
        format!(
            "read back of {:?} sub {} into buffer {:?}+{:#x}: {rows} rows of {row} bytes",
            src.resource, src.footprint.offset as u32, dst.resource, dst.footprint.offset
        )
    });
    // SAFETY: an open list; both locations in the host's layout (asserted
    // in `copy_texture_region`), naming a live texture and our buffer, which
    // the list keeps until it is reset; the box is the title's.
    unsafe {
        list.list()
            .CopyTextureRegion((&raw const to).cast(), 0, 0, 0, (&raw const from).cast(), host_box)
    };
    if let Some([_, back_b]) = src_bracket {
        list.noted_barrier();
        crate::barriers::record_textures(list.list7(), &[back_b]);
        #[cfg(feature = "diagnostics")]
        {
            crate::passes::by(crate::barriers::stats::SITE_COPY_AFTER);
            crate::barriers::recorded(list, crate::barriers::stats::SITE_COPY_AFTER);
        }
    }
    list.defer_read_back(buffer, data, [row as usize, rows as usize, pitch as usize]);
    Ok(())
}

/// What a copy of flattened `subresource` of a title-managed texture needs
/// from the barriers, by the subresource's current host layout (`None` where
/// the lookup found no such subresource).
enum CopyBracket {
    /// `subresource` names no subresource of the texture: no copy is
    /// recorded.
    Invalid,
    /// Its layout already holds the copy's read: no layout bracket.
    Unbracketed,
    /// Its layout must be taken to COPY_SOURCE (from this one) and back.
    Around(u32),
}

fn copy_bracket(layout: Option<u32>) -> CopyBracket {
    match layout {
        None => CopyBracket::Invalid,
        Some(layout) if crate::barriers::holds(layout, crate::barriers::ACCESS_COPY_SOURCE) => {
            CopyBracket::Unbracketed
        }
        Some(layout) => CopyBracket::Around(layout),
    }
}

/// The host layout of flattened subresource `subresource` of `copy` at this
/// point of title list `this`'s recording (`None` where it names no
/// subresource of the texture): the layout the lists submitted so far left it
/// in, then the barrier entries of every host list the title list was recorded
/// into, in order: its earlier parts (cut by `LARP_LIST_CUT`, [`maybe_cut`],
/// on an Intel card by default, and at value waits and writes, [`cut`],
/// [`end_at_write`]), then the current one. The parts go to the queue with the
/// list, so the texture's submitted layouts hold none of their barriers yet,
/// and the current part's entries alone
/// (`crate::host::HostList::layout_of_now`) miss a barrier the title recorded
/// before the last cut.
fn layout_in_parts(
    this: This,
    copy: &std::sync::Arc<crate::resource::HostTexture>,
    subresource: u32,
) -> Option<u32> {
    if this.is_null() {
        return None;
    }
    // SAFETY: the title passes one of our lists, recorded by this thread.
    let list = unsafe { &*this.cast::<List>() };
    list.earlier
        .iter()
        .map(|p| &p.host)
        .chain(list.host.as_ref())
        .try_fold(copy.layout_of(subresource)?, |layout, host| {
            host.layout_after(copy, subresource, layout)
        })
}

/// Per-subresource host layouts of `copy` across every cut part of title
/// command list `this` (`earlier` parts + active `host` list), for bracketing
/// an in-list layer copy read (`dlssfg::dispatched`) while preserving
/// `LAYOUT_SHADER_RESOURCE` (`larpcity/larp` #5502).
pub(crate) fn layouts_for_read_copy_in_parts(
    this: This,
    fallback_list: &crate::host::HostList,
    copy: &crate::resource::HostTexture,
    fallback_layout: u32,
) -> Vec<([u32; 6], u32)> {
    if this.is_null() {
        return fallback_list.layouts_for_read_copy(copy, fallback_layout);
    }
    // SAFETY: the title passes one of our lists, recorded by this thread.
    let list = unsafe { &*this.cast::<List>() };
    let mut in_list = Vec::new();
    for part in &list.earlier {
        part.host.collect_entries_for(copy, &mut in_list);
    }
    if let Some(host) = &list.host {
        host.collect_entries_for(copy, &mut in_list);
    }
    crate::host::layouts_from_in_list(copy, &in_list, fallback_layout)
}

/// The title's copy of a readback item's level, where it states it
/// (`gctx_copy_from_texture_memory_q`, `crate::copyback::buffers`
/// `item_copy`): subresource `subresource` of title texture `resource` into
/// the item's block `buffer` at `footprint`, recorded in title list `this`
/// where it stands, as a read back of [`copy_texture_region`]'s.
/// False if there is no list or host copy, or if `subresource` names no
/// subresource of the texture.
pub(crate) fn copy_into_block(
    this: This,
    resource: This,
    subresource: u32,
    buffer: &windows::Win32::Graphics::Direct3D12::ID3D12Resource,
    footprint: windows::Win32::Graphics::Direct3D12::D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
) -> bool {
    use windows::Win32::Graphics::Direct3D12::*;
    let (Some(list), Some(copy)) = (host_list(this), crate::resource::host_copy(resource)) else {
        return false;
    };
    let texture = &copy.texture;
    // The title's `gctx_copy_from_texture_memory_q` uses `CopyMemoryToMemoryX`
    // on the console and may not transition the texture into a copy-source
    // layout first. For title-managed textures (`rest().is_none()`), bracket
    // with a layout transition to `COPY_SOURCE` (and back) when the texture's
    // current layout does not allow copy reads, or emit a copy-before barrier
    // otherwise so prior GPU writes (and DCC on AMD) are visible to
    // `CopyTextureRegion`. Layer-owned textures (`rest().is_some()`) are
    // transitioned by `uses` via `own_use`.
    let bracket = if copy.rest().is_none() {
        match copy_bracket(layout_in_parts(this, &copy, subresource)) {
            CopyBracket::Invalid => return false,
            CopyBracket::Unbracketed => None,
            CopyBracket::Around(l) => Some(crate::barriers::around_texture(
                &copy,
                [subresource, 0, 0, 0, 0, 0],
                l,
                crate::barriers::ACCESS_COPY_SOURCE,
            )),
        }
    } else {
        None
    };
    list.leave_mesh();
    #[cfg(feature = "diagnostics")]
    if crate::texture::title_written(texture) {
        crate::texture::used(resource);
    }
    if let Some([to_barrier, from_barrier]) = bracket {
        list.note_barrier_none(
            &copy,
            to_barrier.sync[0] == crate::barriers::SYNC_NONE,
            from_barrier.sync[1] == crate::barriers::SYNC_NONE,
        );
    }
    #[cfg(feature = "diagnostics")]
    if bracket.is_some() {
        crate::barriers::with_bracketed_layout(
            list,
            &[(resource as usize, crate::barriers::LAYOUT_COPY_SOURCE)],
            || uses(list, resource, COPY_SOURCE),
        );
    } else {
        uses(list, resource, COPY_SOURCE);
    }
    #[cfg(not(feature = "diagnostics"))]
    uses(list, resource, COPY_SOURCE);
    #[cfg(feature = "diagnostics")]
    list.note_op(|| format!("copy of {resource:?} sub {subresource} into a readback item's block"));
    if let Some([to_barrier, _]) = bracket {
        list.noted_barrier();
        crate::barriers::record_textures(list.list7(), &[to_barrier]);
    } else if copy.rest().is_none() {
        crate::barriers::wait(list, crate::barriers::Wait::CopyBefore);
    }
    // SAFETY: an open list; a live texture and our buffer, which the list
    // keeps until it is reset; the footprint lies in the buffer.
    unsafe {
        let to = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(buffer),
            Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { PlacedFootprint: footprint },
        };
        let from = D3D12_TEXTURE_COPY_LOCATION {
            pResource: std::mem::transmute_copy(texture),
            Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
            Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 { SubresourceIndex: subresource },
        };
        list.list().CopyTextureRegion(&to, 0, 0, 0, &from, None);
    }
    if let Some([_, from_barrier]) = bracket {
        list.noted_barrier();
        crate::barriers::record_textures(list.list7(), &[from_barrier]);
    } else if copy.rest().is_none() {
        crate::barriers::wait(list, crate::barriers::Wait::CopyAfter);
    }
    list.keep(buffer);
    true
}

#[allow(clippy::too_many_arguments)] // the method's own arguments
extern "system" fn copy_texture_region_x(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
    _flags: u32,
) {
    copy_texture_region(this, dst, x, y, z, src, source_box);
}

extern "system" fn resolve(
    this: This,
    dst: This,
    dst_sub: u32,
    src: This,
    src_sub: u32,
    format: u32,
) {
    note_work(this, W_COPY);
    let _zone = larp_tracy::zone_fine!("list: resolve");
    maybe_cut(this, copy_units(crate::host::is_intel()));
    if let Some(list) = host_list(this)
        && let (Some(to), Some(from)) = (
            crate::resource::host_resource(dst),
            crate::resource::host_resource(src),
        )
    {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct3D12::D3D12_RESOLVE_MODE_AVERAGE;
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT;
        const RESOLVE_DEST: u32 = 0x1000;
        const RESOLVE_SOURCE: u32 = 0x2000;
        if unlike(dst, src) {
            return;
        }
        list.leave_mesh();
        uses(list, dst, RESOLVE_DEST);
        uses(list, src, RESOLVE_SOURCE);
        crate::texture::host_written(dst);
        #[cfg(feature = "diagnostics")]
        list.note_op(|| format!("resolve {src:?} to {dst:?} format {format}"));
        // SAFETY: an open list7 (inherits ID3D12GraphicsCommandList1) and live
        // textures; the region is inside both.
        unsafe {
            let (a, b) = (to.GetDesc(), from.GetDesc());
            let format = if crate::resource::stands_in(dst) { a.Format } else { DXGI_FORMAT(format as i32) };
            let l = list.list7();
            if (a.Width, a.Height) == (b.Width, b.Height) {
                l.ResolveSubresource(to, dst_sub, from, src_sub, format);
            } else {
                // The console clips a larger source to the destination.
                let rect = RECT {
                    left: 0,
                    top: 0,
                    right: a.Width.min(b.Width) as i32,
                    bottom: a.Height.min(b.Height) as i32,
                };
                l.ResolveSubresourceRegion(
                    to,
                    dst_sub,
                    0,
                    0,
                    from,
                    src_sub,
                    Some(&rect),
                    format,
                    D3D12_RESOLVE_MODE_AVERAGE,
                );
            }
        }
    }
}

#[repr(C)]
pub(crate) struct Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

fn allows_graphics_clear(on_compute: bool) -> bool {
    !on_compute
}

extern "system" fn clear_rtv(
    this: This,
    handle: u64,
    color: *const [f32; 4],
    count: u32,
    rects: *const Rect,
) {
    note_work(this, W_COPY);
    let _zone = larp_tracy::zone_fine!("list: clear");
    maybe_cut(this, copy_units(crate::host::is_intel()));
    let (Some(list), Some(record)) = (host_list(this), crate::descriptor::rtv_record(handle))
    else {
        return;
    };
    if !allows_graphics_clear(list.is_compute()) {
        return;
    }
    let (Some(texture), Some(host)) = (
        crate::resource::host_resource(record.resource),
        crate::host::host(),
    ) else {
        return;
    };
    // SAFETY: the title passes four floats (null is tolerated).
    let Some(color) = (unsafe { color.as_ref() }) else {
        return;
    };
    let rects = (count > 0 && !rects.is_null()).then(|| {
        // SAFETY: the title passes `count` rectangles, laid out as the host's.
        unsafe { std::slice::from_raw_parts(rects.cast(), count as usize) }
    });
    #[cfg(feature = "diagnostics")]
    crate::capture::op(std::ptr::from_ref(list) as usize, || {
        // SAFETY: a live resource.
        let d = unsafe { texture.GetDesc() };
        format!(
            "clear colour of {:#x} {}x{} f{} to {color:?}, {count} rectangles",
            record.resource as usize, d.Width, d.Height, d.Format.0
        )
    });
    #[cfg(feature = "diagnostics")]
    crate::passrec::clear(list, record.resource as usize, || format!("colour to {color:?}, {count} rectangles"));
    const RENDER_TARGET: u32 = 0x4;
    list.leave_mesh();
    let rtv = host.rtv(0, Some(texture), record.desc().as_ref());
    // SAFETY: an open list, a fresh view of a live texture.
    unsafe {
        uses(list, record.resource, RENDER_TARGET);
        list.list().ClearRenderTargetView(rtv, color, rects);
    }
}

/// `ClearDepthStencilView(handle, flags, depth, stencil, count, rects)`;
/// flags: 1 depth, 2 stencil.
extern "system" fn clear_dsv(
    this: This,
    handle: u64,
    flags: u32,
    depth: f32,
    stencil: u8,
    count: u32,
    rects: *const Rect,
) {
    note_work(this, W_COPY);
    let _zone = larp_tracy::zone_fine!("list: clear");
    maybe_cut(this, copy_units(crate::host::is_intel()));
    use windows::Win32::Graphics::Direct3D12::D3D12_CLEAR_FLAGS;
    let (Some(list), Some(record)) = (host_list(this), crate::descriptor::dsv_record(handle))
    else {
        return;
    };
    if !allows_graphics_clear(list.is_compute()) {
        return;
    }
    list.leave_mesh();
    let (Some(texture), Some(host)) = (
        crate::resource::host_resource(record.resource),
        crate::host::host(),
    ) else {
        return;
    };
    let rects = (count > 0 && !rects.is_null()).then(|| {
        // SAFETY: the title passes `count` rectangles, laid out as the host's.
        unsafe { std::slice::from_raw_parts(rects.cast(), count as usize) }
    });
    #[cfg(feature = "diagnostics")]
    crate::capture::op(std::ptr::from_ref(list) as usize, || {
        // SAFETY: a live resource.
        let d = unsafe { texture.GetDesc() };
        format!(
            "clear depth of {:#x} {}x{} f{} flags {flags:#x} to {depth} stencil {stencil}, {count} rectangles",
            record.resource as usize, d.Width, d.Height, d.Format.0
        )
    });
    #[cfg(feature = "diagnostics")]
    crate::passrec::clear(list, record.resource as usize, || {
        format!("depth flags {flags:#x} to {depth} stencil {stencil}, {count} rectangles")
    });
    const DEPTH_WRITE: u32 = 0x10;
    uses(list, record.resource, DEPTH_WRITE);
    if crate::resource::depth_and_unordered(record.resource) {
        crate::resource::DEPTH_UNORDERED[2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    let dsv = host.dsv(texture, record.depth_desc().as_ref());
    // SAFETY: an open list, a fresh view of a live texture.
    unsafe {
        list.list()
            .ClearDepthStencilView(dsv, D3D12_CLEAR_FLAGS(flags as i32 & 3), depth, stencil, rects)
    };
}

/// `CopyMemoryToMemoryX(destination, source, size, flags)`: GPU addresses
/// are title memory, copied at submission like buffer copies (if mapped).
extern "system" fn copy_memory(this: This, dst: u64, src: u64, len: u64, _flags: u32) {
    note_work(this, W_COPY);
    let _zone = larp_tracy::zone_fine!("list: copy memory");
    if dst != 0 && src != 0 {
        maybe_cut_state(this, ImmediateStateOp::CopyMemory);
    }
    if let Some(list) = host_list(this)
        && dst != 0
        && src != 0
    {
        list.leave_mesh();
        if !copy_owned(list, dst, src, len) {
            let len = len as usize;
            list.defer(move || {
                if crate::texture::committed(src as *const u8, len)
                    && crate::texture::committed(dst as *const u8, len)
                {
                    // SAFETY: both ranges are committed title memory.
                    unsafe { std::ptr::copy(src as *const u8, dst as *mut u8, len) };
                }
            });
        }
    }
}

/// `DriverHintX(feature, value)`: no hints for the host.
extern "system" fn driver_hint(_: This, _feature: u64, _value: u64) -> u64 {
    0
}

/// `DispatchX` calls since the last report line, by the value of their
/// flags.
#[cfg(feature = "diagnostics")]
static DISPATCH_X: std::sync::Mutex<std::collections::BTreeMap<u32, u64>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

/// Of the `DispatchX` calls with [`USE_THREAD_DIMENSIONS`] that reached the
/// host since the last report line: the threads they asked for and the
/// groups dispatched for them.
#[cfg(feature = "diagnostics")]
static DISPATCH_X_RUN: [std::sync::atomic::AtomicU64; 2] = [const { std::sync::atomic::AtomicU64::new(0) }; 2];

/// A `DispatchX` call with [`USE_THREAD_DIMENSIONS`] goes to the host: the
/// threads it asked for and the groups dispatched for it.
#[cfg(feature = "diagnostics")]
pub(crate) fn note_dispatch_x(threads: u64, groups: u64) {
    DISPATCH_X_RUN[0].fetch_add(threads, std::sync::atomic::Ordering::Relaxed);
    DISPATCH_X_RUN[1].fetch_add(groups, std::sync::atomic::Ordering::Relaxed);
}

/// The report's line of `DispatchX` calls by flags.
#[cfg(feature = "diagnostics")]
pub(crate) fn dispatch_x_line(frames: f64) {
    let by = std::mem::take(&mut *DISPATCH_X.lock().unwrap_or_else(|e| e.into_inner()));
    let by: Vec<String> = by.iter().map(|(flags, n)| format!("{flags:#x}: {:.1}", *n as f64 / frames)).collect();
    let [threads, groups] =
        [0, 1].map(|k| DISPATCH_X_RUN[k].swap(0, std::sync::atomic::Ordering::Relaxed) as f64 / frames);
    tracing::debug!(
        "  DispatchX calls per frame by their flags: [{}]; those with bit 5 (x y z count threads) that ran asked for \
         {threads:.1} threads and {groups:.1} groups were dispatched (each count divided by the program's group size, \
         rounded up)",
        by.join(", ")
    );
}

/// `COMPUTE_DISPATCH_INITIATOR.USE_THREAD_DIMENSIONS` in `DispatchX`'s
/// flags: x, y and z count threads, not thread groups; such a dispatch
/// runs the groups that hold the threads it counts.
const USE_THREAD_DIMENSIONS: u32 = 1 << 5;

/// `DispatchX(x, y, z, flags)`: a dispatch with the hardware's
/// `COMPUTE_DISPATCH_INITIATOR` bits in `flags` (the ray-tracing builder
/// dispatches this way). Of them [`USE_THREAD_DIMENSIONS`] is followed;
/// bit 15, waves of 32 lanes, is the program's own.
extern "system" fn dispatch_x(this: This, x: u32, y: u32, z: u32, flags: u32) {
    let _zone = larp_tracy::zone_fine!("list: dispatch");
    #[cfg(feature = "diagnostics")]
    {
        *DISPATCH_X.lock().unwrap_or_else(|e| e.into_inner()).entry(flags).or_default() += 1;
    }
    state::dispatch_x(this, x, y, z, flags & USE_THREAD_DIMENSIONS != 0);
}

/// `BeginQuery(heap, type, index)`: an occlusion query runs on the host
/// (`crate::query`).
extern "system" fn begin_query(this: This, heap: This, kind: u32, index: u32) {
    note_work(this, W_QUERY);
    maybe_cut(this, begin_query_units(crate::host::is_intel()));
    if let Some(host) = host_list(this) {
        crate::query::begin(host, heap, kind, index);
    }
}

/// `EndQuery(heap, type, index)`, likewise.
extern "system" fn end_query(this: This, heap: This, kind: u32, index: u32) {
    note_work(this, W_QUERY);
    if let Some(host) = host_list(this) {
        crate::query::end(host, heap, kind, index);
    }
}

/// `ResolveQueryData(heap, type, first, count, buffer, offset)`: writes
/// each query's result into the buffer once the list has run. Occlusion
/// counts (0) of an occlusion heap are the answers the host counted
/// (`crate::query`), each as it is when this list has run: the lists that
/// counted them ran before it. Otherwise timestamps (type 2) are the GPU
/// clock then; occlusion counts of a heap the layer does not answer say a
/// million samples passed and binary occlusion (1) visible, so nothing is
/// culled by a query.
/// shortcut: timestamps, binary occlusion and pipeline statistics are not
/// run on the host GPU; their results are plausible values, not measured
/// ones (time spans come out as the submission's length). The title
/// resolves none of them.
extern "system" fn resolve_queries(
    this: This,
    heap: This,
    kind: u32,
    first: u32,
    count: u32,
    buffer: This,
    offset: u64,
) {
    note_work(this, W_QUERY);
    let _zone = larp_tracy::zone_fine!("list: resolve queries");
    use crate::query::{BINARY_OCCLUSION as BINARY, OCCLUSION, PIPELINE_STATISTICS, TIMESTAMP};
    let Some((data, size)) = crate::resource::buffer_bytes(buffer) else {
        return;
    };
    if let Some((answers, at)) = crate::query::resolved(heap, kind, first, count) {
        if offset + at.len() as u64 * 8 > size {
            return;
        }
        if let Some(list) = host_list(this) {
            list.queries().hold(&answers);
        }
        for (i, index) in at.enumerate() {
            let from = answers.answer(index);
            // SAFETY: inside the buffer, checked above.
            let to = unsafe { data.add((offset + i as u64 * 8) as usize) };
            defer_write(this, to as u64, Written::Answer(from), 8);
        }
        return;
    }
    let (what, bytes) = match kind {
        OCCLUSION => (Written::Value(1 << 20), 8),
        BINARY => (Written::Value(1), 8),
        TIMESTAMP => (Written::GpuTimestamp, 8),
        PIPELINE_STATISTICS => (Written::Value(0), 88),
        _ => (Written::Value(0), 16),
    };
    if offset + u64::from(count) * bytes > size {
        return;
    }
    for i in 0..u64::from(count) {
        // Wider results are written as 8-byte pieces.
        for piece in 0..bytes / 8 {
            // SAFETY: inside the buffer, checked above.
            let at = unsafe { data.add((offset + i * bytes + piece * 8) as usize) };
            let what = if piece == 0 { what } else { Written::Value(0) };
            defer_write(this, at as u64, what, 8);
        }
    }
}

/// IUnknown 3, object 4, device child 1, allocator 2.
static ALLOCATOR_FUNCTIONS: Table<24> = {
    let mut f = object::d3d12_object(object::missing_table::<ALLOCATOR, 24>());
    f[0] = allocator_query as *const ();
    f[2] = allocator_release as *const ();
    f[7] = object::parent_device as *const (); // 0x38
    f[8] = allocator_reset as *const (); // 0x40
    f[9] = object::ignore as *const (); // 0x48 allocation callback
    Table(f)
};

extern "system" fn set_pipeline(this: This, pipeline: This) {
    let _zone = larp_tracy::zone_fine!("list: set pipeline");
    crate::pipeline::bound(pipeline);
    state_only(this, |_, state| state.set_pipeline(pipeline));
}

/// Pipeline syncs `(flags, control, address, size)`: the cache
/// write-back or invalidate (vt+0x418 on newer lists) and the wait for
/// earlier work (vt+0x420) of the title's setup lists, and one cache action
/// a list after a texture is created.
/// The title orders no shader write before a read with a sync (it
/// uses barriers). The cache action records nothing (the host's barriers
/// make memory visible).
extern "system" fn sync_cache(this: This, flags: u32, control: u32, _address: u64, _size: u64) {
    #[cfg(feature = "diagnostics")]
    if let Some(list) = host_list(this) {
        crate::barriers::sync_seen(list, true, flags, control, "nothing recorded");
    }
    let _ = (this, flags, control);
}

/// The wait for earlier work of the pipeline syncs ([`sync_cache`]): a
/// global barrier ALL / COMMON to ALL / COMMON (`crate::barriers::sync_wait`).
extern "system" fn sync_wait(this: This, flags: u32, control: u32, _address: u64, _size: u64) {
    note_work(this, W_BARRIER);
    if !this.is_null() {
        // SAFETY: the title passes one of our lists.
        unsafe { &*this.cast::<List>() }.syncs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    maybe_cut_state(this, ImmediateStateOp::SyncWait);
    if let Some(list) = host_list(this) {
        list.leave_mesh();
        #[cfg(feature = "diagnostics")]
        crate::barriers::sync_seen(list, false, flags, control, "a global barrier ALL>ALL access COMMON>COMMON");
        crate::barriers::sync_wait(list);
        #[cfg(feature = "diagnostics")]
        crate::barriers::title_ordered_indirect(list);
    }
    let _ = (this, flags, control);
}

/// Reset with console flags `(allocator, pipeline, flags)`; the flags only
/// tune the console's command memory.
extern "system" fn reset_x(this: This, allocator: This, pipeline: This, _flags: u32) -> HRESULT {
    reset(this, allocator, pipeline)
}

/// Newer lists' 0x4a0 `(size, alignment) -> pointer`: memory the list
/// owns until it is reset, which the CPU writes and the GPU reads at the
/// same address; null on failure. The title's BVH builder puts
/// its instance descriptions and its per-geometry records there and binds
/// them as root views (and wrote through our old `E_NOTIMPL` as a
/// pointer). The block is ours, from our heap: the list's state is told
/// its range, and a root view bound inside it takes the block's bytes
/// (`crate::draw::State::upload_block`).
extern "system" fn allocate_upload(this: This, size: u32, alignment: u32) -> *mut u8 {
    let _zone = larp_tracy::zone_fine!("list: allocate upload");
    // (both 32 bits wide: the upper halves of their registers are not the title's)
    let (size, align) = (u64::from(size), (alignment as usize).max(16));
    let Some(len) = usize::try_from(size).ok().and_then(|s| s.checked_add(align)) else {
        return std::ptr::null_mut();
    };
    if this.is_null() || !align.is_power_of_two() {
        return std::ptr::null_mut();
    }
    let mut block = vec![0u8; len];
    let start = block.as_mut_ptr();
    // SAFETY: the offset is below `align`, so `size` bytes fit after it.
    let at = unsafe { start.add(start.align_offset(align)) };
    // SAFETY: the title passes one of our lists.
    let uploads = unsafe { &(*this.cast::<List>()).uploads };
    // Moving the vector keeps its heap block where it is.
    uploads.lock().unwrap_or_else(|e| e.into_inner()).push(block);
    state_only(this, |_, s| s.upload_block(at as u64, size));
    at
}

/// Draw state the host has no use for (root signatures: ours come with
/// the pipeline; depth order and shading rate hints): any arguments,
/// nothing returned.
extern "system" fn ignored_state(_: This) {}

/// The title's draw state (decision 0007, step 3), kept for its draws or
/// set on the host list at once. Without a host GPU these do nothing.
mod state {
    use super::{This, state_only};
    use crate::draw::{IndexView, VertexView};
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;

    /// `count` items at `items`, or none.
    fn items<'a, T>(items: *const T, count: u32) -> &'a [T] {
        if items.is_null() || count == 0 {
            return &[];
        }
        // SAFETY: the title passes `count` items.
        unsafe { std::slice::from_raw_parts(items, count as usize) }
    }

    pub(super) extern "system" fn topology(this: This, topology: u32) {
        if !super::setter_dedup_enabled() {
            super::maybe_cut_state(this, super::ImmediateStateOp::Topology);
            state_only(this, |list, s| s.set_topology(list, topology));
            return;
        }
        super::record_immediate_state(
            this,
            super::ImmediateStateOp::Topology,
            true,
            |list, s| s.try_skip_topology(list, topology),
            |list, s| s.set_topology_direct(list, topology),
        );
    }
    pub(super) extern "system" fn viewports(
        this: This,
        count: u32,
        viewports: *const D3D12_VIEWPORT,
    ) {
        // (Through the draw state, which keeps them for the host list
        // that continues this one after a cut: `State::replay`.)
        let slice = items(viewports, count);
        if !super::setter_dedup_enabled() {
            if count > 0 {
                super::maybe_cut_state(this, super::ImmediateStateOp::Viewports);
            }
            state_only(this, |list, s| s.set_viewports(list, slice));
            return;
        }
        super::record_immediate_state(
            this,
            super::ImmediateStateOp::Viewports,
            count > 0,
            |_, s| s.try_skip_viewports(slice),
            |list, s| s.set_viewports_direct(list, slice),
        );
    }
    pub(super) extern "system" fn scissors(this: This, count: u32, rects: *const RECT) {
        let slice = items(rects, count);
        if !super::setter_dedup_enabled() {
            if count > 0 {
                super::maybe_cut_state(this, super::ImmediateStateOp::Scissors);
            }
            state_only(this, |list, s| s.set_scissors(list, slice));
            return;
        }
        super::record_immediate_state(
            this,
            super::ImmediateStateOp::Scissors,
            count > 0,
            |_, s| s.try_skip_scissors(slice),
            |list, s| s.set_scissors_direct(list, slice),
        );
    }
    pub(super) extern "system" fn blend_factor(this: This, factor: *const [f32; 4]) {
        // SAFETY: the title passes four floats or null.
        let factor = unsafe { factor.as_ref() };
        if !super::setter_dedup_enabled() {
            super::maybe_cut_state(this, super::ImmediateStateOp::BlendFactor);
            state_only(this, |list, s| s.set_blend_factor(list, factor));
            return;
        }
        super::record_immediate_state(
            this,
            super::ImmediateStateOp::BlendFactor,
            true,
            |_, s| s.try_skip_blend_factor(factor),
            |list, s| s.set_blend_factor_direct(list, factor),
        );
    }
    pub(super) extern "system" fn stencil_ref(this: This, reference: u32) {
        if !super::setter_dedup_enabled() {
            super::maybe_cut_state(this, super::ImmediateStateOp::StencilRef);
            state_only(this, |list, s| s.set_stencil_ref(list, reference));
            return;
        }
        super::record_immediate_state(
            this,
            super::ImmediateStateOp::StencilRef,
            true,
            |_, s| s.try_skip_stencil_ref(reference),
            |list, s| s.set_stencil_ref_direct(list, reference),
        );
    }
    pub(super) extern "system" fn depth_bounds(this: This, min: f32, max: f32) {
        if !super::setter_dedup_enabled() {
            super::maybe_cut_state(this, super::ImmediateStateOp::DepthBounds);
            state_only(this, |list, s| s.set_depth_bounds(list, min, max));
            return;
        }
        super::record_immediate_state(
            this,
            super::ImmediateStateOp::DepthBounds,
            true,
            |_, s| s.try_skip_depth_bounds(min, max),
            |list, s| s.set_depth_bounds_direct(list, min, max),
        );
    }
    pub(super) extern "system" fn quad_mask(this: This, mask: u64) {
        state_only(this, |_, s| s.set_quad_mask(mask));
    }
    pub(super) extern "system" fn heaps(this: This, count: u32, heaps: *const This) {
        state_only(this, |_, s| s.set_heaps(items(heaps, count)));
    }
    pub(super) extern "system" fn compute_table(this: This, slot: u32, handle: u64) {
        let _zone = larp_tracy::zone_fine!("list: table");
        state_only(this, |_, s| s.set_table(true, slot, handle));
    }
    pub(super) extern "system" fn graphics_table(this: This, slot: u32, handle: u64) {
        let _zone = larp_tracy::zone_fine!("list: table");
        state_only(this, |_, s| s.set_table(false, slot, handle));
    }
    pub(super) extern "system" fn compute_constant(this: This, slot: u32, value: u32, offset: u32) {
        state_only(this, |_, s| s.set_constants(true, slot, &[value], offset));
    }
    pub(super) extern "system" fn graphics_constant(
        this: This,
        slot: u32,
        value: u32,
        offset: u32,
    ) {
        state_only(this, |_, s| s.set_constants(false, slot, &[value], offset));
    }
    pub(super) extern "system" fn compute_constants(
        this: This,
        slot: u32,
        count: u32,
        values: *const u32,
        offset: u32,
    ) {
        let _zone = larp_tracy::zone_fine!("list: constants");
        state_only(this, |_, s| {
            s.set_constants(true, slot, items(values, count), offset)
        });
    }
    pub(super) extern "system" fn graphics_constants(
        this: This,
        slot: u32,
        count: u32,
        values: *const u32,
        offset: u32,
    ) {
        let _zone = larp_tracy::zone_fine!("list: constants");
        state_only(this, |_, s| {
            s.set_constants(false, slot, items(values, count), offset)
        });
    }
    /// Root constant buffer, shader resource and unordered access views.
    pub(super) extern "system" fn compute_view(this: This, slot: u32, address: u64) {
        let _zone = larp_tracy::zone_fine!("list: root view");
        #[cfg(feature = "diagnostics")]
        crate::writers::view(true, slot, address, false);
        state_only(this, |_, s| s.set_view(true, slot, address, 0));
    }
    pub(super) extern "system" fn graphics_view(this: This, slot: u32, address: u64) {
        let _zone = larp_tracy::zone_fine!("list: root view");
        #[cfg(feature = "diagnostics")]
        crate::writers::view(false, slot, address, false);
        state_only(this, |_, s| s.set_view(false, slot, address, 0));
    }
    /// The size the engine's setter stored for a root view bound now on
    /// this thread (`crate::rootsize::bound`; 0: none, and always 0 on a
    /// build without the hooks): it goes with the view to the draws that
    /// use it. Diagnostics: the bind is counted, and with
    /// `LARP_WRITERS=1` its binder noted, apart if the hooks are in and
    /// gave no size.
    fn root_size(compute: bool, uav: bool, slot: u32, address: u64) -> u64 {
        let size = crate::rootsize::bound(compute, uav, slot, address);
        #[cfg(feature = "diagnostics")]
        {
            let sizeless = crate::rootsize::is_hooked() && address != 0 && size.is_none();
            crate::writers::view(compute, slot, address, sizeless);
        }
        size.unwrap_or(0)
    }
    /// Root shader resource and unordered access views have entries of
    /// their own: bound as the views above, with the size the engine has
    /// for a shader resource view (`crate::rootsize`).
    pub(super) extern "system" fn compute_srv(this: This, slot: u32, address: u64) {
        let _zone = larp_tracy::zone_fine!("list: root view");
        let size = root_size(true, false, slot, address);
        state_only(this, |_, s| s.set_view(true, slot, address, size));
    }
    pub(super) extern "system" fn graphics_srv(this: This, slot: u32, address: u64) {
        let _zone = larp_tracy::zone_fine!("list: root view");
        let size = root_size(false, false, slot, address);
        state_only(this, |_, s| s.set_view(false, slot, address, size));
    }
    pub(super) extern "system" fn compute_uav(this: This, slot: u32, address: u64) {
        let _zone = larp_tracy::zone_fine!("list: root view");
        let size = root_size(true, true, slot, address);
        state_only(this, |_, s| s.set_view(true, slot, address, size));
    }
    pub(super) extern "system" fn graphics_uav(this: This, slot: u32, address: u64) {
        let _zone = larp_tracy::zone_fine!("list: root view");
        let size = root_size(false, true, slot, address);
        state_only(this, |_, s| s.set_view(false, slot, address, size));
    }
    pub(super) extern "system" fn index_buffer(this: This, view: *const IndexView) {
        let _zone = larp_tracy::zone_fine!("list: index buffer");
        // SAFETY: the title passes a view or null.
        state_only(this, |_, s| s.set_index_buffer(unsafe { view.as_ref() }));
    }
    pub(super) extern "system" fn vertex_buffers(
        this: This,
        start: u32,
        count: u32,
        views: *const VertexView,
    ) {
        let _zone = larp_tracy::zone_fine!("list: vertex buffers");
        state_only(this, |_, s| {
            if views.is_null() {
                s.clear_vertex_buffers(start, count);
            } else {
                s.set_vertex_buffers(start, items(views, count));
            }
        });
    }
    /// `(count, handles, one range, depth)`: with one range, the handles
    /// follow the first at the render target view size (128 bytes).
    pub(super) extern "system" fn targets(
        this: This,
        count: u32,
        handles: *const u64,
        one_range: i32,
        depth: *const u64,
    ) {
        let _zone = larp_tracy::zone_fine!("list: targets");
        // A copy of the handles, on the stack up to the eight targets a
        // list sets at most.
        let mut fixed = [0u64; 8];
        let more: Vec<u64>;
        let handles: &[u64] = if one_range != 0 && !handles.is_null() {
            // SAFETY: the title passes the first handle.
            let first = unsafe { *handles };
            match fixed.get_mut(..count as usize) {
                Some(fixed) => {
                    for (i, h) in fixed.iter_mut().enumerate() {
                        *h = first + 128 * i as u64;
                    }
                    fixed
                }
                None => {
                    more = (0..u64::from(count)).map(|i| first + 128 * i).collect();
                    &more
                }
            }
        } else {
            let given = items(handles, count);
            match fixed.get_mut(..given.len()) {
                Some(fixed) => {
                    fixed.copy_from_slice(given);
                    fixed
                }
                None => {
                    more = given.to_vec();
                    &more
                }
            }
        };
        // SAFETY: the title passes a handle or null.
        let depth = unsafe { depth.as_ref() }.copied().unwrap_or(0);
        if !super::setter_dedup_enabled() {
            super::maybe_cut_state(this, super::ImmediateStateOp::Targets);
            state_only(this, |list, s| s.set_targets(list, handles, depth));
            return;
        }
        super::record_immediate_state(
            this,
            super::ImmediateStateOp::Targets,
            true,
            |_, s| s.try_skip_targets(handles, depth),
            |list, s| s.set_targets(list, handles, depth),
        );
    }
    pub(super) extern "system" fn draw(
        this: This,
        vertices: u32,
        instances: u32,
        first: u32,
        first_instance: u32,
    ) {
        let _zone = larp_tracy::zone_fine!("list: draw");
        super::count_draw();
        if crate::draw::State::is_empty_draw(vertices, instances) {
            super::record_zero_work_skip();
            return;
        }
        super::note_work(this, super::W_DRAW);
        super::maybe_cut(this, 4);
        state_only(this, |list, s| {
            s.draw(list, vertices, instances, first, first_instance)
        });
    }
    pub(super) extern "system" fn dispatch(this: This, x: u32, y: u32, z: u32) {
        let _zone = larp_tracy::zone_fine!("list: dispatch");
        super::count_dispatch();
        if crate::draw::State::is_empty_dispatch(x, y, z) {
            super::record_zero_work_skip();
            return;
        }
        super::note_work(this, super::W_DRAW);
        super::maybe_cut(this, 4);
        state_only(this, |list, s| s.dispatch(list, x, y, z, false));
    }
    /// `DispatchX`; `threads`: x, y and z count threads.
    pub(super) fn dispatch_x(this: This, x: u32, y: u32, z: u32, threads: bool) {
        super::count_dispatch();
        if crate::draw::State::is_empty_dispatch(x, y, z) {
            super::record_zero_work_skip();
            return;
        }
        super::note_work(this, super::W_DRAW);
        super::maybe_cut(this, 4);
        state_only(this, |list, s| s.dispatch(list, x, y, z, threads));
    }
    /// `DispatchMesh(x, y, z)` (List6).
    pub(super) extern "system" fn dispatch_mesh(this: This, x: u32, y: u32, z: u32) {
        let _zone = larp_tracy::zone_fine!("list: mesh dispatch");
        super::count_draw();
        if crate::draw::State::is_empty_mesh([x, y, z]) {
            super::record_zero_work_skip();
            return;
        }
        super::note_work(this, super::W_DRAW);
        super::maybe_cut_before_mesh(this);
        let mut drawn: Option<bool> = None;
        state_only(this, |list, s| {
            if s.dispatch_mesh(list, [x, y, z]) {
                drawn = Some(s.take_mesh_draw_kept());
            }
        });
        if let Some(kept) = drawn {
            super::maybe_cut_mesh(this, kept);
        }
    }
    /// `DispatchMeshX(x, flags, indirect arguments, payload)`.
    /// shortcut: dispatches whose group count is in GPU memory (indirect)
    /// are dropped; make them ExecuteIndirect when the title uses them.
    pub(super) extern "system" fn dispatch_mesh_x(
        this: This,
        x: u32,
        _flags: u64,
        indirect: u64,
        _payload: u64,
    ) {
        let _zone = larp_tracy::zone_fine!("list: mesh dispatch");
        super::count_draw();
        if indirect != 0 {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| tracing::warn!("mesh dispatches: an indirect one dropped (said once)"));
            return;
        }
        if crate::draw::State::is_empty_mesh([x, 1, 1]) {
            super::record_zero_work_skip();
            return;
        }
        super::note_work(this, super::W_DRAW);
        super::maybe_cut_before_mesh(this);
        let mut drawn: Option<bool> = None;
        state_only(this, |list, s| {
            if s.dispatch_mesh(list, [x, 1, 1]) {
                drawn = Some(s.take_mesh_draw_kept());
            }
        });
        if let Some(kept) = drawn {
            super::maybe_cut_mesh(this, kept);
        }
    }
    pub(super) extern "system" fn draw_indexed(
        this: This,
        indices: u32,
        instances: u32,
        first: u32,
        base: i32,
        first_instance: u32,
    ) {
        let _zone = larp_tracy::zone_fine!("list: draw");
        super::count_draw();
        if crate::draw::State::is_empty_draw(indices, instances) {
            super::record_zero_work_skip();
            return;
        }
        super::note_work(this, super::W_DRAW);
        super::maybe_cut(this, 4);
        state_only(this, |list, s| {
            s.draw_indexed(list, indices, instances, first, base, first_instance)
        });
    }
}

fn count_draw() {
    // Only the debug report of attempted commands reads these counters.
    // Leave the native-frame and optional card timing measurements alone.
    if cfg!(feature = "diagnostics") { DRAWS.fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
    crate::framewaits::happened(crate::framewaits::Then::Draw);
}

/// `ExecuteIndirect(signature, max count, arguments, offset, count buffer,
/// offset)`. The title's signatures (title+0x2479466)
/// hold one argument each: draw (stride 16), indexed draw (20), dispatch
/// (12), mesh dispatch (12), and the console's single-pass dispatch, type
/// 105 (stride 12: the three group counts; its flags live in the
/// signature, the title passes none), run as a plain dispatch. They run
/// through the host's indirect execution (`State::execute_indirect`).
/// shortcut: signatures that change root arguments are dropped (logged
/// once per signature).
extern "system" fn execute_indirect(
    this: This,
    signature: This,
    max: u32,
    arguments: This,
    offset: u64,
    count: This,
    count_offset: u64,
) {
    let _zone = larp_tracy::zone_fine!("list: ExecuteIndirect");
    count_draw();
    if crate::draw::State::is_empty_indirect(max) {
        record_zero_work_skip();
        return;
    }
    let Some((stride, args)) = crate::signature::layout(signature) else {
        return;
    };
    let args_buf = crate::resource::buffer_bytes(arguments).map(|(p, width)| crate::indirect::Buffer {
        base: p as u64,
        width,
        offset,
    });
    let count_buf = crate::resource::buffer_bytes(count).map(|(p, width)| crate::indirect::Buffer {
        base: p as u64,
        width,
        offset: count_offset,
    });
    let mut ran = false;
    if let ([[kind, ..]], Some(args_buf)) = (args, args_buf)
        && (count.is_null() || count_buf.is_some())
    {
        note_work(this, W_DRAW);
        const DISPATCH: u32 = 2;
        const DISPATCH_SINGLE: u32 = 105;
        const MESH: u32 = 10;
        let kind = if *kind == DISPATCH_SINGLE { DISPATCH } else { *kind };
        if kind == MESH {
            maybe_cut_before_mesh(this);
        } else {
            maybe_cut(this, 4);
        }
        let mut mesh_kept = false;
        state_only(this, |list, s| {
            ran = s.execute_indirect(list, (kind, stride, max), args_buf, count_buf);
            if ran && kind == MESH {
                mesh_kept = s.take_mesh_draw_kept();
            }
            if kind != DISPATCH {
                s.queried(list, ran);
            }
        });
        if ran && kind == MESH {
            maybe_cut_mesh(this, mesh_kept);
        }
    } else {
        #[cfg(feature = "diagnostics")]
        crate::pipeline::note_why(format!(
            "indirect signature {args:?}: arguments in a buffer {}, count in a buffer {}",
            args_buf.is_some(),
            count.is_null() || count_buf.is_some()
        ));
    }
    if ran {
        return;
    }
    INDIRECT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    static SEEN: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.contains(&(signature as usize)) {
        seen.push(signature as usize);
        tracing::warn!(
            stride,
            ?args,
            max,
            address = ?args_buf.map(|b| format!("{:#x}", b.base.wrapping_add(b.offset))),
            counted = !count.is_null(),
            "indirect execution: dropped (said once per signature)"
        );
    }
}

/// Indirect executions dropped since the last call.
pub(crate) fn take_indirect() -> u64 {
    INDIRECT.swap(0, std::sync::atomic::Ordering::Relaxed)
}
static INDIRECT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
fn count_dispatch() {
    if cfg!(feature = "diagnostics") { DISPATCHES.fetch_add(1, std::sync::atomic::Ordering::Relaxed); }
}
static DRAWS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DISPATCHES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Draws (any kind, mesh and indirect included) and compute dispatches
/// recorded since the last call.
pub(crate) fn take_counts() -> (u64, u64) {
    use std::sync::atomic::Ordering::Relaxed;
    (DRAWS.swap(0, Relaxed), DISPATCHES.swap(0, Relaxed))
}

/// A GPU wait for a memory value: the list's commands after it run when
/// the value at `address` compares as asked with `reference`. Only
/// 32-bit waits mask the observed word.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ValueWait {
    address: u64,
    comparison: u32,
    reference: u64,
    mask: Option<u32>,
}

impl ValueWait {
    /// Whether the memory holds what is waited for now.
    /// shortcut: the comparison codes are taken to be the comparison
    /// functions' (1 never .. 8 always, value against reference); one not
    /// known counts as met, and so does memory that is not mapped.
    ///
    /// The value is read through the kernel, which reports memory that is
    /// not there instead of faulting (as the copies of title memory are
    /// read, `crate::host::copy_mapped`). Asking Windows first whether the
    /// memory is committed (`VirtualQuery`) walks the page tables to the
    /// end of the region: the title keeps these values in a 1.1 GB
    /// allocation (0xd00000000), where one question took about 8 ms, and a
    /// queue asks at every submission and every signal, for each queue that
    /// stands at a wait (the title has five queues). That was
    /// 1.0-2.2 s of every cutscene frame on the thread that submits (several
    /// runs: "between its submissions ... kernel"; 47 of 110 looks at
    /// that thread in one run found it in this question).
    pub(crate) fn met(&self) -> bool {
        #[cfg(feature = "diagnostics")]
        let started = std::time::Instant::now();
        let met = self.holds();
        #[cfg(feature = "diagnostics")]
        {
            use crate::copystat::{C, add};
            add(C::WaitChecks, 1);
            add(C::WaitCheckNs, started.elapsed().as_nanos() as u64);
        }
        met
    }

    fn holds(&self) -> bool {
        let (address, bytes) = self.place();
        if address == 0 {
            return true;
        }
        // The low `bytes` bytes; the rest stays zero.
        let mut raw = [0u8; 8];
        if !crate::host::read_into(address as *const u8, &mut raw[..bytes]) {
            return true;
        }
        self.holds_for(u64::from_le_bytes(raw))
    }

    /// The raw value at the address now, if the memory is there: for the
    /// stall report.
    pub(crate) fn now(&self) -> Option<u64> {
        let (address, bytes) = self.place();
        let mut raw = [0u8; 8];
        (address != 0 && crate::host::read_into(address as *const u8, &mut raw[..bytes]))
            .then(|| u64::from_le_bytes(raw))
    }

    /// Where the value waited for is: address and bytes.
    pub(crate) fn place(&self) -> (usize, usize) {
        (self.address as usize, if self.mask.is_some() { 4 } else { 8 })
    }

    /// Whether the wait is met with `value` at its address.
    pub(crate) fn holds_for(&self, value: u64) -> bool {
        let value = self.mask.map_or(value, |mask| u64::from(value as u32 & mask));
        let reference = self.reference;
        match self.comparison {
            1 => false,
            2 => value < reference,
            3 => value == reference,
            4 => value <= reference,
            5 => value > reference,
            6 => value != reference,
            7 => value >= reference,
            _ => true,
        }
    }
}

fn wait_for(this: This, address: u64, comparison: u32, reference: u64, mask: Option<u32>) {
    note_work(this, W_WRITE);
    let _zone = larp_tracy::zone_fine!("list: wait for a memory value");
    let wait = ValueWait {
        address,
        comparison,
        reference,
        mask,
    };
    static SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    if SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 12 {
        tracing::debug!(
            address = format_args!("{address:#x}"),
            comparison,
            reference,
            ?mask,
            met = wait.met(),
            "command lists: a list waits for a memory value"
        );
    }
    #[cfg(feature = "diagnostics")]
    if let Some(host) = host_list(this) {
        crate::capture::op(std::ptr::from_ref(host) as usize, || {
            format!(
                "WAIT VALUE at {address:#x} comparison {comparison} reference {reference:#x} mask {mask:#x?} met {}",
                wait.met()
            )
        });
    }
    // The list is cut here, and the wait stands before what follows.
    cut(this, wait);
}
extern "system" fn wait_value(
    this: This,
    address: u64,
    comparison: u32,
    reference: u32,
    mask: u32,
    _flags: u32,
) {
    wait_for(this, address, comparison, u64::from(reference), Some(mask));
}
extern "system" fn wait_value64(
    this: This,
    address: u64,
    comparison: u32,
    reference: u64,
    _flags: u32,
) {
    wait_for(this, address, comparison, reference, None);
}

/// The enhanced barriers `(group count, groups)`: the title's barrier
/// groups, PC `D3D12_BARRIER_GROUP`s of buffer and texture barriers,
/// passed to the host: the buffer barriers as global barriers with their
/// syncs and accesses, the texture barriers on the textures' host copies,
/// which are in the layouts the title states (`crate::barriers`).
extern "system" fn barrier_groups(this: This, count: u32, groups: *const u8) {
    note_work(this, W_BARRIER);
    let _zone = larp_tracy::zone_fine!("list: barrier groups");
    // Diagnostics: counted.
    #[cfg(feature = "diagnostics")]
    if count > 0 {
        crate::copystat::add(crate::copystat::C::WaitsForGroups, 1);
    }
    if count == 0 {
        return;
    }
    let Some(direct) = host_list(this).map(crate::barriers::direct_list) else { return };
    let mut isolate = false;
    let _orders = crate::barriers::title_groups_on(direct, count, groups, |read| {
        if list_cut() > 0 {
            let intel = crate::host::is_intel();
            let commands = if intel {
                // leave_mesh may bind a root signature, PSO and optional fence.
                let mesh = host_list(this).is_some_and(|l| l.mesh_pipeline() != 0);
                read.host_commands().saturating_add(if mesh { 3 } else { 0 })
            } else {
                1
            };
            let units = barrier_groups_units(count, commands, intel);
            // Keep the Barrier and its generated work together. Above the
            // per-call cap, never pack other work into the same budget.
            isolate = intel && commands > BARRIER_MAX_UNITS;
            if isolate {
                charge_list(this, units, true);
            } else if units != 0 {
                maybe_cut(this, units);
            }
        }
        let list = host_list(this).expect("cut retains or replaces the recording list");
        list.leave_mesh();
        list
    });
    #[cfg(feature = "diagnostics")]
    if _orders && let Some(list) = host_list(this) {
        crate::barriers::title_ordered_indirect(list);
    }
    if isolate {
        charge_list(this, 0, true);
    }
}

/// The bottom-of-pipe value writes `(address, value, flush, flags)`, 32 and
/// 64 bits: made when the work recorded before them has run. Flag 1 writes
/// the GPU timestamp instead (64-bit form), flag 2 the system timestamp.
///
/// A value write into memory a value wait has named ends its host list
/// there ([`end_at_write`]): a queue waiting for it goes on when the work
/// recorded before it has run. Every write is stored in title memory when
/// its flight has run, later than its place and never earlier; for the
/// others that is all there is, which none of their readers can tell: no
/// queue waits for them, and the title's CPU reads them without a fence
/// (the clocks a few frames later for its frame statistics, the
/// watchdog's location markers at a crash).
extern "system" fn write32(this: This, address: u64, value: u32, _flush: u32, _flags: u32) {
    note_work(this, W_WRITE);
    crate::queues::write(crate::queues::WRITE_VALUE32);
    value_written(this, address, u64::from(value));
    write_value(this, address, Written::Value(u64::from(value)), 4);
}
extern "system" fn write64(this: This, address: u64, value: u64, _flush: u32, flags: u32) {
    note_work(this, W_WRITE);
    const GPU_TIMESTAMP: u32 = 1;
    const SYSTEM_TIMESTAMP: u32 = 2;
    let what = match flags {
        GPU_TIMESTAMP => Written::GpuTimestamp,
        SYSTEM_TIMESTAMP => Written::SystemTimestamp,
        _ => Written::Value(value),
    };
    crate::queues::write(match what {
        Written::GpuTimestamp => crate::queues::WRITE_GPU_CLOCK,
        Written::SystemTimestamp => crate::queues::WRITE_SYSTEM_CLOCK,
        _ => crate::queues::WRITE_VALUE64,
    });
    if let Written::Value(value) = what {
        value_written(this, address, value);
        write_value(this, address, what, 8);
    } else {
        defer_write(this, address, what, 8);
    }
}

/// A bottom-of-pipe value write: at its place if a value wait has named
/// its memory ([`end_at_write`]), else when its flight has run. Only where
/// submissions are sent ahead (`crate::host::late`): a submission that
/// runs at once has nothing in the air for a queue to wait behind.
fn write_value(this: This, address: u64, what: Written, bytes: usize) {
    if address != 0 && crate::host::late() && host_list(this).is_some() && waited(address, bytes) {
        crate::queues::write(crate::queues::WRITE_WAITED);
        end_at_write(this, address, what, bytes);
        return;
    }
    defer_write(this, address, what, bytes);
}

/// The title wrote a value at the bottom of the pipe (not a timestamp, not
/// a query result): listed (diagnostics).
fn value_written(this: This, address: u64, value: u64) {
    let _zone = larp_tracy::zone_fine!("list: write a value");
    if address == 0 || this.is_null() {
        return;
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = value;
    #[cfg(feature = "diagnostics")]
    if let Some(host) = host_list(this) {
        crate::capture::op(std::ptr::from_ref(host) as usize, || {
            format!("WRITE VALUE at {address:#x} value {value:#x}")
        });
    }
}

fn defer_write(this: This, address: u64, what: Written, bytes: usize) {
    if address == 0 {
        return;
    }
    if let Some(list) = host_list(this) {
        defer_write_on(list, address, what, bytes);
        return;
    }
    let _ = this;
    // Without a host GPU nothing runs later: write now.
    what.write(address as *mut u8, bytes);
}

/// [`defer_write`] into host list `list`.
fn defer_write_on(list: &crate::host::HostList, address: u64, what: Written, bytes: usize) {
    // At a piece's address (`crate::pieces`): not memory; refused (counted).
    if crate::pieces::holds(address, bytes as u64) {
        crate::pieces::refused(crate::pieces::Refused::ListWrite, address, bytes as u64);
        return;
    }
    // Into a buffer object of `crate::bufobj`'s class: it leaves the
    // class (the write lands in title memory).
    crate::bufobj::destination(address as usize, bytes);
    // Into memory the GPU owns: its host copy does not see it (said
    // once, counted).
    if crate::regions::touches_owned(address as usize, bytes) {
        crate::regions::refused(crate::regions::Refused::Write, address as usize, bytes);
    }
    list.defer_write(address as *mut u8, what, bytes);
}

fn replay_open_pix_if(list: &List, host: &crate::host::HostList, forward: bool) {
    if !forward {
        return;
    }
    for name in &list
        .open_events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .names
    {
        host.pix_begin_event(name);
    }
}

fn apply_pix_marker(this: This, marker: crate::pix::DecodedMarker) {
    apply_pix_marker_if(this, marker, crate::pix::forward_enabled());
}

fn apply_pix_marker_if(this: This, marker: crate::pix::DecodedMarker, forward: bool) {
    crate::pix::log_marker("list", &marker);
    if !forward || this.is_null() {
        return;
    }
    // SAFETY: `this` is non-null and points to one of our live `List`s.
    let list = unsafe { &*this.cast::<List>() };
    let Some(host) = list.host.as_ref() else {
        return;
    };
    match marker.kind {
        crate::pix::EventKind::SetMarker => host.pix_set_marker(&marker.name),
        crate::pix::EventKind::BeginEvent => {
            let mut open = list.open_events.lock().unwrap_or_else(|e| e.into_inner());
            if open.names.len() >= crate::pix::MAX_LIST_EVENT_DEPTH {
                open.overflow = open.overflow.saturating_add(1);
                return;
            }
            host.pix_begin_event(&marker.name);
            open.names.push(marker.name);
        }
        crate::pix::EventKind::EndEvent => {
            let mut open = list.open_events.lock().unwrap_or_else(|e| e.into_inner());
            if open.overflow > 0 {
                open.overflow -= 1;
                return;
            }
            if open.names.pop().is_some() {
                host.pix_end_event();
            }
        }
    }
}

extern "system" fn set_marker(
    this: This,
    metadata: u32,
    data: *const std::ffi::c_void,
    size: u32,
) {
    // SAFETY: caller passes `data` readable for `size` bytes (or null/0) while recording.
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
    // SAFETY: caller passes `data` readable for `size` bytes (or null/0) while recording.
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
    // SAFETY: caller passes `data` readable for `size` bytes (or null/0) while recording.
    if let Some(decoded) = unsafe { crate::pix::decode_gpu_marker_ptr(opcode, data, size) } {
        apply_pix_marker(this, decoded);
    }
}

extern "system" fn insert_timing_marker(_this: This, opcode: u8) {
    if crate::pix::enabled() {
        crate::pix::log_timing_marker("list", opcode);
    }
}

/// The list methods by their slot in older titles' lists (the 2020-era
/// layout): IUnknown 3, object 4, device child 1, list 1, graphics list 96
/// (59 as on PC, then console ones), then versions 1-6 (6 + 1 + 1 + 11 + 3
/// + 13): 140 slots.
const METHODS: [(usize, *const ()); 55] = [
    (0, list_query as *const ()),
    (2, list_release as *const ()),
    (7, object::parent_device as *const ()),      // 0x38
    (8, list_type as *const ()),                  // 0x40
    (9, close as *const ()),                      // 0x48
    (10, reset as *const ()),                     // 0x50
    (12, state::draw as *const ()),               // 0x60 instanced
    (13, state::draw_indexed as *const ()),       // 0x68 indexed
    (14, state::dispatch as *const ()),           // 0x70
    (15, copy_buffer_region as *const ()),        // 0x78
    (16, copy_texture_region as *const ()),       // 0x80
    (17, copy_resource as *const ()),             // 0x88
    (19, resolve as *const ()),                   // 0x98
    (20, state::topology as *const ()),           // 0xa0
    (21, state::viewports as *const ()),          // 0xa8
    (22, state::scissors as *const ()),           // 0xb0
    (23, state::blend_factor as *const ()),       // 0xb8
    (24, state::stencil_ref as *const ()),        // 0xc0
    (25, set_pipeline as *const ()),              // 0xc8
    (26, barrier as *const ()),                   // 0xd0
    (32, state::heaps as *const ()),              // 0x100
    (33, ignored_state as *const ()),             // 0x108 compute root signature
    (34, ignored_state as *const ()),             // 0x110 graphics root signature
    (35, state::compute_table as *const ()),      // 0x118
    (36, state::graphics_table as *const ()),     // 0x120
    (37, state::compute_constant as *const ()),   // 0x128
    (38, state::graphics_constant as *const ()),  // 0x130
    (39, state::compute_constants as *const ()),  // 0x138
    (40, state::graphics_constants as *const ()), // 0x140
    (41, state::compute_view as *const ()),       // 0x148 CBV
    (42, state::graphics_view as *const ()),      // 0x150 CBV
    (43, state::compute_srv as *const ()),        // 0x158 SRV
    (44, state::graphics_srv as *const ()),       // 0x160 SRV
    (45, state::compute_uav as *const ()),        // 0x168 UAV
    (46, state::graphics_uav as *const ()),       // 0x170 UAV
    (47, state::index_buffer as *const ()),       // 0x178
    (48, state::vertex_buffers as *const ()),     // 0x180
    (50, state::targets as *const ()),            // 0x190
    (51, clear_dsv as *const ()),                 // 0x198
    (52, clear_rtv as *const ()),                 // 0x1a0
    (56, set_marker as *const ()),                // 0x1c0 PIX SetMarker
    (57, begin_event as *const ()),               // 0x1c8 PIX BeginEvent
    (58, end_event as *const ()),                 // 0x1d0 PIX EndEvent
    (59, execute_indirect as *const ()),          // 0x1d8 indirect
    (60, copy_memory as *const ()),               // 0x1e0
    (68, state::depth_bounds as *const ()),       // 0x220 depth bounds
    (69, write32 as *const ()),                   // 0x228
    (70, write64 as *const ()),                   // 0x230
    (71, wait_value as *const ()),                // 0x238, 32 bits
    (72, wait_value64 as *const ()),              // 0x240, 64 bits
    (73, ignored_state as *const ()),             // 0x248 pixel shader depth order
    (83, copy_texture_region_x as *const ()),     // 0x298
    (84, copy_resource_x as *const ()),           // 0x2a0
    (124, ignored_state as *const ()),            // 0x3e0 shading rate
    (127, state::dispatch_mesh as *const ()),     // 0x3f8 mesh dispatch
];
/// The rest of [`METHODS`], kept apart only to stay readable.
const MORE_METHODS: [(usize, *const ()); 9] = [
    (28, begin_query as *const ()),            // 0xe0 BeginQuery
    (29, end_query as *const ()),              // 0xe8 EndQuery
    (30, resolve_queries as *const ()),        // 0xf0
    (78, dispatch_x as *const ()),             // 0x270
    (98, state::dispatch_mesh_x as *const ()), // 0x310
    (99, driver_hint as *const ()),            // 0x318
    // Pipeline syncs, 0x408 and 0x410 (0x418 and 0x420 on newer lists):
    // a cache action, a wait for earlier work.
    (129, sync_cache as *const ()),
    (130, sync_wait as *const ()),
    (137, reset_x as *const ()), // 0x448
];

/// Newer titles' lists (`ID3D12GraphicsCommandList` and
/// `ID3D12XboxDmaCommandList`) insert two PIX/marker methods right after
/// `SetMarker` (56 / 0x1c0), `BeginEvent` (57 / 0x1c8), and `EndEvent`
/// (58 / 0x1d0), and before `ExecuteIndirect`: slot 59 (0x1d8) =
/// `InsertGpuMarker` and slot 60 (0x1e0) = `InsertTimingMarker`. That shifts
/// `ExecuteIndirect` from 0x1d8 (59) to 0x1e8 (61) and every slot from
/// 0x1d8 (`>= 59`) on by `+2`, matching what is inferred from the title's
/// call shapes: `ExecuteIndirect` 0x1e8, bottom-of-pipe writes 0x238/0x240,
/// waits 0x248/0x250, depth bounds 0x230, shading rate 0x3f0/0x400, syncs
/// 0x418/0x420, `ResetX` 0x458 (asserts on failure).
const fn newer_slot(slot: usize) -> usize {
    if slot >= 59 { slot + 2 } else { slot }
}

/// Methods only newer titles' lists have. Slots 59/60 (`0x1d8`/`0x1e0`)
/// are Xbox `InsertGpuMarker` / `InsertTimingMarker`. `0x490` (146): the enhanced barrier
/// `(group count, groups)`, with 16-byte groups `(type, count, barriers)`
/// and 40-byte buffer barriers (title+0x95e0 builds them). `0x470` (142) `(u64)`:
/// the quad sample mask, sixteen bits of sample enables for each pixel of a
/// 2 x 2 quad, in place of the pipeline's sample mask until the next
/// pipeline set; the title sends it from its state flush before a draw, and
/// fades entities and cross-fades levels of detail with it.
/// Kept by the draw state
/// (`crate::draw::State::set_quad_mask`), which draws with a pipeline's
/// variant that kills the pixels it leaves out.
const NEWER_METHODS: [(usize, *const ()); 5] = [
    (59, insert_gpu_marker as *const ()),
    (60, insert_timing_marker as *const ()),
    (142, state::quad_mask as *const ()),
    (146, barrier_groups as *const ()),
    (148, allocate_upload as *const ()),
];

const fn list_table(newer: bool) -> [*const (); 160] {
    let mut f = object::d3d12_object(object::missing_table::<LIST, 160>());
    let mut i = 0;
    while i < METHODS.len() + MORE_METHODS.len() {
        let (slot, method) = if i < METHODS.len() {
            METHODS[i]
        } else {
            MORE_METHODS[i - METHODS.len()]
        };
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

/// Every slot up to the limit exists and logs, for the methods newer
/// titles add.
static LIST_FUNCTIONS: Table<160> = Table(list_table(false));
static NEWER_LIST_FUNCTIONS: Table<160> = Table(list_table(true));

#[cfg(test)]
mod wait_tests;

/// A copy of a subresource past the texture's last must not be recorded:
/// the layout lookup finds none, which is not the no-bracket path.
#[cfg(test)]
mod copy_bracket_tests {
    use super::{
        CopyBracket, List, NEWER_LIST_FUNCTIONS, OpenEvents, Part, This, copy_bracket,
        layout_in_parts,
    };
    use crate::barriers::{
        ACCESS_COPY_SOURCE, LAYOUT_COMMON, LAYOUT_COPY_DEST, LAYOUT_COPY_SOURCE,
        LAYOUT_UNDEFINED, LAYOUT_UNORDERED_ACCESS, SYNC_NONE, Texture, WHOLE, holds,
        resolve_subresource_layout,
    };
    use crate::host::pix_test_support::mock_host_list;
    use crate::object::Object;
    use crate::resource::HostTexture;

    fn test_list_with_parts(
        earlier: Vec<crate::host::HostList>,
        current: Option<crate::host::HostList>,
    ) -> Box<List> {
        Box::new(List {
            object: Object::new(&NEWER_LIST_FUNCTIONS),
            kind: 0,
            put: [0; 5],
            reserved: [0; 64],
            graphics_root_headers: [0; 128],
            compute_root_headers: [0; 128],
            pipeline_shadow: [0; 8],
            newer: [0; 256],
            uploads: Default::default(),
            host: current,
            state: Default::default(),
            earlier: earlier.into_iter().map(|host| Part { waits: Vec::new(), host }).collect(),
            gate: Vec::new(),
            taken: std::sync::atomic::AtomicBool::new(false),
            worked: std::sync::atomic::AtomicBool::new(false),
            syncs: std::sync::atomic::AtomicU32::new(0),
            open_events: std::sync::Mutex::new(OpenEvents::default()),
            cut_units: 0,
            work: std::sync::atomic::AtomicU8::new(0),
            closed: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn barrier_to(copy: &HostTexture, sub: [u32; 6], before: u32, after: u32) -> Texture {
        let [mut b, _] = crate::barriers::around(&copy.texture, sub, before, ACCESS_COPY_SOURCE);
        b.layout = [before, after];
        b
    }

    #[test]
    fn out_of_range_subresource_fails_closed() {
        // 2 mips * 3 array slices * 2 planes = 12 subresources.
        let shape = [2, 3, 2];
        let total = shape[0] * shape[1] * shape[2];
        let entries = [(WHOLE, LAYOUT_COPY_SOURCE)];

        // The last valid subresource has a layout that holds the copy's read.
        let last = resolve_subresource_layout(shape, LAYOUT_COMMON, entries, total - 1).unwrap();
        assert!(matches!(copy_bracket(Some(last)), CopyBracket::Unbracketed));

        // At and past mips * slices * planes there is no such subresource:
        // the copy must fail closed, not take the no-bracket path.
        for subresource in [total, total + 1, u32::MAX] {
            assert_eq!(resolve_subresource_layout(shape, LAYOUT_COMMON, entries, subresource), None);
            assert!(matches!(copy_bracket(None), CopyBracket::Invalid));
        }
    }

    #[test]
    fn copy_bracket_separates_held_and_unheld_layouts_from_invalid() {
        assert!(matches!(copy_bracket(None), CopyBracket::Invalid));
        for layout in [LAYOUT_COPY_SOURCE, LAYOUT_COMMON] {
            assert!(holds(layout, ACCESS_COPY_SOURCE));
            assert!(matches!(copy_bracket(Some(layout)), CopyBracket::Unbracketed));
        }
        for layout in [LAYOUT_COPY_DEST, LAYOUT_UNORDERED_ACCESS] {
            assert!(!holds(layout, ACCESS_COPY_SOURCE));
            assert!(matches!(copy_bracket(Some(layout)), CopyBracket::Around(l) if l == layout));
        }
    }

    #[test]
    fn layout_in_parts_tracks_barriers_across_cut_lists_and_fails_closed_out_of_range() {
        // 2 mips x 2 slices x 1 plane = 4 subresources, submitted in COMMON.
        let copy = HostTexture::mock_for_test([2, 2, 1], LAYOUT_COMMON);

        // Part 0 transitions the whole texture to COPY_DEST.
        let (part0, _log0) = mock_host_list();
        part0.stated(&copy, &barrier_to(&copy, WHOLE, LAYOUT_COMMON, LAYOUT_COPY_DEST), true, false);

        // Part 1 (after a cut) transitions only subresource 2 (mip 0, slice 1)
        // to UNORDERED_ACCESS; subresources 0, 1, 3 stay in COPY_DEST.
        let (part1, _log1) = mock_host_list();
        part1.stated(
            &copy,
            &barrier_to(&copy, [2, 0, 0, 0, 0, 0], LAYOUT_COPY_DEST, LAYOUT_UNORDERED_ACCESS),
            true,
            false,
        );

        // Part 2 (current host list after another cut) has no barriers for `copy`.
        let (part2, _log2) = mock_host_list();

        // Confirm current part alone misses earlier cuts, while `layout_after`
        // chains part0 -> part1 -> part2 accurately.
        assert_eq!(part2.layout_of_now(&copy, 0), Some(LAYOUT_COMMON));
        let after0 = part0.layout_after(&copy, 0, copy.layout_of(0).unwrap()).unwrap();
        assert_eq!(after0, LAYOUT_COPY_DEST);
        let after1 = part1.layout_after(&copy, 0, after0).unwrap();
        assert_eq!(after1, LAYOUT_COPY_DEST);
        assert_eq!(part2.layout_after(&copy, 0, after1), Some(LAYOUT_COPY_DEST));

        let mut list = test_list_with_parts(vec![part0, part1], Some(part2));
        let this: This = std::ptr::from_mut::<List>(&mut *list).cast();

        // Subresource 0 inherits part 0's COPY_DEST across two cuts -> bracketed.
        assert_eq!(layout_in_parts(this, &copy, 0), Some(LAYOUT_COPY_DEST));
        assert!(matches!(
            copy_bracket(layout_in_parts(this, &copy, 0)),
            CopyBracket::Around(LAYOUT_COPY_DEST)
        ));

        // Subresource 2 picks up part 1's UNORDERED_ACCESS -> bracketed from UAV.
        assert_eq!(layout_in_parts(this, &copy, 2), Some(LAYOUT_UNORDERED_ACCESS));
        assert!(matches!(
            copy_bracket(layout_in_parts(this, &copy, 2)),
            CopyBracket::Around(LAYOUT_UNORDERED_ACCESS)
        ));

        // Recording a COPY_SOURCE barrier in current part overrides earlier parts
        // for that subresource only.
        list.host.as_ref().unwrap().stated(
            &copy,
            &barrier_to(&copy, [1, 0, 0, 0, 0, 0], LAYOUT_COPY_DEST, LAYOUT_COPY_SOURCE),
            false,
            false,
        );
        assert_eq!(layout_in_parts(this, &copy, 1), Some(LAYOUT_COPY_SOURCE));
        assert!(matches!(
            copy_bracket(layout_in_parts(this, &copy, 1)),
            CopyBracket::Unbracketed
        ));
        assert_eq!(layout_in_parts(this, &copy, 3), Some(LAYOUT_COPY_DEST));

        // Out-of-range subresource returns None and CopyBracket::Invalid.
        for bad in [4, 5, u32::MAX] {
            assert_eq!(copy.layout_of(bad), None);
            assert_eq!(layout_in_parts(this, &copy, bad), None);
            assert!(matches!(copy_bracket(layout_in_parts(this, &copy, bad)), CopyBracket::Invalid));
        }

        // Null title list pointer fails closed.
        assert_eq!(layout_in_parts(core::ptr::null_mut(), &copy, 0), None);

        // Bracket around LAYOUT_UNDEFINED sets SYNC_NONE on both ends and records
        // into HostList::note_barrier_none cleanly.
        let [to_undef, from_undef] = crate::barriers::around(
            &copy.texture,
            [0, 0, 0, 0, 0, 0],
            LAYOUT_UNDEFINED,
            ACCESS_COPY_SOURCE,
        );
        assert_eq!(to_undef.sync[0], SYNC_NONE);
        assert_eq!(from_undef.sync[1], SYNC_NONE);
        list.host.as_ref().unwrap().note_barrier_none(
            &copy,
            to_undef.sync[0] == SYNC_NONE,
            from_undef.sync[1] == SYNC_NONE,
        );
    }

    #[test]
    fn layout_in_parts_handles_earlier_unheld_layout_then_current_none() {
        let copy = HostTexture::mock_for_test([1, 1, 1], LAYOUT_COPY_SOURCE);
        let (part0, _log0) = mock_host_list();
        part0.stated(
            &copy,
            &barrier_to(&copy, WHOLE, LAYOUT_COPY_SOURCE, LAYOUT_UNORDERED_ACCESS),
            true,
            false,
        );
        let (part1, _log1) = mock_host_list();

        let mut list = test_list_with_parts(vec![part0], Some(part1));
        let this: This = std::ptr::from_mut::<List>(&mut *list).cast();

        // Submitted layout was COPY_SOURCE (which holds COPY_SOURCE), but part 0
        // moved it to UNORDERED_ACCESS (which does not). Cut-list lookup must
        // bracket from UNORDERED_ACCESS instead of skipping the bracket.
        assert_eq!(layout_in_parts(this, &copy, 0), Some(LAYOUT_UNORDERED_ACCESS));
        assert!(matches!(
            copy_bracket(layout_in_parts(this, &copy, 0)),
            CopyBracket::Around(LAYOUT_UNORDERED_ACCESS)
        ));
    }

    #[test]
    fn subresource_copy_bracket_decision_handles_read_layouts_in_list_and_stale_cross_list() {
        use super::{
            copy_resource_src_bracket, resolve_subresource_copy_bracket,
            subresource_copy_bracket_layout,
        };
        use crate::barriers::{
            ACCESS_COPY_DEST, LAYOUT_DEPTH_STENCIL_READ, LAYOUT_DIRECT_SHADER_RESOURCE,
            LAYOUT_GENERIC_READ, LAYOUT_SHADER_RESOURCE,
        };
        const LAYOUT_RENDER_TARGET: u32 = 2;
        const LAYOUT_DEPTH_STENCIL_WRITE: u32 = 4;

        // COPY_SOURCE: brackets SHADER_RESOURCE, DIRECT_SHADER_RESOURCE, and
        // DEPTH_STENCIL_READ both when stated in-list and via submitted read fallback.
        for layout in [
            LAYOUT_SHADER_RESOURCE,
            LAYOUT_DIRECT_SHADER_RESOURCE,
            LAYOUT_DEPTH_STENCIL_READ,
        ] {
            assert_eq!(
                subresource_copy_bracket_layout(None, Some(layout), ACCESS_COPY_SOURCE),
                Some(layout)
            );
            assert_eq!(
                subresource_copy_bracket_layout(Some(layout), Some(LAYOUT_COMMON), ACCESS_COPY_SOURCE),
                Some(layout)
            );
        }

        // COPY_SOURCE: skips layouts that already hold COPY_SOURCE.
        for layout in [LAYOUT_GENERIC_READ, LAYOUT_COPY_SOURCE, LAYOUT_COMMON] {
            assert_eq!(
                subresource_copy_bracket_layout(None, Some(layout), ACCESS_COPY_SOURCE),
                None
            );
            assert_eq!(
                subresource_copy_bracket_layout(Some(layout), Some(LAYOUT_SHADER_RESOURCE), ACCESS_COPY_SOURCE),
                None
            );
        }

        // COPY_SOURCE: NEVER brackets from stale non-read cross-list submitted
        // layout when `in_list` is empty (parallel secondary command lists).
        for stale in [
            LAYOUT_RENDER_TARGET,
            LAYOUT_UNORDERED_ACCESS,
            LAYOUT_COPY_DEST,
            LAYOUT_DEPTH_STENCIL_WRITE,
        ] {
            assert_eq!(
                subresource_copy_bracket_layout(None, Some(stale), ACCESS_COPY_SOURCE),
                None
            );
            // When explicitly stated in THIS list, non-COPY_SOURCE layouts ARE bracketed.
            assert_eq!(
                subresource_copy_bracket_layout(Some(stale), Some(LAYOUT_COMMON), ACCESS_COPY_SOURCE),
                Some(stale)
            );
        }

        // COPY_DEST: NEVER brackets from stale cross-list submitted layout when
        // `in_list` is empty; brackets only when stated in-list as non-COPY_DEST.
        for stale in [
            LAYOUT_RENDER_TARGET,
            LAYOUT_SHADER_RESOURCE,
            LAYOUT_DEPTH_STENCIL_WRITE,
            LAYOUT_UNORDERED_ACCESS,
        ] {
            assert_eq!(
                subresource_copy_bracket_layout(None, Some(stale), ACCESS_COPY_DEST),
                None
            );
            assert_eq!(
                subresource_copy_bracket_layout(Some(stale), Some(LAYOUT_COMMON), ACCESS_COPY_DEST),
                Some(stale)
            );
        }
        for held in [LAYOUT_COPY_DEST, LAYOUT_COMMON] {
            assert_eq!(
                subresource_copy_bracket_layout(Some(held), Some(LAYOUT_RENDER_TARGET), ACCESS_COPY_DEST),
                None
            );
        }

        // Out-of-range subresource (`submitted == None`) never brackets.
        assert_eq!(
            subresource_copy_bracket_layout(Some(LAYOUT_SHADER_RESOURCE), None, ACCESS_COPY_SOURCE),
            None
        );
        assert_eq!(
            subresource_copy_bracket_layout(Some(LAYOUT_RENDER_TARGET), None, ACCESS_COPY_DEST),
            None
        );

        // End-to-end across a list cut via `carry_entries_to`:
        let copy = HostTexture::mock_for_test([2, 1, 1], LAYOUT_RENDER_TARGET);
        let (part0, _log0) = mock_host_list();
        part0.stated(
            &copy,
            &barrier_to(&copy, [0, 0, 0, 0, 0, 0], LAYOUT_RENDER_TARGET, LAYOUT_SHADER_RESOURCE),
            false,
            false,
        );
        let (part1, _log1) = mock_host_list();
        part0.carry_entries_to(&part1);
        // Subresource 0 was transitioned in part0 -> bracketed for both COPY_SOURCE and COPY_DEST.
        assert_eq!(
            resolve_subresource_copy_bracket(&part1, &copy, 0, ACCESS_COPY_SOURCE),
            Some(LAYOUT_SHADER_RESOURCE)
        );
        assert_eq!(
            resolve_subresource_copy_bracket(&part1, &copy, 0, ACCESS_COPY_DEST),
            Some(LAYOUT_SHADER_RESOURCE)
        );
        // Subresource 1 was NOT named in-list and submitted is non-read RENDER_TARGET -> never bracketed.
        assert_eq!(
            resolve_subresource_copy_bracket(&part1, &copy, 1, ACCESS_COPY_SOURCE),
            None
        );
        assert_eq!(
            resolve_subresource_copy_bracket(&part1, &copy, 1, ACCESS_COPY_DEST),
            None
        );

        // `copy_resource_src_bracket`: Intel brackets all non-COPY_SOURCE layouts;
        // non-Intel enhanced-barrier hosts bracket only SRV / DEPTH_STENCIL_READ.
        for layout in [
            LAYOUT_SHADER_RESOURCE,
            LAYOUT_DIRECT_SHADER_RESOURCE,
            LAYOUT_DEPTH_STENCIL_READ,
        ] {
            assert_eq!(copy_resource_src_bracket(Some(layout), true), Some(layout));
            assert_eq!(copy_resource_src_bracket(Some(layout), false), Some(layout));
        }
        for write_layout in [
            LAYOUT_DEPTH_STENCIL_WRITE,
            LAYOUT_RENDER_TARGET,
            LAYOUT_UNORDERED_ACCESS,
        ] {
            assert_eq!(copy_resource_src_bracket(Some(write_layout), true), Some(write_layout));
            assert_eq!(copy_resource_src_bracket(Some(write_layout), false), None);
        }
        for held in [LAYOUT_GENERIC_READ, LAYOUT_COPY_SOURCE, LAYOUT_COMMON] {
            assert_eq!(copy_resource_src_bracket(Some(held), true), None);
            assert_eq!(copy_resource_src_bracket(Some(held), false), None);
        }
        assert_eq!(copy_resource_src_bracket(None, true), None);
        assert_eq!(copy_resource_src_bracket(None, false), None);
    }
    #[test]
    fn subresource_copy_bracket_never_brackets_undefined() {
        use super::subresource_copy_bracket_layout;
        use crate::barriers::{
            ACCESS_COPY_DEST, ACCESS_COPY_SOURCE, LAYOUT_COMMON, LAYOUT_SHADER_RESOURCE,
            LAYOUT_UNDEFINED,
        };

        for access in [ACCESS_COPY_DEST, ACCESS_COPY_SOURCE] {
            for submitted in [LAYOUT_COMMON, LAYOUT_SHADER_RESOURCE, LAYOUT_UNDEFINED] {
                assert_eq!(
                    subresource_copy_bracket_layout(Some(LAYOUT_UNDEFINED), Some(submitted), access),
                    None
                );
            }
            assert_eq!(
                subresource_copy_bracket_layout(None, Some(LAYOUT_UNDEFINED), access),
                None
            );
        }
    }
}

#[cfg(test)]
mod pix_table_tests {
    use super::*;
    use crate::host::pix_test_support::{MockListPixOp, mock_host_list};
    use crate::pix::{DecodedMarker, EventKind, MAX_LIST_EVENT_DEPTH, MarkerColor};

    pub(super) fn test_list(host: crate::host::HostList) -> Box<List> {
        Box::new(List {
            object: Object::new(&NEWER_LIST_FUNCTIONS),
            kind: 0,
            put: [0; 5],
            reserved: [0; 64],
            graphics_root_headers: [0; 128],
            compute_root_headers: [0; 128],
            pipeline_shadow: [0; 8],
            newer: [0; 256],
            uploads: Default::default(),
            host: Some(host),
            state: Default::default(),
            earlier: Vec::new(),
            gate: Vec::new(),
            taken: std::sync::atomic::AtomicBool::new(false),
            worked: std::sync::atomic::AtomicBool::new(false),
            syncs: std::sync::atomic::AtomicU32::new(0),
            open_events: std::sync::Mutex::new(OpenEvents::default()),
            cut_units: 0,
            work: std::sync::atomic::AtomicU8::new(0),
            closed: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn marker(kind: EventKind, name: &str) -> DecodedMarker {
        DecodedMarker {
            kind,
            name: name.to_owned(),
            color: MarkerColor::None,
            timestamp: 0,
        }
    }

    #[test]
    fn old_and_newer_list_marker_slots_match_title_layout() {
        let older = list_table(false);
        assert_eq!(older[56], set_marker as *const ());
        assert_eq!(older[57], begin_event as *const ());
        assert_eq!(older[58], end_event as *const ());
        assert_eq!(older[59], execute_indirect as *const ());
        assert_eq!(older[60], copy_memory as *const ());

        let newer = list_table(true);
        assert_eq!(newer[56], set_marker as *const ());
        assert_eq!(newer[57], begin_event as *const ());
        assert_eq!(newer[58], end_event as *const ());
        assert_eq!(newer[59], insert_gpu_marker as *const ());
        assert_eq!(newer[60], insert_timing_marker as *const ());
        assert_eq!(newer[61], execute_indirect as *const ());
        assert_eq!(newer[62], copy_memory as *const ());
        assert_eq!(newer[142], state::quad_mask as *const ());
        assert_eq!(newer[146], barrier_groups as *const ());
        assert_eq!(newer[148], allocate_upload as *const ());
    }

    #[test]
    fn replay_open_pix_restores_scopes_across_cut_and_end_at_write() {
        let (part0, log0) = mock_host_list();
        let mut list = test_list(part0);
        let this: This = std::ptr::from_mut::<List>(&mut *list).cast();

        apply_pix_marker_if(this, marker(EventKind::BeginEvent, "Frame"), true);
        apply_pix_marker_if(this, marker(EventKind::BeginEvent, "Shadows"), true);
        apply_pix_marker_if(this, marker(EventKind::SetMarker, "Cascade0"), true);

        // Touch part0 so `cut` splits the recording instead of merging into `gate`.
        let mut scratch_word: u64 = 0;
        let scratch_addr = (&raw mut scratch_word) as u64;
        list.host
            .as_ref()
            .unwrap()
            .defer_write(scratch_addr as *mut u8, Written::Value(1), 4);

        let (part1, log1) = mock_host_list();
        let zero_wait = ValueWait {
            address: 0,
            comparison: 0,
            reference: 0,
            mask: None,
        };
        cut_with(this, zero_wait, true, || Some(part1));

        // Part 0 closed with 2 balanced EndEvents; Part 1 immediately replayed
        // both open BeginEvent scopes in stack order.
        log0.assert_no_failures();
        assert_eq!(
            *log0.ops.lock().unwrap(),
            vec![
                MockListPixOp::BeginEvent("Frame".to_owned()),
                MockListPixOp::BeginEvent("Shadows".to_owned()),
                MockListPixOp::SetMarker("Cascade0".to_owned()),
                MockListPixOp::EndEvent,
                MockListPixOp::EndEvent,
                MockListPixOp::Close,
            ]
        );
        assert_eq!(list.host.as_ref().unwrap().pix_depth(), 2);
        log1.assert_no_failures();
        assert_eq!(
            *log1.ops.lock().unwrap(),
            vec![
                MockListPixOp::BeginEvent("Frame".to_owned()),
                MockListPixOp::BeginEvent("Shadows".to_owned()),
            ]
        );

        // Close "Shadows" and open "Lighting" on Part 1, then split via `end_at_write`.
        apply_pix_marker_if(this, DecodedMarker::end_event(), true);
        apply_pix_marker_if(this, marker(EventKind::BeginEvent, "Lighting"), true);
        let (part2, log2) = mock_host_list();
        end_at_write_with(this, scratch_addr, Written::Value(2), 4, true, || {
            Some(part2)
        });

        log1.assert_no_failures();
        assert_eq!(
            *log1.ops.lock().unwrap(),
            vec![
                MockListPixOp::BeginEvent("Frame".to_owned()),
                MockListPixOp::BeginEvent("Shadows".to_owned()),
                MockListPixOp::EndEvent,
                MockListPixOp::BeginEvent("Lighting".to_owned()),
                MockListPixOp::EndEvent,
                MockListPixOp::EndEvent,
                MockListPixOp::Close,
            ]
        );
        assert_eq!(list.host.as_ref().unwrap().pix_depth(), 2);
        log2.assert_no_failures();
        assert_eq!(
            *log2.ops.lock().unwrap(),
            vec![
                MockListPixOp::BeginEvent("Frame".to_owned()),
                MockListPixOp::BeginEvent("Lighting".to_owned()),
            ]
        );

        // Final close balances the 2 open scopes on Part 2.
        assert_eq!(close(this), S_OK);
        assert_eq!(list.host.as_ref().unwrap().pix_depth(), 0);
        log2.assert_no_failures();
        assert_eq!(
            *log2.ops.lock().unwrap(),
            vec![
                MockListPixOp::BeginEvent("Frame".to_owned()),
                MockListPixOp::BeginEvent("Lighting".to_owned()),
                MockListPixOp::EndEvent,
                MockListPixOp::EndEvent,
                MockListPixOp::Close,
            ]
        );
    }

    #[test]
    fn list_event_cap_keeps_open_events_and_host_pix_depth_in_sync() {
        let (host, log) = mock_host_list();
        let mut list = test_list(host);
        let this: This = std::ptr::from_mut::<List>(&mut *list).cast();

        // Stray EndEvent on an empty list must never reach the host.
        apply_pix_marker_if(this, DecodedMarker::end_event(), true);
        assert!(log.ops.lock().unwrap().is_empty());

        for i in 0..(MAX_LIST_EVENT_DEPTH + 8) {
            apply_pix_marker_if(this, marker(EventKind::BeginEvent, &format!("s-{i}")), true);
        }

        {
            let open = list.open_events.lock().unwrap();
            assert_eq!(open.names.len(), MAX_LIST_EVENT_DEPTH);
            assert_eq!(open.overflow, 8);
        }
        assert_eq!(
            list.host.as_ref().unwrap().pix_depth() as usize,
            MAX_LIST_EVENT_DEPTH
        );
        assert_eq!(log.ops.lock().unwrap().len(), MAX_LIST_EVENT_DEPTH);

        // First 8 EndEvents consume the overflowed BeginEvents with zero host EndEvents.
        for _ in 0..8 {
            apply_pix_marker_if(this, DecodedMarker::end_event(), true);
        }
        {
            let open = list.open_events.lock().unwrap();
            assert_eq!(open.names.len(), MAX_LIST_EVENT_DEPTH);
            assert_eq!(open.overflow, 0);
        }
        assert_eq!(
            list.host.as_ref().unwrap().pix_depth() as usize,
            MAX_LIST_EVENT_DEPTH
        );
        assert_eq!(log.ops.lock().unwrap().len(), MAX_LIST_EVENT_DEPTH);

        // One more EndEvent now closes exactly one real scope.
        apply_pix_marker_if(this, DecodedMarker::end_event(), true);
        assert_eq!(
            list.open_events.lock().unwrap().names.len(),
            MAX_LIST_EVENT_DEPTH - 1
        );
        assert_eq!(
            list.host.as_ref().unwrap().pix_depth() as usize,
            MAX_LIST_EVENT_DEPTH - 1
        );
        assert_eq!(
            log.ops.lock().unwrap().last(),
            Some(&MockListPixOp::EndEvent)
        );

        // Reopen 1 to reach cap, then overflow by 2, then close those 2 overflowed scopes.
        for i in 0..3 {
            apply_pix_marker_if(
                this,
                marker(EventKind::BeginEvent, &format!("reopen-{i}")),
                true,
            );
        }
        {
            let open = list.open_events.lock().unwrap();
            assert_eq!(open.names.len(), MAX_LIST_EVENT_DEPTH);
            assert_eq!(open.overflow, 2);
        }
        assert_eq!(
            list.host.as_ref().unwrap().pix_depth() as usize,
            MAX_LIST_EVENT_DEPTH
        );

        for _ in 0..2 {
            apply_pix_marker_if(this, DecodedMarker::end_event(), true);
        }
        {
            let open = list.open_events.lock().unwrap();
            assert_eq!(open.names.len(), MAX_LIST_EVENT_DEPTH);
            assert_eq!(open.overflow, 0);
        }
        assert_eq!(
            list.host.as_ref().unwrap().pix_depth() as usize,
            MAX_LIST_EVENT_DEPTH
        );

        assert_eq!(close(this), S_OK);
        assert_eq!(list.host.as_ref().unwrap().pix_depth(), 0);
        log.assert_no_failures();
        let recorded = log.ops.lock().unwrap();
        let begins = recorded
            .iter()
            .filter(|op| matches!(op, MockListPixOp::BeginEvent(_)))
            .count();
        let ends = recorded
            .iter()
            .filter(|op| matches!(op, MockListPixOp::EndEvent))
            .count();
        assert_eq!(begins, MAX_LIST_EVENT_DEPTH + 1);
        assert_eq!(begins, ends);
    }
}

#[cfg(test)]
mod list_cut_tests {
    use super::*;
    use crate::host::pix_test_support::{mock_host_list, seed_idle_buffers, upload_bytes};

    #[test]
    fn list_cut_defaults_and_overrides() {
        use crate::host::{INTEL, is_xe_hpg_device};

        // AMD / NVIDIA stay disabled.
        assert_eq!(list_cut_for(None, false, false), 0);
        assert_eq!(list_cut_for(None, false, is_xe_hpg_device(0x10de, 0x2d04)), 0);
        assert_eq!(list_cut_for(None, false, is_xe_hpg_device(0x1002, 0x744c)), 0);
        // Discrete Alchemist (0x56xx) defaults to 512 and honors explicit numeric overrides unclamped.
        assert_eq!(list_cut_for(None, true, is_xe_hpg_device(INTEL, 0x56a0)), 512);
        assert_eq!(list_cut_for(None, true, is_xe_hpg_device(INTEL, 0x56a1)), 512);
        assert_eq!(list_cut_for(Some("128"), true, true), 128);
        assert_eq!(list_cut_for(Some("256"), true, true), 256);
        assert_eq!(list_cut_for(Some("768"), true, true), 768);
        assert_eq!(list_cut_for(Some("0"), true, true), 0);
        // Intel UMA (Meteor Lake 0x7d55, Lunar Lake 0x64a0, B390 0xb080) are NOT Xe-HPG and stay at 192.
        assert_eq!(list_cut_for(None, true, is_xe_hpg_device(INTEL, 0x7d55)), 192);
        assert_eq!(list_cut_for(None, true, is_xe_hpg_device(INTEL, 0x64a0)), 192);
        assert_eq!(list_cut_for(None, true, is_xe_hpg_device(INTEL, 0xb080)), 192);
        // Battlemage (Xe2, 0xe20b) locks in 192 (its 64 KiB command-memory budget).
        assert_eq!(list_cut_for(None, true, is_xe_hpg_device(INTEL, 0xe20b)), 192);
        assert_eq!(list_cut_for(None, true, false), 192);
        // An asked value is cut down to Battlemage's ceiling; 0 still disables.
        assert_eq!(list_cut_for(Some("0"), true, false), 0);
        assert_eq!(list_cut_for(Some("128"), true, false), 128);
        assert_eq!(list_cut_for(Some("256"), true, false), 192);
        assert_eq!(list_cut_for(Some(" 768 "), true, false), 192);
        assert_eq!(list_cut_for(Some("1024"), false, false), 1024);

        // LARP_LIST_CUT_MESH defaults to 16 and clamps 4..=256.
        assert_eq!(list_cut_mesh_for(None), 16);
        assert_eq!(list_cut_mesh_for(Some("0")), 4);
        assert_eq!(list_cut_mesh_for(Some("8")), 8);
        assert_eq!(list_cut_mesh_for(Some("512")), 256);
        assert_eq!(list_cut_mesh_for(Some("bad")), 16);
    }

    #[test]
    fn list_cut_malformed_env_falls_back_to_host_default() {
        for bad in ["", "   ", "bad", "-1"] {
            assert_eq!(list_cut_for(Some(bad), true, false), 192, "Battlemage/UMA for {bad:?}");
            assert_eq!(list_cut_for(Some(bad), true, true), 512, "Alchemist for {bad:?}");
            assert_eq!(list_cut_for(Some(bad), false, false), 0, "non-Intel for {bad:?}");
        }
    }

    #[test]
    fn list_cut_budget_clamped_mesh_units_fits_within_intel_budget() {
        let eff = effective_cut_limit(192, true);
        let replay = replay_overhead_units(true);
        assert_eq!(eff, 168);
        assert_eq!(replay, 8);

        let clamped_256 = budget_clamped_mesh_units(256, 192, true);
        assert_eq!(clamped_256, 159);
        assert!(replay + clamped_256 < eff);
        // Normal mesh/kept charges stay untouched on B580.
        assert_eq!(budget_clamped_mesh_units(16, 192, true), 16);
        assert_eq!(budget_clamped_mesh_units(4, 192, true), 4);
        // Non-Intel and disabled cut leave raw charges unchanged.
        assert_eq!(budget_clamped_mesh_units(256, 192, false), 256);
        assert_eq!(budget_clamped_mesh_units(256, 0, true), 256);
    }

    #[test]
    fn list_cut_failed_fresh_list_retains_debt_and_retries_cut() {
        // Suppose list was at 164 units on B580 (eff=168), next draw of 4 triggered
        // a cut, and fresh-list acquisition failed.
        let retained = cut_units_after_failed_fresh_list(164, 4);
        assert_eq!(retained, 168);
        // Subsequent call must still decide to cut instead of treating the list as empty.
        assert_eq!(
            decide_cut(retained, 4, 192, true),
            CutDecision::Cut { next_units: 12 }
        );
        // Even a 0-unit post-charge (like maybe_cut_before_mesh) retains prior debt.
        let retained_zero = cut_units_after_failed_fresh_list(160, 0);
        assert_eq!(retained_zero, 160);
        assert_eq!(
            decide_cut_before_mesh(retained_zero, 16, 192, true),
            Some(8)
        );
    }

    #[test]
    fn intel_safety_margin_and_non_intel_unchanged() {
        assert_eq!(effective_cut_limit(192, true), 168);
        assert_eq!(effective_cut_limit(128, true), 112);
        assert_eq!(effective_cut_limit(0, true), 0);
        assert_eq!(effective_cut_limit(256, false), 256);
        assert_eq!(effective_cut_limit(192, false), 192);
        assert_eq!(effective_cut_limit(0, false), 0);
        assert_eq!(replay_overhead_units(true), 8);
        assert_eq!(replay_overhead_units(false), 0);
        assert_eq!(decide_cut(100, 16, 0, false), CutDecision::Keep(100));
    }

    #[test]
    fn immediate_state_setters_charge_and_cut_before_cap_on_intel() {
        let mut units = 0u32;
        let mut cuts = 0u32;
        let ops = [
            ImmediateStateOp::Targets,
            ImmediateStateOp::Viewports,
            ImmediateStateOp::Scissors,
            ImmediateStateOp::Topology,
            ImmediateStateOp::StencilRef,
            ImmediateStateOp::BlendFactor,
            ImmediateStateOp::DepthBounds,
            ImmediateStateOp::SyncWait,
            ImmediateStateOp::CopyMemory,
        ];
        for step in 0..300usize {
            let op = ops[step % ops.len()];
            let w = immediate_state_units(op, true);
            assert!(w > 0);
            match decide_cut(units, w, 192, true) {
                CutDecision::Keep(next) => {
                    assert!(next < 168);
                    units = next;
                }
                CutDecision::Cut { next_units } => {
                    assert!(units < 168);
                    assert_eq!(next_units, 8 + w);
                    cuts += 1;
                    units = next_units;
                }
            }
        }
        assert!(cuts >= 2);
        assert_eq!(decide_cut(152, 16, 192, true), CutDecision::Cut { next_units: 24 });
        assert_eq!(decide_cut(151, 16, 192, true), CutDecision::Keep(167));

        for op in ops {
            assert_eq!(immediate_state_units(op, false), 0);
        }
    }

    #[test]
    fn barrier_groups_charges_proportionally_on_intel() {
        assert_eq!(barrier_groups_units(0, 0, true), 0);
        assert_eq!(barrier_groups_units(1, 1, true), 1);
        assert_eq!(barrier_groups_units(20, 1, true), 1);
        assert_eq!(barrier_groups_units(20, 0, true), 0);
        assert_eq!(barrier_groups_units(2, 10, true), 10);
        assert_eq!(barrier_groups_units(4, 100, true), 64);
        assert_eq!(
            decide_cut(160, barrier_groups_units(2, 10, true), 192, true),
            CutDecision::Cut { next_units: 18 }
        );

        assert_eq!(barrier_groups_units(0, 0, false), 0);
        assert_eq!(barrier_groups_units(2, 10, false), 1);
        assert_eq!(barrier_groups_units(4, 100, false), 1);
        assert_eq!(legacy_barrier_units(0, true), 1);
        assert_eq!(legacy_barrier_units(12, true), 12);
        assert_eq!(legacy_barrier_units(100, true), 64);
        assert_eq!(legacy_barrier_units(12, false), 1);
        assert_eq!(begin_query_units(true), 2);
        assert_eq!(begin_query_units(false), 1);
    }

    #[test]
    #[ignore = "requires native Intel D3D12, default list cut and enhanced barriers; run in isolation"]
    fn coalesced_buffer_barriers_cut_on_hardware() {
        use windows::Win32::Graphics::Direct3D12::*;

        let host = crate::host::host().expect("hardware D3D12 host");
        assert!(crate::host::is_intel());
        assert_eq!(list_cut(), 192);
        let mut cmd = host.new_list().unwrap();
        cmd.mark_title();
        let mut list = super::pix_table_tests::test_list(cmd);
        let this: This = std::ptr::from_mut::<List>(&mut *list).cast();
        let buffers: [_; 20] = std::array::from_fn(|_| D3D12_BUFFER_BARRIER {
            SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
            SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
            AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
            AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
            Size: u64::MAX,
            ..Default::default()
        });
        let group = D3D12_BARRIER_GROUP {
            Type: D3D12_BARRIER_TYPE_BUFFER,
            NumBarriers: buffers.len() as u32,
            Anonymous: D3D12_BARRIER_GROUP_0 { pBufferBarriers: buffers.as_ptr() },
        };
        for _ in 0..167 {
            barrier_groups(this, 1, std::ptr::from_ref(&group).cast());
        }
        assert_eq!(list.cut_units, 167);
        assert!(list.earlier.is_empty());
        barrier_groups(this, 1, std::ptr::from_ref(&group).cast());
        assert_eq!(list.cut_units, INTEL_REPLAY_OVERHEAD + 1);
        assert_eq!(list.earlier.len(), 1);
        assert_eq!(close(this), S_OK);
        host.execute(&host_lists_of(this));
        // SAFETY: synchronous submission has completed on this live device.
        unsafe { host.device.GetDeviceRemovedReason() }.unwrap();
    }

    #[test]
    fn intel_barrier_budget_stays_below_the_first_command_page() {
        let limit = list_cut_for(None, true, false);
        for current in 0..effective_cut_limit(limit, true) {
            for commands in 1..=BARRIER_MAX_UNITS {
                let units = barrier_groups_units(1, commands, true);
                let peak = match decide_cut(current, units, limit, true) {
                    CutDecision::Keep(next) => next,
                    CutDecision::Cut { next_units } => next_units.max(current),
                };
                let bytes = u64::from(peak) * ESTIMATED_BYTES_PER_UNIT;
                assert!(bytes < 58_000 && bytes < INTEL_BUDGET_BYTES);
            }
        }
    }

    #[test]
    fn copy_resource_units_charges_bracket_barriers_on_intel() {
        assert_eq!(copy_units(true), 5);
        assert_eq!(copy_units(false), 1);

        assert_eq!(copy_resource_units(0, true), 5);
        assert_eq!(copy_resource_units(1, true), 7);
        assert_eq!(copy_resource_units(2, true), 9);
        assert_eq!(copy_resource_units(u32::MAX, true), 5 + BARRIER_MAX_UNITS * 2);

        assert_eq!(copy_resource_units(0, false), 1);
        assert_eq!(copy_resource_units(1, false), 3);
        assert_eq!(copy_resource_units(2, false), 3);
        assert_eq!(copy_resource_units(u32::MAX, false), 3);

        // Intel copy fill boundary: 162 + 5 = 167 keeps; 163 + 5 = 168 cuts before recording.
        assert_eq!(
            decide_cut(162, copy_units(true), 192, true),
            CutDecision::Keep(167)
        );
        assert_eq!(
            decide_cut(163, copy_units(true), 192, true),
            CutDecision::Cut { next_units: INTEL_REPLAY_OVERHEAD + 5 }
        );
    }

    #[test]
    fn immediate_state_units_charges_viewport_and_copy_memory_on_intel_only() {
        assert_eq!(immediate_state_units(ImmediateStateOp::Topology, true), 1);
        assert_eq!(immediate_state_units(ImmediateStateOp::Scissors, true), 1);
        assert_eq!(immediate_state_units(ImmediateStateOp::BlendFactor, true), 1);
        assert_eq!(immediate_state_units(ImmediateStateOp::StencilRef, true), 1);
        assert_eq!(immediate_state_units(ImmediateStateOp::DepthBounds, true), 1);
        assert_eq!(immediate_state_units(ImmediateStateOp::Targets, true), 2);
        assert_eq!(immediate_state_units(ImmediateStateOp::SyncWait, true), 2);
        assert_eq!(immediate_state_units(ImmediateStateOp::Viewports, true), 5);
        assert_eq!(immediate_state_units(ImmediateStateOp::CopyMemory, true), 5);

        for op in [
            ImmediateStateOp::Topology,
            ImmediateStateOp::Viewports,
            ImmediateStateOp::Scissors,
            ImmediateStateOp::BlendFactor,
            ImmediateStateOp::StencilRef,
            ImmediateStateOp::DepthBounds,
            ImmediateStateOp::Targets,
            ImmediateStateOp::SyncWait,
            ImmediateStateOp::CopyMemory,
        ] {
            assert_eq!(immediate_state_units(op, false), 0);
        }
        assert_eq!(
            decide_cut(162, immediate_state_units(ImmediateStateOp::Viewports, true), 192, true),
            CutDecision::Keep(167)
        );
        assert_eq!(
            decide_cut(163, immediate_state_units(ImmediateStateOp::Viewports, true), 192, true),
            CutDecision::Cut { next_units: INTEL_REPLAY_OVERHEAD + 5 }
        );
    }

    #[test]
    fn depth_copy_brackets_gate_requires_intel_and_enhanced_barriers() {
        assert!(!depth_copy_brackets_enabled_for(false, false));
        assert!(!depth_copy_brackets_enabled_for(false, true));
        assert!(!depth_copy_brackets_enabled_for(true, false));
        assert!(depth_copy_brackets_enabled_for(true, true));
    }

    #[test]
    fn cut_histogram_buckets_cover_safety_margin_and_cap() {
        assert_eq!(histogram_bucket(0), 0);
        assert_eq!(histogram_bucket(1), 1);
        assert_eq!(histogram_bucket(32), 1);
        assert_eq!(histogram_bucket(33), 2);
        assert_eq!(histogram_bucket(64), 2);
        assert_eq!(histogram_bucket(65), 3);
        assert_eq!(histogram_bucket(96), 3);
        assert_eq!(histogram_bucket(97), 4);
        assert_eq!(histogram_bucket(128), 4);
        assert_eq!(histogram_bucket(129), 5);
        assert_eq!(histogram_bucket(168), 5);
        assert_eq!(histogram_bucket(169), 6);
        assert_eq!(histogram_bucket(192), 6);
        assert_eq!(histogram_bucket(193), 7);
    }

    #[test]
    fn mesh_pre_cut_and_kept_budget_never_exceed_intel_eff_168() {
        // Boundary checks for eff = 168 (limit = 192, is_intel = true, mesh_units = 16).
        assert_eq!(decide_cut_before_mesh(151, 16, 192, true), None);
        assert_eq!(decide_cut_before_mesh(152, 16, 192, true), Some(8));
        assert_eq!(decide_cut_before_mesh(160, 16, 192, true), Some(8));
        // Non-Intel disabled (limit = 0): never cuts before mesh.
        assert_eq!(decide_cut_before_mesh(160, 16, 0, false), None);

        // Simulate a long mixed stream of kept (+4) and unkept (+16) mesh draws on Intel.
        let mut units = 0u32;
        let mut cuts = 0u32;
        for step in 0..200usize {
            let kept = step % 5 != 0;
            if let Some(after_replay) = decide_cut_before_mesh(units, 16, 192, true) {
                assert!(units < 168);
                cuts += 1;
                units = after_replay;
            }
            let charge = if kept { 4 } else { 16 };
            units = units.saturating_add(charge);
            assert!(units < 168, "step {step} exceeded eff=168: {units}");
        }
        assert!(cuts >= 5);
    }

    #[test]
    fn title_list_whole_layout_fallback_vs_ranged_entry() {
        use crate::barriers::{
            ACCESS_COPY_DEST, ACCESS_COPY_SOURCE, LAYOUT_DEPTH_STENCIL_READ,
            LAYOUT_DIRECT_GENERIC_READ, LAYOUT_SHADER_RESOURCE, WHOLE,
        };
        const LAYOUT_DEPTH_STENCIL_WRITE: u32 = 4;

        // No entry in list -> COPY_SOURCE falls back to submitted layouts iff single WHOLE read entry.
        assert_eq!(
            resolve_copy_resource_bracket(
                [None, None],
                || vec![(WHOLE, LAYOUT_SHADER_RESOURCE)],
                ACCESS_COPY_SOURCE,
                true,
            ),
            Some(LAYOUT_SHADER_RESOURCE)
        );
        assert_eq!(
            resolve_copy_resource_bracket(
                [None],
                || vec![
                    ([0, 0, 0, 0, 0, 0], LAYOUT_SHADER_RESOURCE),
                    ([1, 0, 0, 0, 0, 0], LAYOUT_DEPTH_STENCIL_READ),
                ],
                ACCESS_COPY_SOURCE,
                true,
            ),
            None
        );
        assert_eq!(
            resolve_copy_resource_bracket(
                [None],
                || vec![([0, 0, 0, 0, 0, 0], LAYOUT_SHADER_RESOURCE)],
                ACCESS_COPY_SOURCE,
                true,
            ),
            None
        );

        // Earlier whole entry followed by no entry keeps earlier whole layout without falling back.
        assert_eq!(
            resolve_copy_resource_bracket(
                [Some(Some(LAYOUT_DEPTH_STENCIL_WRITE)), None],
                || vec![(WHOLE, LAYOUT_DIRECT_GENERIC_READ)],
                ACCESS_COPY_SOURCE,
                true,
            ),
            Some(LAYOUT_DEPTH_STENCIL_WRITE)
        );
        assert_eq!(
            resolve_copy_resource_bracket(
                [Some(Some(LAYOUT_DEPTH_STENCIL_WRITE)), None],
                || vec![(WHOLE, LAYOUT_DIRECT_GENERIC_READ)],
                ACCESS_COPY_DEST,
                true,
            ),
            Some(LAYOUT_DEPTH_STENCIL_WRITE)
        );

        // Ranged entry blocks fallback to submitted WHOLE layout.
        assert_eq!(
            resolve_copy_resource_bracket(
                [Some(None)],
                || vec![(WHOLE, LAYOUT_SHADER_RESOURCE)],
                ACCESS_COPY_SOURCE,
                true,
            ),
            None
        );
        assert_eq!(
            resolve_copy_resource_bracket(
                [Some(Some(LAYOUT_DEPTH_STENCIL_WRITE)), Some(None)],
                || vec![(WHOLE, LAYOUT_SHADER_RESOURCE)],
                ACCESS_COPY_SOURCE,
                true,
            ),
            None
        );
        assert_eq!(
            resolve_copy_resource_bracket(
                [Some(None), None],
                || vec![(WHOLE, LAYOUT_SHADER_RESOURCE)],
                ACCESS_COPY_SOURCE,
                true,
            ),
            None
        );

        // Ranged entry followed by whole entry resolves to the whole entry.
        assert_eq!(
            resolve_copy_resource_bracket(
                [Some(None), Some(Some(LAYOUT_SHADER_RESOURCE))],
                || vec![(WHOLE, LAYOUT_DEPTH_STENCIL_READ)],
                ACCESS_COPY_SOURCE,
                true,
            ),
            Some(LAYOUT_SHADER_RESOURCE)
        );
    }

    #[test]
    fn copy_resource_dst_never_brackets_from_submitted_layouts() {
        use crate::barriers::{ACCESS_COPY_DEST, LAYOUT_SHADER_RESOURCE, LAYOUT_UNDEFINED, WHOLE};
        const LAYOUT_DEPTH_STENCIL_WRITE: u32 = 4;

        for depth_brackets in [true, false] {
            for submitted in [
                LAYOUT_UNDEFINED,
                LAYOUT_SHADER_RESOURCE,
                LAYOUT_DEPTH_STENCIL_WRITE,
            ] {
                assert_eq!(
                    resolve_copy_resource_bracket(
                        [None],
                        || vec![(WHOLE, submitted)],
                        ACCESS_COPY_DEST,
                        depth_brackets,
                    ),
                    None
                );
                assert_eq!(
                    resolve_copy_resource_bracket(
                        [None, None],
                        || vec![(WHOLE, submitted)],
                        ACCESS_COPY_DEST,
                        depth_brackets,
                    ),
                    None
                );
            }
        }
    }

    #[test]
    fn copy_resource_dst_brackets_in_list_except_undefined() {
        use crate::barriers::{
            ACCESS_COPY_DEST, LAYOUT_COMMON, LAYOUT_COPY_DEST, LAYOUT_UNDEFINED, WHOLE,
        };
        const LAYOUT_DEPTH_STENCIL_WRITE: u32 = 4;

        assert_eq!(
            resolve_copy_resource_bracket(
                [Some(Some(LAYOUT_DEPTH_STENCIL_WRITE))],
                || vec![(WHOLE, LAYOUT_COMMON)],
                ACCESS_COPY_DEST,
                true,
            ),
            Some(LAYOUT_DEPTH_STENCIL_WRITE)
        );
        assert_eq!(
            resolve_copy_resource_bracket(
                [Some(Some(LAYOUT_DEPTH_STENCIL_WRITE))],
                || vec![(WHOLE, LAYOUT_COMMON)],
                ACCESS_COPY_DEST,
                false,
            ),
            None
        );

        // Explicit in-list LAYOUT_UNDEFINED must never bracket on Intel or off-Intel.
        for depth_brackets in [true, false] {
            assert_eq!(
                resolve_copy_resource_bracket(
                    [Some(Some(LAYOUT_UNDEFINED))],
                    || vec![(WHOLE, LAYOUT_COMMON)],
                    ACCESS_COPY_DEST,
                    depth_brackets,
                ),
                None
            );
        }

        // Layouts that already hold ACCESS_COPY_DEST are skipped on Intel too.
        for held in [LAYOUT_COPY_DEST, LAYOUT_COMMON] {
            assert_eq!(
                resolve_copy_resource_bracket(
                    [Some(Some(held))],
                    || vec![(WHOLE, LAYOUT_DEPTH_STENCIL_WRITE)],
                    ACCESS_COPY_DEST,
                    true,
                ),
                None
            );
        }
    }

    #[test]
    fn copy_resource_src_submitted_fallback_requires_read_layout() {
        use crate::barriers::{
            ACCESS_COPY_SOURCE, LAYOUT_COMMON, LAYOUT_COPY_DEST, LAYOUT_DEPTH_STENCIL_READ,
            LAYOUT_DIRECT_SHADER_RESOURCE, LAYOUT_SHADER_RESOURCE, LAYOUT_UNDEFINED,
            LAYOUT_UNORDERED_ACCESS, WHOLE,
        };
        const LAYOUT_RENDER_TARGET: u32 = 2;
        const LAYOUT_DEPTH_STENCIL_WRITE: u32 = 4;

        // `in_list = None`: rejects UNDEFINED and all non-read layouts on Intel and off-Intel.
        for depth_brackets in [true, false] {
            for non_read in [
                LAYOUT_UNDEFINED,
                LAYOUT_DEPTH_STENCIL_WRITE,
                LAYOUT_RENDER_TARGET,
                LAYOUT_UNORDERED_ACCESS,
                LAYOUT_COPY_DEST,
            ] {
                assert_eq!(
                    resolve_copy_resource_bracket(
                        [None],
                        || vec![(WHOLE, non_read)],
                        ACCESS_COPY_SOURCE,
                        depth_brackets,
                    ),
                    None
                );
            }
            // `in_list = None`: preserves read layouts on both Intel and non-Intel.
            for read_layout in [
                LAYOUT_SHADER_RESOURCE,
                LAYOUT_DIRECT_SHADER_RESOURCE,
                LAYOUT_DEPTH_STENCIL_READ,
            ] {
                assert_eq!(
                    resolve_copy_resource_bracket(
                        [None],
                        || vec![(WHOLE, read_layout)],
                        ACCESS_COPY_SOURCE,
                        depth_brackets,
                    ),
                    Some(read_layout)
                );
            }
            // Explicit in-list LAYOUT_UNDEFINED must never bracket.
            assert_eq!(
                resolve_copy_resource_bracket(
                    [Some(Some(LAYOUT_UNDEFINED))],
                    || vec![(WHOLE, LAYOUT_COMMON)],
                    ACCESS_COPY_SOURCE,
                    depth_brackets,
                ),
                None
            );
        }

        // Explicit in-list write layout brackets on Intel only (off-Intel unchanged).
        assert_eq!(
            resolve_copy_resource_bracket(
                [Some(Some(LAYOUT_DEPTH_STENCIL_WRITE))],
                || vec![(WHOLE, LAYOUT_COMMON)],
                ACCESS_COPY_SOURCE,
                true,
            ),
            Some(LAYOUT_DEPTH_STENCIL_WRITE)
        );
        assert_eq!(
            resolve_copy_resource_bracket(
                [Some(Some(LAYOUT_DEPTH_STENCIL_WRITE))],
                || vec![(WHOLE, LAYOUT_COMMON)],
                ACCESS_COPY_SOURCE,
                false,
            ),
            None
        );
    }

    #[test]
    fn setter_dedup_gate_is_intel_only() {
        assert!(setter_dedup_enabled_for(true));
        assert!(!setter_dedup_enabled_for(false));
        for op in [
            ImmediateStateOp::Topology,
            ImmediateStateOp::Viewports,
            ImmediateStateOp::Scissors,
            ImmediateStateOp::BlendFactor,
            ImmediateStateOp::StencilRef,
            ImmediateStateOp::DepthBounds,
            ImmediateStateOp::Targets,
        ] {
            assert_eq!(immediate_state_units(op, false), 0);
            assert!(immediate_state_units(op, true) > 0);
            assert!(dedup_slot(op).is_some());
        }
        assert_eq!(dedup_slot(ImmediateStateOp::SyncWait), None);
        assert_eq!(dedup_slot(ImmediateStateOp::CopyMemory), None);
    }

    #[test]
    fn immediate_state_dedup_skips_identical_and_charges_changes() {
        use std::sync::atomic::Ordering::Relaxed;
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;
        use crate::draw::{HostImmediateState, HostTargetView};

        let mut host = HostImmediateState::default();
        let mut units = 0u32;
        let before: [u64; DEDUP_KINDS] = std::array::from_fn(|i| DEDUP_SKIPPED[i].load(Relaxed));

        let vp = [D3D12_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: 1920.0,
            Height: 1080.0,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }];
        let sc = [RECT { left: 0, top: 0, right: 1920, bottom: 1080 }];
        let blend = [1.0_f32, 0.5, 0.25, 1.0];
        let rtv_a = HostTargetView {
            title_resource: 0x1000,
            host_resource: 0x2000,
            desc: Some([28, 4, 0, 0, 0, 0]),
        };
        let dsv_a = HostTargetView {
            title_resource: 0x3000,
            host_resource: 0x4000,
            desc: Some([45, 3, 0, 0, 0, 0]),
        };

        // Initial emissions: none match, each charges immediate_state_units.
        assert!(!host.matches_topology(4));
        units += immediate_state_units(ImmediateStateOp::Topology, true);
        host.record_topology(4);

        assert!(!host.matches_viewports(&vp));
        units += immediate_state_units(ImmediateStateOp::Viewports, true);
        host.record_viewports(&vp);

        assert!(!host.matches_scissors(&sc));
        units += immediate_state_units(ImmediateStateOp::Scissors, true);
        host.record_scissors(&sc);

        assert!(!host.matches_blend(Some(&blend)));
        units += immediate_state_units(ImmediateStateOp::BlendFactor, true);
        host.record_blend(Some(&blend));

        assert!(!host.matches_stencil(0x12));
        units += immediate_state_units(ImmediateStateOp::StencilRef, true);
        host.record_stencil(0x12);

        assert!(!host.matches_depth_bounds(0.0, 1.0));
        units += immediate_state_units(ImmediateStateOp::DepthBounds, true);
        host.record_depth_bounds(0.0, 1.0);

        assert!(!host.matches_targets(&[rtv_a], Some(dsv_a)));
        units += immediate_state_units(ImmediateStateOp::Targets, true);
        host.record_targets(&[rtv_a], Some(dsv_a));
        assert_eq!(units, 12);

        // Repeated identical calls: all 7 skip charging cut_units and record telemetry.
        if host.matches_topology(4) {
            record_dedup_skip(ImmediateStateOp::Topology);
        } else {
            units += immediate_state_units(ImmediateStateOp::Topology, true);
        }
        if host.matches_viewports(&vp) {
            record_dedup_skip(ImmediateStateOp::Viewports);
        } else {
            units += immediate_state_units(ImmediateStateOp::Viewports, true);
        }
        if host.matches_scissors(&sc) {
            record_dedup_skip(ImmediateStateOp::Scissors);
        } else {
            units += immediate_state_units(ImmediateStateOp::Scissors, true);
        }
        if host.matches_blend(Some(&blend)) {
            record_dedup_skip(ImmediateStateOp::BlendFactor);
        } else {
            units += immediate_state_units(ImmediateStateOp::BlendFactor, true);
        }
        if host.matches_stencil(0x12) {
            record_dedup_skip(ImmediateStateOp::StencilRef);
        } else {
            units += immediate_state_units(ImmediateStateOp::StencilRef, true);
        }
        if host.matches_depth_bounds(0.0, 1.0) {
            record_dedup_skip(ImmediateStateOp::DepthBounds);
        } else {
            units += immediate_state_units(ImmediateStateOp::DepthBounds, true);
        }
        if host.matches_targets(&[rtv_a], Some(dsv_a)) {
            record_dedup_skip(ImmediateStateOp::Targets);
        } else {
            units += immediate_state_units(ImmediateStateOp::Targets, true);
        }
        assert_eq!(units, 12);

        let after: [u64; DEDUP_KINDS] = std::array::from_fn(|i| DEDUP_SKIPPED[i].load(Relaxed));
        for i in 0..DEDUP_KINDS {
            assert!(after[i] > before[i], "expected dedup slot {i} to increment");
        }

        // Target safety: changed view desc (e.g. mip/flags) or host_resource must NOT match even with same title handle/resource.
        let rtv_changed_desc = HostTargetView { desc: Some([28, 4, 1, 0, 0, 0]), ..rtv_a };
        let rtv_changed_host = HostTargetView { host_resource: 0x2001, ..rtv_a };
        let dsv_changed_flags = HostTargetView { desc: Some([45, 3, 1, 0, 0, 0]), ..dsv_a };
        assert!(!host.matches_targets(&[rtv_changed_desc], Some(dsv_a)));
        assert!(!host.matches_targets(&[rtv_changed_host], Some(dsv_a)));
        assert!(!host.matches_targets(&[rtv_a], Some(dsv_changed_flags)));

        // Typed null RTVs match when descriptor words match, reject when desc changes.
        let null_rtv = HostTargetView {
            title_resource: 0,
            host_resource: 0,
            desc: Some([28, 4, 0, 0, 0, 0]),
        };
        let null_rtv_other = HostTargetView {
            desc: Some([87, 4, 0, 0, 0, 0]),
            ..null_rtv
        };
        host.record_targets(&[null_rtv], None);
        assert!(host.matches_targets(&[null_rtv], None));
        assert!(!host.matches_targets(&[null_rtv_other], None));
    }

    #[test]
    fn immediate_state_dedup_float_bit_exact_neg_zero_and_nan() {
        use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;
        use crate::draw::HostImmediateState;

        let mut host = HostImmediateState::default();
        let vp_pos_zero = [D3D12_VIEWPORT {
            TopLeftX: 0.0_f32,
            TopLeftY: 0.0_f32,
            Width: 1280.0,
            Height: 720.0,
            MinDepth: 0.0_f32,
            MaxDepth: 1.0,
        }];
        let vp_neg_zero_x = [D3D12_VIEWPORT {
            TopLeftX: -0.0_f32,
            ..vp_pos_zero[0]
        }];
        let vp_neg_zero_depth = [D3D12_VIEWPORT {
            MinDepth: -0.0_f32,
            ..vp_pos_zero[0]
        }];
        host.record_viewports(&vp_pos_zero);
        assert!(host.matches_viewports(&vp_pos_zero));
        assert!(!host.matches_viewports(&vp_neg_zero_x));
        assert!(!host.matches_viewports(&vp_neg_zero_depth));

        let nan_a = f32::from_bits(0x7fc0_0001);
        let nan_b = f32::from_bits(0x7fc0_0002);
        let vp_nan_a = [D3D12_VIEWPORT { TopLeftX: nan_a, ..vp_pos_zero[0] }];
        let vp_nan_b = [D3D12_VIEWPORT { TopLeftX: nan_b, ..vp_pos_zero[0] }];
        host.record_viewports(&vp_nan_a);
        assert!(host.matches_viewports(&vp_nan_a));
        assert!(!host.matches_viewports(&vp_nan_b));

        host.record_blend(Some(&[0.0_f32, 0.0, 0.0, 0.0]));
        assert!(host.matches_blend(Some(&[0.0_f32, 0.0, 0.0, 0.0])));
        assert!(!host.matches_blend(Some(&[-0.0_f32, 0.0, 0.0, 0.0])));
        assert!(!host.matches_blend(None));
        host.record_blend(None);
        assert!(host.matches_blend(None));
        assert!(!host.matches_blend(Some(&[1.0_f32, 1.0, 1.0, 1.0])));

        host.record_depth_bounds(0.0_f32, 1.0);
        assert!(host.matches_depth_bounds(0.0_f32, 1.0));
        assert!(!host.matches_depth_bounds(-0.0_f32, 1.0));
    }

    #[test]
    fn immediate_state_dedup_reemits_after_reset_cut_or_foreign() {
        use windows::Win32::Foundation::RECT;
        use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;
        use crate::draw::{HostImmediateState, HostTargetView};

        let mut host = HostImmediateState::default();
        let vp = [D3D12_VIEWPORT {
            TopLeftX: 0.0,
            TopLeftY: 0.0,
            Width: 640.0,
            Height: 360.0,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        }];
        let sc = [RECT { left: 0, top: 0, right: 640, bottom: 360 }];
        let blend = [0.25_f32; 4];
        let rtv = HostTargetView {
            title_resource: 0x10,
            host_resource: 0x20,
            desc: None,
        };

        let record_all = |h: &mut HostImmediateState| {
            h.record_topology(4);
            h.record_viewports(&vp);
            h.record_scissors(&sc);
            h.record_blend(Some(&blend));
            h.record_stencil(9);
            h.record_depth_bounds(0.1, 0.9);
            h.record_targets(&[rtv], None);
        };
        let assert_all = |h: &HostImmediateState, expected: bool| {
            assert_eq!(h.matches_topology(4), expected);
            assert_eq!(h.matches_viewports(&vp), expected);
            assert_eq!(h.matches_scissors(&sc), expected);
            assert_eq!(h.matches_blend(Some(&blend)), expected);
            assert_eq!(h.matches_stencil(9), expected);
            assert_eq!(h.matches_depth_bounds(0.1, 0.9), expected);
            assert_eq!(h.matches_targets(&[rtv], None), expected);
        };

        record_all(&mut host);
        assert_all(&host, true);

        // List cut / after_foreign / pass_state_left invalidates all 7 live host states.
        host.invalidate();
        assert_all(&host, false);

        // Next identical setter re-emits and re-populates host state.
        record_all(&mut host);
        assert_all(&host, true);

        // List reset / State::clear clears and drops capacities safely.
        host.clear_reuse();
        assert_all(&host, false);

        // mesh_rest::Mode::Draw clobbers topology only.
        record_all(&mut host);
        host.invalidate_topology();
        assert!(!host.matches_topology(4));
        assert!(host.matches_viewports(&vp));
        assert!(host.matches_scissors(&sc));
        assert!(host.matches_blend(Some(&blend)));
        assert!(host.matches_stencil(9));
        assert!(host.matches_depth_bounds(0.1, 0.9));
        assert!(host.matches_targets(&[rtv], None));
    }

    #[test]
    fn immediate_state_dedup_cut_before_record_near_eff_168() {
        use crate::draw::{HostImmediateState, HostTargetView};

        let mut host = HostImmediateState::default();
        let rtv_a = HostTargetView {
            title_resource: 0x100,
            host_resource: 0x200,
            desc: Some([28, 4, 0, 0, 0, 0]),
        };
        let dsv_a = HostTargetView {
            title_resource: 0x300,
            host_resource: 0x400,
            desc: Some([45, 3, 0, 0, 0, 0]),
        };
        host.record_stencil(7);
        host.record_targets(&[rtv_a], Some(dsv_a));

        let mut cut_units = 167u32;
        // Identical setters near eff = 168 do NOT trigger a cut or charge units.
        assert!(host.matches_stencil(7));
        assert!(host.matches_targets(&[rtv_a], Some(dsv_a)));
        assert_eq!(cut_units, 167);

        // Changing stencil at 167 triggers cut-before-record: cut -> replay prior -> emit new.
        assert!(!host.matches_stencil(8));
        let w = immediate_state_units(ImmediateStateOp::StencilRef, true);
        assert_eq!(w, 1);
        match decide_cut(cut_units, w, 192, true) {
            CutDecision::Cut { next_units } => {
                assert_eq!(next_units, 9);
                host.invalidate();
                // Replay prior state onto the fresh host list.
                host.record_stencil(7);
                host.record_targets(&[rtv_a], Some(dsv_a));
                // Emit new state on top of the fresh host list.
                host.record_stencil(8);
                cut_units = next_units;
            }
            CutDecision::Keep(_) => panic!("expected cut at 167 + 1 >= eff 168"),
        }
        assert_eq!(cut_units, 9);
        assert!(host.matches_stencil(8));
        assert!(!host.matches_stencil(7));
        assert!(host.matches_targets(&[rtv_a], Some(dsv_a)));

        // Targets change (weight 2) at 166 cuts to replay overhead (8) + 2 = 10.
        assert_eq!(
            decide_cut(166, immediate_state_units(ImmediateStateOp::Targets, true), 192, true),
            CutDecision::Cut { next_units: 10 }
        );
    }

    #[test]
    fn failed_fresh_list_preserves_saturated_cut_units() {
        let eff = effective_cut_limit(192, true);
        // Keeping the saturated host list open must retain accumulated units so
        // the next recording boundary retries cutting instead of zeroing.
        let next = cut_units_after_failed_fresh_list(eff - 2, 4);
        assert_eq!(next, eff + 2);
        assert!(matches!(decide_cut(next, 1, 192, true), CutDecision::Cut { .. }));

        // Pre-mesh zero-unit cut retry also keeps the saturated count intact.
        let pre_mesh = cut_units_after_failed_fresh_list(eff, 0);
        assert_eq!(pre_mesh, eff);
        assert!(matches!(decide_cut(pre_mesh, 1, 192, true), CutDecision::Cut { .. }));

        // Large single-op and overflow boundaries saturate without wrapping to 0.
        assert_eq!(cut_units_after_failed_fresh_list(eff, eff), eff * 2);
        assert_eq!(cut_units_after_failed_fresh_list(u32::MAX - 2, 10), u32::MAX);
    }

    #[test]
    fn title_work_flags_and_cut_parts_guard_folding() {
        use std::sync::atomic::Ordering::Relaxed;

        let make_title_list = |earlier_count: usize| -> Box<List> {
            let mut earlier = Vec::with_capacity(earlier_count);
            for _ in 0..earlier_count {
                let (mut h, _log) = mock_host_list();
                h.mark_title();
                earlier.push(Part { waits: Vec::new(), host: h });
            }
            let (mut host, _log) = mock_host_list();
            host.mark_title();
            Box::new(List {
                object: Object::new(&NEWER_LIST_FUNCTIONS),
                kind: 0,
                put: [0; 5],
                reserved: [0; 64],
                graphics_root_headers: [0; 128],
                compute_root_headers: [0; 128],
                pipeline_shadow: [0; 8],
                newer: [0; 256],
                uploads: Default::default(),
                host: Some(host),
                state: Default::default(),
                earlier,
                gate: Vec::new(),
                taken: std::sync::atomic::AtomicBool::new(false),
                worked: std::sync::atomic::AtomicBool::new(false),
                syncs: std::sync::atomic::AtomicU32::new(0),
                open_events: std::sync::Mutex::new(OpenEvents::default()),
                cut_units: 0,
                work: std::sync::atomic::AtomicU8::new(0),
                closed: std::sync::atomic::AtomicBool::new(false),
            })
        };

        // Pure state-only recording leaves work == 0 and folds after close().
        let mut list = make_title_list(0);
        let this = std::ptr::from_mut(list.as_mut()).cast::<std::ffi::c_void>() as This;
        let values = [1u32, 2];
        set_pipeline(this, std::ptr::null());
        state::graphics_constants(this, 0, 2, values.as_ptr(), 0);
        state::compute_view(this, 1, 0);
        state::quad_mask(this, 0xffff);
        sync_cache(this, 0, 0, 0, 0);
        assert_eq!(list.work.load(Relaxed), 0);
        assert!(!list.host.as_ref().unwrap().foldable(), "not foldable before close()");
        assert_eq!(close(this), S_OK);
        assert!(list.host.as_ref().unwrap().foldable(), "state-only list must fold after close()");

        // Every work category sets its bit and prevents folding after close().
        let cases: [(&str, u8, fn(This)); 6] = [
            ("barrier", W_BARRIER, |t| { barrier(t, 0, std::ptr::null()); }),
            ("barrier_groups", W_BARRIER, |t| { barrier_groups(t, 0, std::ptr::null()); }),
            ("copy_memory", W_COPY, |t| { copy_memory(t, 0, 0, 0, 0); }),
            ("begin_query", W_QUERY, |t| { begin_query(t, std::ptr::null(), 0, 0); }),
            ("write32", W_WRITE, |t| { write32(t, 0, 0, 0, 0); }),
            ("dispatch", W_DRAW, |t| { state::dispatch(t, 1, 1, 1); }),
        ];
        for (name, bit, record) in cases {
            let mut l = make_title_list(0);
            let t = std::ptr::from_mut(l.as_mut()).cast::<std::ffi::c_void>() as This;
            record(t);
            assert_eq!(l.work.load(Relaxed) & bit, bit, "{name} must set work bit {bit:#x}");
            assert_eq!(close(t), S_OK);
            assert!(!l.host.as_ref().unwrap().foldable(), "{name} must not fold");
        }

        // External layer recordings (`with_state` and `with_recording`) set W_OTHER and never fold.
        let mut l_state = make_title_list(0);
        let t_state = std::ptr::from_mut(l_state.as_mut()).cast::<std::ffi::c_void>() as This;
        with_state(t_state, |_, _| {});
        assert_eq!(l_state.work.load(Relaxed), W_OTHER);
        assert_eq!(close(t_state), S_OK);
        assert!(!l_state.host.as_ref().unwrap().foldable());

        let mut l_rec = make_title_list(0);
        let t_rec = std::ptr::from_mut(l_rec.as_mut()).cast::<std::ffi::c_void>() as This;
        assert!(with_recording(t_rec, |_, _| true).is_some());
        assert_eq!(l_rec.work.load(Relaxed), W_OTHER);
        assert_eq!(close(t_rec), S_OK);
        assert!(!l_rec.host.as_ref().unwrap().foldable());

        // CRITICAL B580 check: a title list with cut parts (`!earlier.is_empty()`)
        // must NEVER fold away on close(), even if trailing work bits are 0.
        let mut l_cut = make_title_list(1);
        let t_cut = std::ptr::from_mut(l_cut.as_mut()).cast::<std::ffi::c_void>() as This;
        assert_eq!(close(t_cut), S_OK);
        assert!(!l_cut.earlier[0].host.foldable(), "earlier cut part must never fold");
        assert!(!l_cut.host.as_ref().unwrap().foldable(), "trailing part of cut list must never fold");
    }

    fn detached_mock(host: crate::host::HostList) -> Detached {
        Detached { host, _uploads: Vec::new(), _state: None }
    }

    #[test]
    fn idle_byte_accounting_measures_post_recycle_retained_bytes_and_enforces_idle_cap() {
        // After `#217`, landed recycle returns `card_constants` and
        // `indirect_args` to `BindSpares`, leaving only the two 256-byte
        // budgets on the idle list.
        const FIXED: u64 = 2 * 256;
        for reuse in [false, true] {
            let pool = IdlePool::default();
            let (mut host, _) = mock_host_list();
            seed_idle_buffers(&mut host, 4 << 20, true);
            assert!(host.scratch_kept() > 0);
            assert_eq!(upload_bytes(&host), 1 << 20);
            let mut evicted = crate::host::RecycledBindBuffers::default();
            recycle_into_pool(&pool, vec![detached_mock(host)], &[0], false, reuse, &mut evicted);
            assert!(evicted.is_empty());
            assert_eq!(idle_stats(&pool), (1, FIXED));
            host = take_idle(&pool).unwrap();
            assert_eq!(idle_stats(&pool), (0, 0));
            assert_eq!((host.scratch_kept(), upload_bytes(&host), host.indirect_capacity()), (0, 0, 0));

            // Oversized (> 64 MiB) indirect scratch is rejected into `evicted`
            // off-lock instead of being pinned to the idle list.
            let (mut big, _) = mock_host_list();
            seed_idle_buffers(&mut big, 128 << 20, false);
            recycle_into_pool(&pool, vec![detached_mock(big)], &[0], false, reuse, &mut evicted);
            assert_eq!(evicted.len(), 1);
            assert_eq!(idle_stats(&pool), (1, 0));
            drop(evicted);
            let _ = take_idle(&pool).unwrap();

            // `Idle::admit` still enforces the 256 MiB cap on retained bytes.
            let mut idle = pool.lock().unwrap();
            let (mut a, _) = mock_host_list();
            let (mut b, _) = mock_host_list();
            seed_idle_buffers(&mut a, 256 << 20, false);
            seed_idle_buffers(&mut b, 64 << 10, false);
            Idle::released(a).admit(&mut idle, false);
            Idle::released(b).admit(&mut idle, false);
            assert_eq!((idle.0.len(), idle.1), (1, 256 << 20));
        }
    }

    #[test]
    fn indirect_args_recycle_returns_buffer_to_bind_spares_and_reuses_without_pinning_idle_list() {
        const HEAVY: u64 = 4 << 20;
        let pool = IdlePool::default();
        let (mut host, _) = mock_host_list();
        seed_idle_buffers(&mut host, HEAVY, false);
        assert_eq!(host.indirect_slot(HEAVY / 2).unwrap().1, 0);
        assert_eq!(host.indirect_slot(HEAVY / 2).unwrap().1, HEAVY / 2);

        let mut evicted = crate::host::RecycledBindBuffers::default();
        recycle_into_pool(&pool, vec![detached_mock(host)], &[0], true, true, &mut evicted);
        assert!(evicted.is_empty());
        assert_eq!(idle_stats(&pool), (1, 0));
        let host = take_idle(&pool).unwrap();
        assert_eq!(host.indirect_capacity(), 0);

        // Next recording reuses the pooled 4 MiB buffer from the list's
        // `BindSpares` without touching D3D12 device allocation.
        assert_eq!(host.indirect_slot(64 << 10).unwrap().1, 0);
        assert_eq!(host.indirect_capacity(), HEAVY);
        drop(evicted);
    }

    #[test]
    fn with_state_raw_drops_returned_value_after_releasing_list_state_lock() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        struct StateLockDropProbe<'a> {
            state: &'a std::sync::Mutex<crate::draw::State>,
            drops: &'a AtomicUsize,
            saw_lock_free: &'a AtomicBool,
        }

        impl Drop for StateLockDropProbe<'_> {
            fn drop(&mut self) {
                self.drops.fetch_add(1, Ordering::SeqCst);
                if self.state.try_lock().is_ok() {
                    self.saw_lock_free.store(true, Ordering::SeqCst);
                }
            }
        }

        let (host, _) = mock_host_list();
        let list = Box::new(List {
            object: Object::new(&NEWER_LIST_FUNCTIONS),
            kind: 0,
            put: [0; 5],
            reserved: [0; 64],
            graphics_root_headers: [0; 128],
            compute_root_headers: [0; 128],
            pipeline_shadow: [0; 8],
            newer: [0; 256],
            uploads: Default::default(),
            host: Some(host),
            state: Default::default(),
            earlier: Vec::new(),
            gate: Vec::new(),
            taken: std::sync::atomic::AtomicBool::new(false),
            worked: std::sync::atomic::AtomicBool::new(false),
            syncs: std::sync::atomic::AtomicU32::new(0),
            open_events: std::sync::Mutex::new(OpenEvents::default()),
            cut_units: 0,
            work: std::sync::atomic::AtomicU8::new(0),
            closed: std::sync::atomic::AtomicBool::new(false),
        });
        let this: This = std::ptr::from_ref::<List>(&*list).cast_mut().cast();

        let inner_drops = AtomicUsize::new(0);
        let inner_saw_free = AtomicBool::new(false);
        let returned_drops = AtomicUsize::new(0);
        let returned_saw_free = AtomicBool::new(false);

        let deferred = with_state_raw(this, false, |_host, _state| {
            assert!(list.state.try_lock().is_err());
            drop(StateLockDropProbe {
                state: &list.state,
                drops: &inner_drops,
                saw_lock_free: &inner_saw_free,
            });
            assert_eq!(inner_drops.load(Ordering::SeqCst), 1);
            assert!(!inner_saw_free.load(Ordering::SeqCst));
            StateLockDropProbe {
                state: &list.state,
                drops: &returned_drops,
                saw_lock_free: &returned_saw_free,
            }
        });
        assert!(deferred.is_some());
        assert_eq!(returned_drops.load(Ordering::SeqCst), 0);
        drop(deferred);
        assert_eq!(returned_drops.load(Ordering::SeqCst), 1);
        assert!(returned_saw_free.load(Ordering::SeqCst));
    }

    #[test]
    fn unsubmitted_recordings_return_without_dropping_the_list() {
        use windows::core::Interface;
        for reuse in [false, true] {
            let pool = IdlePool::default();
            let (mut host, log) = mock_host_list();
            seed_idle_buffers(&mut host, 4 << 20, true);
            let id = host.id();
            let cmd = host.list().as_raw();
            recycle_into_pool(&pool, vec![detached_mock(host)], &[], true, reuse, &mut Default::default());
            let host = take_idle(&pool).unwrap();
            assert_eq!(host.list().as_raw(), cmd);
            assert_ne!(host.id(), id);
            assert!(host.released());
            assert_eq!((host.scratch_kept(), upload_bytes(&host), host.indirect_capacity()), (0, 0, 0));
            log.assert_no_failures();
        }
    }

    #[test]
    fn close_step_tag_and_kept_dropped_gauge_snapshot() {
        // 1. Close-step trace formatting (zero-alloc stack recorder for 0x80070057 diagnostics).
        let empty = crate::host::CloseSteps::default();
        assert_eq!(
            empty.format_summary(7, true, false, 0, 0),
            "id=7 title=true dirty=false work=0x0 pix_open=0 steps=[]"
        );

        let mut steps = crate::host::CloseSteps::default();
        for step in [
            "leave_mesh",
            "query::close",
            "card_budget_out",
            "at_close.run",
            "own_back",
            "cardzones::close",
            "EndEvent",
            "stamps",
            "overflow_ignored",
        ] {
            steps.push(step);
        }
        assert_eq!(
            steps.format_summary(42, true, true, 0x83, 2),
            "id=42 title=true dirty=true work=0x83 pix_open=2 steps=[leave_mesh -> query::close -> card_budget_out -> at_close.run -> own_back -> cardzones::close -> EndEvent -> stamps]"
        );

        let mut partial = crate::host::CloseSteps::default();
        partial.push("leave_mesh");
        partial.push("query::close");
        partial.push("own_back");
        assert_eq!(
            partial.format_summary(99, false, true, 0x1, 0),
            "id=99 title=false dirty=true work=0x1 pix_open=0 steps=[leave_mesh -> query::close -> own_back]"
        );

        // 2. Synthetic KEPT_DROPPED byte snapshot accounting.
        assert_eq!(sum_kept_bytes(std::iter::empty()), (0, 0));

        let (kept_len, kept_bytes) = sum_kept_bytes([
            (64 << 10, 128 << 10),
            (0, 64 << 10),
            (256 << 10, 0),
        ]);
        assert_eq!((kept_len, kept_bytes), (3, 512 << 10));
        // Saturating byte accumulation never panics on extreme values.
        assert_eq!(sum_kept_bytes([(u64::MAX, 16)]), (1, u64::MAX));

        // 3. 3-lease `all_leases_released` parity (list, prelude, behind).
        assert!(crate::host::all_leases_released::<u8>(&[None, None, None]));

        // Any unreleased slot (main list, prelude, or behind) returns false so the
        // host is never recycled to IDLE with a live allocator lease.
        assert!(!crate::host::all_leases_released(&[Some(0u8), None, None]));
        assert!(!crate::host::all_leases_released(&[None, Some(1u8), None]));
        assert!(!crate::host::all_leases_released(&[None, None, Some(2u8)]));
        assert!(!crate::host::all_leases_released(&[Some(0u8), Some(1u8), Some(2u8)]));
    }

    #[test]
    fn rt_record_units_scales_on_intel_and_is_constant_off_intel() {
        // Intel: 16 + 4*jobs + 2*copies, capped at 96.
        assert_eq!(rt_record_units(0, 0, true), 16);
        assert_eq!(rt_record_units(1, 0, true), 20);
        assert_eq!(rt_record_units(1, 2, true), 24);
        assert_eq!(rt_record_units(10, 0, true), 56);
        assert_eq!(rt_record_units(10, 5, true), 66);
        assert_eq!(rt_record_units(100, 0, true), 96);
        assert_eq!(rt_record_units(0, 50, true), 96);
        assert_eq!(rt_record_units(usize::MAX, usize::MAX, true), 96);

        // Non-Intel: constant 16 regardless of batch size.
        assert_eq!(rt_record_units(0, 0, false), 16);
        assert_eq!(rt_record_units(1, 0, false), 16);
        assert_eq!(rt_record_units(10, 5, false), 16);
        assert_eq!(rt_record_units(100, 100, false), 16);

        // Large RT batch cuts cleanly onto a fresh list well inside eff=168.
        let big = rt_record_units(20, 4, true);
        assert_eq!(big, 96);
        assert_eq!(
            decide_cut(80, big, 192, true),
            CutDecision::Cut { next_units: INTEL_REPLAY_OVERHEAD + 96 }
        );
    }

    #[test]
    fn with_state_units_charges_and_cuts_before_intel_eff_168() {
        assert_eq!(with_state_units(true), 80);
        assert_eq!(with_state_units(false), 4);
        assert_eq!(effective_cut_limit(192, true), 168);

        // Just under eff=168 keeps the current list; reaching 168 cuts before recording.
        assert_eq!(
            decide_cut(87, with_state_units(true), 192, true),
            CutDecision::Keep(167)
        );
        assert_eq!(
            decide_cut(88, with_state_units(true), 192, true),
            CutDecision::Cut { next_units: INTEL_REPLAY_OVERHEAD + 80 }
        );
        assert_eq!(
            decide_cut(160, with_state_units(true), 192, true),
            CutDecision::Cut { next_units: INTEL_REPLAY_OVERHEAD + 80 }
        );
    }

    #[test]
    fn mesh_pre_cut_probe_distinguishes_kept_run_from_pipeline_switch() {
        let kept_probe = mesh_pre_cut_probe_units(true, 4, 16);
        let switch_probe = mesh_pre_cut_probe_units(false, 4, 16);
        assert_eq!(kept_probe, 4);
        assert_eq!(switch_probe, 16);
        // Kept probe is always clamped to mesh_units.
        assert_eq!(mesh_pre_cut_probe_units(true, 16, 8), 8);

        // At cut_units = 156: kept mesh draw (+4 -> 160 < 168) does NOT cut prematurely,
        // while a pipeline switch (+16 -> 172 >= 168) DOES cut before the draw.
        assert_eq!(decide_cut_before_mesh(156, kept_probe, 192, true), None);
        assert_eq!(
            decide_cut_before_mesh(156, switch_probe, 192, true),
            Some(INTEL_REPLAY_OVERHEAD)
        );

        // Kept draws still cut right at the eff=168 boundary (163 stays, 164 cuts).
        assert_eq!(decide_cut_before_mesh(163, kept_probe, 192, true), None);
        assert_eq!(
            decide_cut_before_mesh(164, kept_probe, 192, true),
            Some(INTEL_REPLAY_OVERHEAD)
        );
    }

    #[test]
    fn maybe_cut_before_mesh_precheck_matches_unconditional_lock_matrix() {
        let eval_prechecked = |cut_units: u32,
                               kept_probe: bool,
                               mesh_units: u32,
                               kept_units: u32,
                               limit: u32,
                               is_intel: bool| {
            if !maybe_cut_before_mesh_needs_state_lock(cut_units, mesh_units, kept_units, limit, is_intel) {
                return (false, None);
            }
            let probe = mesh_pre_cut_probe_units(kept_probe, kept_units, mesh_units);
            (true, decide_cut_before_mesh(cut_units, probe, limit, is_intel))
        };
        let eval_unconditional = |cut_units: u32,
                                  kept_probe: bool,
                                  mesh_units: u32,
                                  kept_units: u32,
                                  limit: u32,
                                  is_intel: bool| {
            let probe = mesh_pre_cut_probe_units(kept_probe, kept_units, mesh_units);
            decide_cut_before_mesh(cut_units, probe, limit, is_intel)
        };

        // Intel limit 192 -> eff = 168, mesh = 16, kept = 4:
        // 151 skips lock, 152 (152 + 16 == 168) probes lock, 163/164 is the kept boundary.
        assert!(!maybe_cut_before_mesh_needs_state_lock(151, 16, 4, 192, true));
        assert!(maybe_cut_before_mesh_needs_state_lock(152, 16, 4, 192, true));
        assert!(maybe_cut_before_mesh_needs_state_lock(163, 16, 4, 192, true));
        assert!(maybe_cut_before_mesh_needs_state_lock(164, 16, 4, 192, true));
        assert_eq!(eval_prechecked(151, false, 16, 4, 192, true), (false, None));
        assert_eq!(eval_prechecked(152, true, 16, 4, 192, true), (true, None));
        assert_eq!(
            eval_prechecked(152, false, 16, 4, 192, true),
            (true, Some(INTEL_REPLAY_OVERHEAD))
        );
        assert_eq!(eval_prechecked(163, true, 16, 4, 192, true), (true, None));
        assert_eq!(
            eval_prechecked(164, true, 16, 4, 192, true),
            (true, Some(INTEL_REPLAY_OVERHEAD))
        );

        // Disabled limit=0 never locks or cuts, even at u32::MAX.
        for cut_units in [0, 151, 152, 168, u32::MAX] {
            assert!(!maybe_cut_before_mesh_needs_state_lock(cut_units, 16, 4, 0, true));
            assert!(!maybe_cut_before_mesh_needs_state_lock(cut_units, 16, 4, 0, false));
        }

        // Non-Intel limit 192 -> eff = 192: 175 skips, 176 probes.
        assert!(!maybe_cut_before_mesh_needs_state_lock(175, 16, 4, 192, false));
        assert!(maybe_cut_before_mesh_needs_state_lock(176, 16, 4, 192, false));

        // kept > mesh: pre-check uses max(mesh, kept) and stays strictly monotonic.
        assert!(!maybe_cut_before_mesh_needs_state_lock(151, 8, 16, 192, true));
        assert!(maybe_cut_before_mesh_needs_state_lock(152, 8, 16, 192, true));

        // Saturating u32::MAX never wraps or panics.
        assert!(maybe_cut_before_mesh_needs_state_lock(u32::MAX, 16, 4, 192, true));
        assert!(maybe_cut_before_mesh_needs_state_lock(0, u32::MAX, 4, 192, true));
        assert!(maybe_cut_before_mesh_needs_state_lock(0, 16, u32::MAX, 192, true));

        // Differential matrix: pre-checked path must produce identical cut decisions
        // to the unconditional lock path across all configurations.
        for limit in [0u32, 1, 8, 64, 192, u32::MAX] {
            for is_intel in [false, true] {
                let eff = effective_cut_limit(limit, is_intel);
                for (mesh_units, kept_units) in [(16u32, 4u32), (8, 16), (4, 4), (256, 16), (1, u32::MAX)] {
                    let mut samples = vec![0u32, 1, u32::MAX - 1, u32::MAX];
                    for delta in -20i64..=4 {
                        let c = (eff as i64 + delta).clamp(0, u32::MAX as i64) as u32;
                        samples.push(c);
                    }
                    for cut_units in samples {
                        for kept_probe in [false, true] {
                            let (locked, pre_decision) = eval_prechecked(
                                cut_units,
                                kept_probe,
                                mesh_units,
                                kept_units,
                                limit,
                                is_intel,
                            );
                            let uncond = eval_unconditional(
                                cut_units,
                                kept_probe,
                                mesh_units,
                                kept_units,
                                limit,
                                is_intel,
                            );
                            assert_eq!(
                                pre_decision, uncond,
                                "mismatch for cut={cut_units} kept_probe={kept_probe} mesh={mesh_units} \
                                 kept={kept_units} limit={limit} intel={is_intel}"
                            );
                            if eff == 0 || cut_units.saturating_add(mesh_units.max(kept_units)) < eff {
                                assert!(
                                    !locked,
                                    "expected lock skip for cut={cut_units} mesh={mesh_units} \
                                     kept={kept_units} limit={limit} intel={is_intel}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn graphics_clears_are_skipped_on_compute_lists() {
        assert!(super::allows_graphics_clear(false));
        assert!(!super::allows_graphics_clear(true));
    }

    #[test]
    fn note_work_bits_handles_mixed_bits_idempotence_and_reset() {
        use std::sync::atomic::{AtomicU8, Ordering::Relaxed};

        let work = AtomicU8::new(0);
        // Single bit + repeat idempotence.
        super::note_work_bits(&work, W_DRAW);
        assert_eq!(work.load(Relaxed), W_DRAW);
        super::note_work_bits(&work, W_DRAW);
        assert_eq!(work.load(Relaxed), W_DRAW);

        // Mixed bits and compound masks add only missing bits.
        super::note_work_bits(&work, W_BARRIER);
        assert_eq!(work.load(Relaxed), W_DRAW | W_BARRIER);
        super::note_work_bits(&work, W_DRAW | W_COPY);
        assert_eq!(work.load(Relaxed), W_DRAW | W_BARRIER | W_COPY);
        super::note_work_bits(&work, W_DRAW | W_BARRIER | W_COPY);
        assert_eq!(work.load(Relaxed), W_DRAW | W_BARRIER | W_COPY);

        // Exclusive reset clears back to 0 so subsequent marks set cleanly.
        work.store(0, Relaxed);
        assert_eq!(work.load(Relaxed), 0);
        super::note_work_bits(&work, W_QUERY | W_OTHER);
        assert_eq!(work.load(Relaxed), W_QUERY | W_OTHER);
    }

    struct TestListCutGuard(Option<u32>);

    impl TestListCutGuard {
        fn set(limit: u32) -> Self {
            let prev = TEST_LIST_CUT.with(|cell| cell.replace(Some(limit)));
            Self(prev)
        }
    }

    impl Drop for TestListCutGuard {
        fn drop(&mut self) {
            TEST_LIST_CUT.with(|cell| cell.set(self.0));
        }
    }

    fn make_mock_title_list(cut_units: u32) -> Box<List> {
        let (mut host, _log) = mock_host_list();
        host.mark_title();
        Box::new(List {
            object: Object::new(&NEWER_LIST_FUNCTIONS),
            kind: 0,
            put: [0; 5],
            reserved: [0; 64],
            graphics_root_headers: [0; 128],
            compute_root_headers: [0; 128],
            pipeline_shadow: [0; 8],
            newer: [0; 256],
            uploads: Default::default(),
            host: Some(host),
            state: Default::default(),
            earlier: Vec::new(),
            gate: Vec::new(),
            taken: std::sync::atomic::AtomicBool::new(false),
            worked: std::sync::atomic::AtomicBool::new(false),
            syncs: std::sync::atomic::AtomicU32::new(0),
            open_events: std::sync::Mutex::new(OpenEvents::default()),
            cut_units,
            work: std::sync::atomic::AtomicU8::new(0),
            closed: std::sync::atomic::AtomicBool::new(false),
        })
    }

    #[test]
    fn zero_count_draws_and_dispatches_skip_work_bit_and_cut_units() {
        use std::sync::atomic::Ordering::Relaxed;

        let _cut = TestListCutGuard::set(192);
        let skipped_before = ZERO_WORK_SKIPPED.load(Relaxed);

        // Fresh empty list: every zero-count call leaves work == 0, cut_units == 0,
        // and the closed list foldable.
        let mut list = make_mock_title_list(0);
        let this = std::ptr::from_mut(list.as_mut()).cast::<std::ffi::c_void>() as This;
        state::draw(this, 0, 1, 0, 0);
        state::draw(this, 3, 0, 0, 0);
        state::draw_indexed(this, 0, 1, 0, 0, 0);
        state::draw_indexed(this, 6, 0, 0, 0, 0);
        state::dispatch(this, 0, 1, 1);
        state::dispatch(this, 1, 0, 1);
        state::dispatch(this, 1, 1, 0);
        dispatch_x(this, 0, 1, 1, 0);
        dispatch_x(this, 1, 0, 1, USE_THREAD_DIMENSIONS);
        dispatch_x(this, 1, 1, 0, USE_THREAD_DIMENSIONS);
        state::dispatch_mesh(this, 0, 1, 1);
        state::dispatch_mesh(this, 1, 0, 1);
        state::dispatch_mesh(this, 1, 1, 0);
        state::dispatch_mesh_x(this, 0, 0, 0, 0);
        execute_indirect(this, std::ptr::null(), 0, std::ptr::null(), 0, std::ptr::null(), 0);
        // Dropped indirect DispatchMeshX also skips W_DRAW and LIST_CUT without
        // counting as a zero-work skip.
        state::dispatch_mesh_x(this, 4, 0, 0x1000, 0);

        assert_eq!(list.work.load(Relaxed), 0, "zero-count calls must not set W_DRAW");
        assert_eq!(list.cut_units, 0, "zero-count calls must not charge LIST_CUT");
        assert_eq!(close(this), S_OK);
        assert!(
            list.host.as_ref().unwrap().foldable(),
            "zero-only list must remain foldable after close()"
        );
        assert!(
            ZERO_WORK_SKIPPED.load(Relaxed) >= skipped_before + 15,
            "all 15 zero-count calls must increment ZERO_WORK_SKIPPED"
        );

        // Near the cut limit (188 / 192): zero-count calls must not bump cut_units
        // or trigger a premature split.
        let mut near = make_mock_title_list(188);
        let near_this = std::ptr::from_mut(near.as_mut()).cast::<std::ffi::c_void>() as This;
        state::draw(near_this, 0, 4, 0, 0);
        state::draw_indexed(near_this, 12, 0, 0, 0, 0);
        state::dispatch(near_this, 0, 8, 1);
        dispatch_x(near_this, 8, 0, 1, USE_THREAD_DIMENSIONS);
        state::dispatch_mesh(near_this, 4, 1, 0);
        state::dispatch_mesh_x(near_this, 0, 0, 0, 0);
        execute_indirect(
            near_this,
            std::ptr::null(),
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            0,
        );
        assert_eq!(near.work.load(Relaxed), 0);
        assert_eq!(near.cut_units, 188, "near-limit zero-count calls must not charge or cut");
    }

    #[test]
    fn nonzero_draws_and_dispatches_preserve_work_bit_and_cut_units() {
        use std::sync::atomic::Ordering::Relaxed;
        use windows::Win32::Graphics::Direct3D12::{
            D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE_UPLOAD, D3D12_RESOURCE_DESC,
            D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        };
        use windows::Win32::Graphics::Dxgi::Common::DXGI_SAMPLE_DESC;
        use windows::core::{IUnknown, Interface};

        let _cut = TestListCutGuard::set(192);

        // Direct/indexed/compute non-zero calls set W_DRAW, charge +4 cut_units,
        // and prevent folding.
        let direct_cases: [(&str, fn(This)); 4] = [
            ("draw", |t| state::draw(t, 3, 1, 0, 0)),
            ("draw_indexed", |t| state::draw_indexed(t, 6, 1, 0, 0, 0)),
            ("dispatch", |t| state::dispatch(t, 1, 1, 1)),
            ("dispatch_x", |t| dispatch_x(t, 1, 1, 1, USE_THREAD_DIMENSIONS)),
        ];
        for (name, call) in direct_cases {
            let mut list = make_mock_title_list(10);
            let this = std::ptr::from_mut(list.as_mut()).cast::<std::ffi::c_void>() as This;
            call(this);
            assert_eq!(list.work.load(Relaxed), W_DRAW, "{name} must set W_DRAW");
            assert_eq!(list.cut_units, 14, "{name} must charge +4 cut_units");
            assert_eq!(close(this), S_OK);
            assert!(!list.host.as_ref().unwrap().foldable(), "{name} must not fold");
        }

        // Non-zero mesh dispatches set W_DRAW and run pre-mesh cut checks when
        // near the cut budget (180 + 16 >= 192 cuts untouched mock list to 0).
        let mesh_cases: [(&str, fn(This)); 2] = [
            ("dispatch_mesh", |t| state::dispatch_mesh(t, 1, 1, 1)),
            ("dispatch_mesh_x", |t| state::dispatch_mesh_x(t, 1, 0, 0, 0)),
        ];
        for (name, call) in mesh_cases {
            let mut list = make_mock_title_list(180);
            let this = std::ptr::from_mut(list.as_mut()).cast::<std::ffi::c_void>() as This;
            call(this);
            assert_eq!(list.work.load(Relaxed), W_DRAW, "{name} must set W_DRAW");
            assert_eq!(list.cut_units, 0, "{name} near budget must trigger maybe_cut_before_mesh");
            assert_eq!(close(this), S_OK);
            assert!(!list.host.as_ref().unwrap().foldable(), "{name} must not fold");
        }

        // Non-zero execute_indirect (draw kind=0 and mesh kind=10) preserves
        // W_DRAW and LIST_CUT charging.
        let heap = D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_UPLOAD,
            ..Default::default()
        };
        let buf_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
            Width: 64,
            Height: 1,
            DepthOrArraySize: 1,
            MipLevels: 1,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
            ..Default::default()
        };
        let mut buf_raw = std::ptr::null();
        assert_eq!(
            crate::resource::create_committed(
                std::ptr::null(),
                std::ptr::from_ref(&heap).cast(),
                0,
                std::ptr::from_ref(&buf_desc).cast(),
                0,
                std::ptr::null(),
                &crate::resource::PAGEABLE_IIDS[0],
                &mut buf_raw,
            ),
            S_OK
        );
        // SAFETY: create_committed returned an owned COM interface on S_OK.
        let buf_owner = unsafe { IUnknown::from_raw(buf_raw.cast_mut().cast()) };

        let make_sig = |kind: u32, stride: u32| -> IUnknown {
            let arg = [kind, 0, 0, 0];
            let desc = crate::signature::Desc {
                stride,
                count: 1,
                arguments: &arg,
                nodes: 0,
            };
            let mut raw = std::ptr::null();
            assert_eq!(
                crate::signature::create(
                    std::ptr::null(),
                    &desc,
                    std::ptr::null(),
                    &crate::resource::PAGEABLE_IIDS[0],
                    &mut raw,
                ),
                S_OK
            );
            // SAFETY: signature::create returned an owned COM interface on S_OK.
            unsafe { IUnknown::from_raw(raw.cast_mut().cast()) }
        };

        let draw_sig = make_sig(0, 16);
        let mut indirect_draw = make_mock_title_list(10);
        let indirect_draw_this =
            std::ptr::from_mut(indirect_draw.as_mut()).cast::<std::ffi::c_void>() as This;
        execute_indirect(
            indirect_draw_this,
            draw_sig.as_raw().cast(),
            1,
            buf_owner.as_raw().cast(),
            0,
            std::ptr::null(),
            0,
        );
        assert_eq!(indirect_draw.work.load(Relaxed), W_DRAW);
        assert_eq!(indirect_draw.cut_units, 14, "non-zero indirect draw must charge +4 cut_units");
        assert_eq!(close(indirect_draw_this), S_OK);
        assert!(!indirect_draw.host.as_ref().unwrap().foldable());

        let mesh_sig = make_sig(10, 12);
        let mut indirect_mesh = make_mock_title_list(180);
        let indirect_mesh_this =
            std::ptr::from_mut(indirect_mesh.as_mut()).cast::<std::ffi::c_void>() as This;
        execute_indirect(
            indirect_mesh_this,
            mesh_sig.as_raw().cast(),
            1,
            buf_owner.as_raw().cast(),
            0,
            std::ptr::null(),
            0,
        );
        assert_eq!(indirect_mesh.work.load(Relaxed), W_DRAW);
        assert_eq!(
            indirect_mesh.cut_units, 0,
            "non-zero indirect mesh near budget must trigger maybe_cut_before_mesh"
        );
        assert_eq!(close(indirect_mesh_this), S_OK);
        assert!(!indirect_mesh.host.as_ref().unwrap().foldable());
    }

    #[test]
    fn host_list_close_once_state_machine_enforces_single_native_close_across_all_paths() {
        use crate::host::CloseState;
        use crate::host::pix_test_support::{mock_host_list, mock_host_list_with_close_hr};

        let make_guest_list = |host: crate::host::HostList| -> Box<List> {
            Box::new(List {
                object: Object::new(&NEWER_LIST_FUNCTIONS),
                kind: 0,
                put: [0; 5],
                reserved: [0; 64],
                graphics_root_headers: [0; 128],
                compute_root_headers: [0; 128],
                pipeline_shadow: [0; 8],
                newer: [0; 256],
                uploads: Default::default(),
                host: Some(host),
                state: Default::default(),
                earlier: Vec::new(),
                gate: Vec::new(),
                taken: std::sync::atomic::AtomicBool::new(false),
                worked: std::sync::atomic::AtomicBool::new(false),
                syncs: std::sync::atomic::AtomicU32::new(0),
                open_events: std::sync::Mutex::new(OpenEvents::default()),
                cut_units: 0,
                work: std::sync::atomic::AtomicU8::new(0),
                closed: std::sync::atomic::AtomicBool::new(false),
            })
        };

        // 1. Normal Close -> Cancel: native Close runs exactly once, lease
        // recording flips false ONLY after Close, and cancel does not re-close.
        {
            let (host, log) = mock_host_list();
            host.attach_mock_recording_lease();
            assert_eq!(host.close_state(), CloseState::Open);
            assert_eq!(host.lease_recording(), Some(true));
            host.pix_begin_event("pass");
            let mut list = make_guest_list(host);
            let this: This = std::ptr::from_mut(list.as_mut()).cast();

            assert_eq!(close(this), S_OK);
            let host_ref = list.host.as_ref().unwrap();
            assert_eq!(host_ref.close_state(), CloseState::Closed);
            assert_eq!(host_ref.lease_recording(), Some(false));
            assert_eq!(log.close_count(), 1);

            // Cancelling the already-closed host list must not call native Close again.
            let mut taken = list.host.take().unwrap();
            assert!(taken.close_cancelled().is_ok());
            assert_eq!(taken.close_state(), CloseState::Closed);
            assert_eq!(log.close_count(), 1);
            log.assert_no_failures();
        }

        // 2. Duplicate Close without Reset: returns E_FAIL without repeating
        // native Close, PIX EndEvent, or deferred close work.
        {
            let (host, log) = mock_host_list();
            host.attach_mock_recording_lease();
            host.pix_begin_event("dup-scope");
            let src = [1u8, 2, 3, 4];
            let mut dst = [0u8; 4];
            host.push_test_at_close_fill(dst.as_mut_ptr(), src.as_ptr(), src.len());
            let mut list = make_guest_list(host);
            let this: This = std::ptr::from_mut(list.as_mut()).cast();

            assert_eq!(close(this), S_OK);
            assert_eq!(dst, [1, 2, 3, 4]);
            assert_eq!(log.close_count(), 1);
            let ops_after_first = log.ops.lock().unwrap().len();

            // Re-arm a test fill and overwrite `dst` to prove duplicate Close
            // claims Open -> Closing BEFORE running deferred work or native Close.
            dst = [9, 9, 9, 9];
            list.host
                .as_ref()
                .unwrap()
                .push_test_at_close_fill(dst.as_mut_ptr(), src.as_ptr(), src.len());
            assert_eq!(close(this), E_FAIL);
            assert_eq!(dst, [9, 9, 9, 9]);
            assert_eq!(log.close_count(), 1);
            assert_eq!(log.ops.lock().unwrap().len(), ops_after_first);
            assert_eq!(list.host.as_ref().unwrap().close_state(), CloseState::Closed);
            assert_eq!(list.host.as_ref().unwrap().lease_recording(), Some(false));
            log.assert_no_failures();
        }

        // 3. Re-entrant / already-Closing guard: once Open -> Closing is claimed,
        // another Close returns E_FAIL immediately before any side effects.
        {
            let (host, log) = mock_host_list();
            assert!(host.claim_close());
            assert_eq!(host.close_state(), CloseState::Closing);
            let mut list = make_guest_list(host);
            let this: This = std::ptr::from_mut(list.as_mut()).cast();
            assert_eq!(close(this), E_FAIL);
            assert_eq!(log.close_count(), 0);
            // Complete the original claimed close -> terminal Closed, count == 1.
            list.host.as_ref().unwrap().close_claimed();
            assert_eq!(list.host.as_ref().unwrap().close_state(), CloseState::Closed);
            assert_eq!(log.close_count(), 1);
            log.assert_no_failures();
        }

        // 4. Cut parts stay independent: cutting closes part0 once while part1
        // stays Open; guest Close closes part1 once; duplicate Close returns
        // E_FAIL; cancelling all parts never re-closes either part.
        {
            let (part0, log0) = mock_host_list();
            let mut scratch_word: u64 = 0;
            let scratch_addr = (&raw mut scratch_word) as u64;
            part0.defer_write(scratch_addr as *mut u8, Written::Value(1), 4);
            let mut list = make_guest_list(part0);
            let this: This = std::ptr::from_mut(list.as_mut()).cast();

            let (part1, log1) = mock_host_list();
            let zero_wait = ValueWait {
                address: 0,
                comparison: 0,
                reference: 0,
                mask: None,
            };
            cut_with(this, zero_wait, false, || Some(part1));
            assert_eq!(list.earlier.len(), 1);
            assert_eq!(list.earlier[0].host.close_state(), CloseState::Closed);
            assert_eq!(log0.close_count(), 1);
            assert_eq!(list.host.as_ref().unwrap().close_state(), CloseState::Open);
            assert_eq!(log1.close_count(), 0);

            assert_eq!(close(this), S_OK);
            assert_eq!(log0.close_count(), 1);
            assert_eq!(log1.close_count(), 1);
            assert_eq!(close(this), E_FAIL);
            assert_eq!(log0.close_count(), 1);
            assert_eq!(log1.close_count(), 1);

            for mut part in list.earlier.drain(..) {
                assert!(part.host.close_cancelled().is_ok());
            }
            assert!(list.host.take().unwrap().close_cancelled().is_ok());
            assert_eq!(log0.close_count(), 1);
            assert_eq!(log1.close_count(), 1);
            log0.assert_no_failures();
            log1.assert_no_failures();
        }

        // 5. Failed native Close: enters terminal Failed once, leaves lease
        // recording intact, rejects duplicate Close with E_FAIL, rejects cancel
        // recycle with Err(E_FAIL), and rejects Reset reopen without re-closing.
        {
            let (mut host, log) =
                mock_host_list_with_close_hr(windows::Win32::Foundation::E_OUTOFMEMORY);
            host.attach_mock_recording_lease();
            let src = [5u8, 6, 7, 8];
            let mut dst = [0u8; 4];
            host.push_test_at_close_fill(dst.as_mut_ptr(), src.as_ptr(), src.len());

            let err = host.try_close_fallible().unwrap_err();
            assert_eq!(err.code(), windows::Win32::Foundation::E_OUTOFMEMORY);
            assert_eq!(host.close_state(), CloseState::Failed);
            assert_eq!(host.lease_recording(), Some(true));
            assert_eq!(dst, [5, 6, 7, 8]);
            assert_eq!(log.close_count(), 1);

            // Duplicate Close and close_cancelled must both fail with E_FAIL
            // and never invoke native Close or deferred work again.
            dst = [0xAA; 4];
            host.push_test_at_close_fill(dst.as_mut_ptr(), src.as_ptr(), src.len());
            assert_eq!(
                host.try_close_fallible().unwrap_err().code(),
                windows::Win32::Foundation::E_FAIL
            );
            assert_eq!(
                host.close_cancelled().unwrap_err().code(),
                windows::Win32::Foundation::E_FAIL
            );
            assert!(!host.can_reopen());
            assert_eq!(
                host.reopen_list_with(|| Ok(())).unwrap_err().code(),
                windows::Win32::Foundation::E_FAIL
            );
            assert_eq!(host.close_state(), CloseState::Failed);
            assert_eq!(dst, [0xAA; 4]);
            assert_eq!(log.close_count(), 1);
            log.assert_no_failures();
        }

        // 6. Reset -> reopen: illegal while Open, failed Reset stays Closed,
        // and only a successful legal Reset from Closed reopens for the next Close.
        {
            let (host, log) = mock_host_list();
            let mut list = make_guest_list(host);
            let this: This = std::ptr::from_mut(list.as_mut()).cast();
            let dummy_alloc: This = std::ptr::dangling();

            // Illegal Reset while Open returns E_FAIL without closing.
            assert_eq!(reset(this, dummy_alloc, std::ptr::null()), E_FAIL);
            assert_eq!(list.host.as_ref().unwrap().close_state(), CloseState::Open);
            assert_eq!(log.close_count(), 0);

            // First legal Close -> Closed (count == 1).
            assert_eq!(close(this), S_OK);
            assert_eq!(list.host.as_ref().unwrap().close_state(), CloseState::Closed);
            assert_eq!(log.close_count(), 1);

            // Failed Reset from Closed MUST NOT reopen the list.
            assert_eq!(
                list.host
                    .as_ref()
                    .unwrap()
                    .reopen_list_with(|| Err(windows::core::Error::from(
                        windows::Win32::Foundation::E_OUTOFMEMORY
                    )))
                    .unwrap_err()
                    .code(),
                windows::Win32::Foundation::E_OUTOFMEMORY
            );
            assert_eq!(list.host.as_ref().unwrap().close_state(), CloseState::Closed);
            assert_eq!(close(this), E_FAIL);
            assert_eq!(log.close_count(), 1);

            // Successful legal Reset from Closed reopens -> Open, allowing one
            // fresh Close (count == 2) and rejecting the duplicate after it.
            assert!(list.host.as_ref().unwrap().reopen_list_with(|| Ok(())).is_ok());
            assert_eq!(list.host.as_ref().unwrap().close_state(), CloseState::Open);
            assert_eq!(close(this), S_OK);
            assert_eq!(list.host.as_ref().unwrap().close_state(), CloseState::Closed);
            assert_eq!(log.close_count(), 2);
            assert_eq!(close(this), E_FAIL);
            assert_eq!(log.close_count(), 2);
            log.assert_no_failures();
        }

        // 7. Hostless list (`list.host.is_none()`): duplicate Close returns
        // E_FAIL; failed Reset (null allocator) keeps it closed; successful
        // Reset reopens it for exactly one more Close.
        {
            let mut list = Box::new(List {
                object: Object::new(&NEWER_LIST_FUNCTIONS),
                kind: 0,
                put: [0; 5],
                reserved: [0; 64],
                graphics_root_headers: [0; 128],
                compute_root_headers: [0; 128],
                pipeline_shadow: [0; 8],
                newer: [0; 256],
                uploads: Default::default(),
                host: None,
                state: Default::default(),
                earlier: Vec::new(),
                gate: Vec::new(),
                taken: std::sync::atomic::AtomicBool::new(false),
                worked: std::sync::atomic::AtomicBool::new(false),
                syncs: std::sync::atomic::AtomicU32::new(0),
                open_events: std::sync::Mutex::new(OpenEvents::default()),
                cut_units: 0,
                work: std::sync::atomic::AtomicU8::new(0),
                closed: std::sync::atomic::AtomicBool::new(false),
            });
            let this: This = std::ptr::from_mut(list.as_mut()).cast();
            let dummy_alloc: This = std::ptr::dangling();

            assert_eq!(close(this), S_OK);
            assert_eq!(close(this), E_FAIL);
            assert_eq!(reset(this, std::ptr::null(), std::ptr::null()), E_INVALIDARG);
            assert_eq!(close(this), E_FAIL);
            assert_eq!(reset(this, dummy_alloc, std::ptr::null()), S_OK);
            assert_eq!(close(this), S_OK);
            assert_eq!(close(this), E_FAIL);
        }
    }
}
